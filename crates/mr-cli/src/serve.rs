//! `mr serve` — run the relay and the conductor together, for a foreground session.
//!
//! # Why this supervises two child processes
//!
//! The obvious implementation is one process with both services on a shared runtime, and this project
//! rejected that in writing before either service existed. `docs/01-architecture.md` calls it "Wrong
//! option 1": a request path and an admin panel have incompatible cost profiles, and a shared event
//! loop means the slow thing eventually blocks the fast thing. The reference router that motivated the
//! project measured 5.2–9.2 seconds for a purely local `/v1/models` request with its panel on the same
//! runtime.
//!
//! Two properties make that binding here rather than philosophical:
//!
//! - The workspace builds release binaries with `panic = "abort"`. In one process, a panic on a panel
//!   route would abort the process that is mid-completion for somebody's paid request. In two, the
//!   worst a broken panel can do is fail to render.
//! - The two services are separate binaries, each owning its own runtime, signal handling and
//!   shutdown. Running them as children costs one `fork`/`exec` and nothing per request.
//!
//! # What "supervise" means here, and what it does not
//!
//! This is a *foreground convenience*, not an init system. It does the three things a parent must do to
//! be safe to press Ctrl-C on, and deliberately not the rest:
//!
//! 1. Each child is put in **its own process group**, and `libc::killpg` signals that group so the
//!    signal reaches grandchildren too. Signalling only the direct child can leave a grandchild
//!    holding the listening port. (`libc` is already a dependency of this crate for exactly this.)
//! 2. `SIGINT`/`SIGTERM` are forwarded to both groups, then both children are waited for, so a Ctrl-C
//!    drains in-flight requests rather than orphaning them.
//! 3. If **either** child exits, the other is stopped and the exit status becomes this process's
//!    status. A half-running Manarouter is a trap: the panel would still list providers and answer the
//!    API while nothing could serve a request, and that reads as a provider outage rather than a dead
//!    process.
//!
//! - The backoff sleep before a restart is raced against the same `SIGINT`/`SIGTERM` channels as
//!   the main select (see [`backoff_interrupted`]): a signal during the sleep stops the run
//!   immediately rather than after the sleep, and the shutdown path below does not wait for a
//!   second signal.
//!
//! It does **not** restart a crashed child, back off, or track health. `Restart=on-failure` in the
//! systemd units the installer writes is the supported way to run this unattended; a second,
//! half-implemented restart policy here would be worse than none.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::output::{say, warn, CliError};
use crate::Ctx;

/// Environment variable that overrides the conductor's bind port for one run.
///
/// The conductor parses no command-line arguments of its own, so `--control-port` needs a channel it
/// already understands. An environment variable rather than a rewritten `config.json` is deliberate:
/// `mr serve --control-port` is a temporary override, and editing the operator's configuration as a
/// side effect of starting a process would persist a change they never asked to keep.
const CONTROL_PORT_ENV: &str = "MANAROUTER_CONTROL_PORT";

/// `mr serve` is a leaf command: it carries its own argument struct, which `main`'s `Command` holds as
/// a payload (a type implementing `clap::Args`).
#[derive(clap::Args, Debug)]
pub struct ServeCmd {
    /// Relay (data plane) port; defaults to config.json's `relay.port` (20900).
    #[arg(long, value_name = "PORT")]
    pub relay_port: Option<u16>,
    /// Conductor + panel port; defaults to config.json's `control.port` (20901).
    #[arg(long = "control-port", value_name = "PORT")]
    pub control_port: Option<u16>,
}

/// Where a service binary was found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Located {
    /// Beside the running `mr` executable — a build tree or an install directory.
    Sibling(PathBuf),
    /// On `PATH`.
    OnPath(PathBuf),
}

impl Located {
    fn path(&self) -> &Path {
        match self {
            Located::Sibling(p) | Located::OnPath(p) => p,
        }
    }

    fn where_(&self) -> &'static str {
        match self {
            Located::Sibling(_) => "beside mr",
            Located::OnPath(_) => "on PATH",
        }
    }
}

/// Find one of the service binaries.
///
/// The running executable's directory is checked first, then `PATH`. That order is deliberate: a build
/// tree's `target/release/` holds a matching set of all three binaries, so `mr serve` run from a
/// checkout uses the build that was just made rather than whatever an older installer left in
/// `~/.local/bin` — which is exactly the mismatch that produces "my fix isn't running".
///
/// The error names both places it looked: a bare "not found" leaves the operator guessing which of two
/// installations is at fault.
fn locate(binary: &str) -> Result<Located, CliError> {
    let exe = std::env::current_exe().ok();

    if let Some(dir) = exe.as_deref().and_then(Path::parent) {
        let candidate = dir.join(binary);
        if is_executable(&candidate) {
            return Ok(Located::Sibling(candidate));
        }
    }

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(binary);
            if is_executable(&candidate) {
                return Ok(Located::OnPath(candidate));
            }
        }
    }

    Err(CliError::failure(format!(
        "could not find `{binary}`. Looked beside {} and on PATH. Build it with \
         `cargo build --release`, or install the services with `installer.sh --systemd-user`.",
        exe.map(|p| p.display().to_string())
            .unwrap_or_else(|| "this executable".into())
    )))
}

/// Whether a path is a file this process could execute.
///
/// `is_file` alone would accept a non-executable file and defer the failure to `spawn`, where the
/// message is a bare `Permission denied` that does not say which of the two locations was wrong.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// A running service.
struct Child {
    name: &'static str,
    child: tokio::process::Child,
    /// Process-group id, which equals the child's pid because it was made its own group leader.
    pgid: libc::pid_t,
}

impl Child {
    /// Spawn one service in a new process group.
    ///
    /// `process_group(0)` makes the child a group leader, so `killpg` on it reaches the child and
    /// anything it spawns. `kill_on_drop` is the backstop for the path where this process is killed
    /// outright and never reaches its own shutdown code.
    fn spawn(
        name: &'static str,
        path: &Path,
        args: &[String],
        env: &[(&str, String)],
    ) -> Result<Self, CliError> {
        let mut command = tokio::process::Command::new(path);
        command.args(args);
        for (key, value) in env {
            command.env(key, value);
        }
        command
            .stdin(Stdio::null())
            // Inherited, not piped: this is a foreground command, and interleaving the children's lines
            // with this process's own is the point. Piping would mean buffering them and choosing an
            // order, which loses the one thing an operator wants — that a startup failure appears
            // immediately, in the order it happened.
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .process_group(0)
            .kill_on_drop(true);

        let child = command.spawn().map_err(|e| {
            CliError::failure(format!("could not start {name} ({}): {e}", path.display()))
        })?;

        let Some(pid) = child.id() else {
            return Err(CliError::failure(format!(
                "could not start {name}: it exited before it could be supervised"
            )));
        };
        Ok(Self {
            name,
            child,
            pgid: pid as libc::pid_t,
        })
    }

    /// Ask the whole group to stop, then wait for the direct child.
    async fn stop(&mut self) {
        // SAFETY: `killpg` has no memory-safety contract — it takes a process-group id and a signal.
        // The pgid came from a child this process started as its own group leader, so it names that
        // group. It is > 0 because it is a live child's pid, and the kernel never returns 0 or a
        // negative value as a pid; a negative pgid would signal a different set of processes entirely.
        unsafe {
            libc::killpg(self.pgid, libc::SIGTERM);
        }
        // Bounded: a child that ignores SIGTERM must not make Ctrl-C hang. `kill_on_drop` is the hard
        // stop that covers this future being dropped instead of completing.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), self.child.wait()).await;
        tracing::debug!(service = self.name, "stopped");
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }
}

/// What ended the run.
/// Run `mr serve`.
/// The ports `serve` spawns on when the configuration could not be loaded.
///
/// The spawn needs only the two port numbers, and a process that exits instead is
/// indistinguishable from a crashed install, so a failed load falls back to the documented
/// defaults and lets the relay report the real problem in its degraded mode. An explicit flag
/// still wins: an operator who named a port meant it.
fn ports_without_configuration(relay_flag: Option<u16>, control_flag: Option<u16>) -> (u16, u16) {
    (
        relay_flag.unwrap_or(mr_core::DEFAULT_RELAY_PORT),
        control_flag.unwrap_or(mr_core::DEFAULT_CONTROL_PORT),
    )
}

pub async fn run(cmd: ServeCmd, ctx: &Ctx) -> Result<(), CliError> {
    // Both binaries are resolved *before* anything is spawned. Failing after starting one would leave a
    // stray relay holding the relay port, so the operator's next attempt fails with "address in use" —
    // an error about the recovery rather than about the problem.
    let relay = locate("manarouter-relay")?;
    let conductor = locate("manarouter-conductor")?;

    let relay_args: Vec<String> = cmd
        .relay_port
        .map(|p| vec!["--port".to_owned(), p.to_string()])
        .unwrap_or_default();
    let conductor_env: Vec<(&str, String)> = cmd
        .control_port
        .map(|p| vec![(CONTROL_PORT_ENV, p.to_string())])
        .unwrap_or_default();

    // Both ports are probed *before* anything is spawned, for the same reason the binaries are
    // resolved before anything is spawned. A pre-existing listener — the systemd units the installer
    // writes, or Tailscale Serve forwarding these very ports — would otherwise kill each spawned
    // child with `Address already in use`, and the operator would read `relay exited with status 2`
    // as a broken router instead of "one is already running". The probe names the command that
    // owns the conflict and how to resolve it. A probe datagram is written to the bound listener
    // (it is a health endpoint, not a request endpoint) and the socket is dropped immediately.
    // A configuration that will not load must not stop the router from *starting*. The relay has
    // a degraded mode for exactly this case: it binds its listener and answers every request with
    // the startup error, so the panel can show what is wrong and the operator can fix it in place.
    // Refusing to spawn here would replace that recovery path with a process that exits, which is
    // indistinguishable from a crashed install. Only the ports are needed to spawn, so fall back to
    // the documented defaults and let the relay report the real problem.
    let (relay_port, control_port) = match ctx.load() {
        Ok(cfg) => (
            cmd.relay_port.unwrap_or(cfg.relay.port),
            cmd.control_port.unwrap_or(cfg.control.port),
        ),
        Err(e) => {
            warn(format!(
                "the configuration could not be loaded ({}); starting on the default ports so the relay can \
                report it. Fix the configuration and the router picks it up without a restart.",
                e.message
            ));
            ports_without_configuration(cmd.relay_port, cmd.control_port)
        }
    };
    services_already_running(relay_port, control_port)?;

    if !ctx.json {
        say(format!(
            "relay      : {}  ({} — {})",
            relay.path().display(),
            relay.where_(),
            port_label(cmd.relay_port, "relay.port")
        ));
        say(format!(
            "conductor  : {}  ({} — {})",
            conductor.path().display(),
            conductor.where_(),
            port_label(cmd.control_port, "control.port")
        ));
        say("both started; Ctrl-C stops both");
    }

    // Registered *before* anything is spawned. A SIGINT/SIGTERM arriving between the spawns and this
    // registration would take the default disposition, kill this process without running the shutdown
    // path below, and leave both children alive holding the relay and control ports — each is in its
    // own process group, so the terminal's Ctrl-C is not delivered to them.
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|e| CliError::failure(format!("could not listen for SIGINT: {e}")))?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| CliError::failure(format!("could not listen for SIGTERM: {e}")))?;

    let mut relay_child = Child::spawn("relay", relay.path(), &relay_args, &[])?;
    let mut conductor_child = Child::spawn("conductor", conductor.path(), &[], &conductor_env)?;

    // Supervise until a signal arrives. A child exit is not the end of the run: the surviving
    // service is kept up and the dead one is restarted with backoff, because taking the good half
    // down over the bad half converts a child crash into a full outage.
    let mut relay_backoff = Backoff::default();
    let mut relay_since = std::time::Instant::now();
    let mut conductor_backoff = Backoff::default();
    let mut conductor_since = std::time::Instant::now();
    let stop = loop {
        // select! cancels the losers, which is safe here: wait() on a tokio::process::Child is
        // cancel-safe, and dropping a signal future only stops listening, which is what happens on
        // the way out anyway.
        let exited = tokio::select! {
            _ = sigint.recv() => break Some("SIGINT"),
            _ = sigterm.recv() => break Some("SIGTERM"),
            status = relay_child.wait() => Some(("relay", status)),
            status = conductor_child.wait() => Some(("conductor", status)),
        };

        // Without a signal the only way out of the select is a child that exited, so this is
        // unreachable in practice; the continue keeps the compiler honest about the loop.
        let Some((name, status)) = exited else {
            continue;
        };

        let detail = match &status {
            Ok(s) => match s.code() {
                Some(0) => "exited cleanly".to_owned(),
                Some(code) => format!("exited with status {code}"),
                None => "was killed by a signal".to_owned(),
            },
            Err(e) => format!("could not read its exit status: {e}"),
        };

        // Reap whichever child died so its group id is not reused, then let the backoff decide how
        // long to wait before starting it again.
        let delay = if name == "relay" {
            relay_child.stop().await;
            let uptime = relay_since.elapsed();
            relay_backoff.next(uptime)
        } else {
            conductor_child.stop().await;
            let uptime = conductor_since.elapsed();
            conductor_backoff.next(uptime)
        };

        warn(format!(
            "{name} {detail}; restarting it in {}s (the other service stays up)",
            delay.as_secs()
        ));
        // The backoff sleep must be as interruptible as the select above: a Ctrl-C arriving during
        // it used to be buffered until the sleep ended, so the operator watched a dead service sit
        // unrestarted for up to the full (exponentially growing) delay with Ctrl-C looking ignored
        // — and then the restart ran anyway before the buffered signal tore everything down.
        if let Some(signal) = backoff_interrupted(delay, sigint.recv(), sigterm.recv()).await {
            break Some(signal);
        }

        let spawned = if name == "relay" {
            Child::spawn("relay", relay.path(), &relay_args, &[])
        } else {
            Child::spawn("conductor", conductor.path(), &[], &conductor_env)
        };
        match spawned {
            Ok(child) => {
                if name == "relay" {
                    relay_child = child;
                    relay_since = std::time::Instant::now();
                } else {
                    conductor_child = child;
                    conductor_since = std::time::Instant::now();
                }
                if !ctx.json {
                    say(format!("{name} restarted"));
                }
            }
            // A binary that cannot be spawned at all (deleted, not executable) is not worth
            // spinning on forever: the operator has to fix the install, and the message says so.
            Err(e) => {
                warn(format!("{name} could not be restarted: {}", e.message));
            }
        }
    };

    if let Some(signal) = stop {
        if !ctx.json {
            say(format!("{signal} received; stopping both services"));
        }
    }

    // Whatever happened, stop both. Stopping a child that already exited is a no-op: killpg on a
    // group with no live members returns ESRCH harmlessly.
    relay_child.stop().await;
    conductor_child.stop().await;

    // A signal is how a foreground command is *supposed* to end, so it is a success.
    Ok(())
}

/// The backoff sleep, raced against the run's stop signals.
///
/// Resolves `Some("SIGINT")`/`Some("SIGTERM")` if that signal arrived during the sleep — the caller
/// breaks the supervision loop exactly as it does for a signal in the main select, so the signal
/// consumed here is *the* stop signal and the shutdown path must not wait for another one — and
/// `None` if the full delay elapsed and the restart should proceed.
///
/// Generic over the receiver futures (the awaited futures, not the [`tokio::signal::unix::Signal`]
/// receivers — a `Signal` itself is not a future) so tests can drive it with stubs instead of real
/// signal channels. Production passes the same `sigint.recv()`/`sigterm.recv()` futures the main
/// select awaits, and the two selects never run at the same time: this one replaces the plain
/// sleep between loop iterations, so its futures are dropped before the next select is built.
async fn backoff_interrupted<S, T>(
    delay: std::time::Duration,
    sigint: S,
    sigterm: T,
) -> Option<&'static str>
where
    S: Future<Output = Option<()>>,
    T: Future<Output = Option<()>>,
{
    tokio::select! {
        _ = sigint => Some("SIGINT"),
        _ = sigterm => Some("SIGTERM"),
        _ = tokio::time::sleep(delay) => None,
    }
}

/// Bounded exponential backoff for restarting a supervised service.
///
/// Starts at 1s and doubles to a 30s ceiling. The ceiling matters more than the shape: a
/// misconfigured provider or a port held by a stale process means the child will never come up,
/// and a supervisor that retries every 30s forever is recoverable the moment the operator fixes the
/// cause, while one that gives up is an outage until somebody notices.
#[derive(Debug)]
struct Backoff {
    current: std::time::Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            current: std::time::Duration::from_secs(1),
        }
    }
}

impl Backoff {
    /// The delay before the next attempt, doubled for the one after.
    fn next(&mut self, uptime: std::time::Duration) -> std::time::Duration {
        const MAX: std::time::Duration = std::time::Duration::from_secs(30);
        const STABLE: std::time::Duration = std::time::Duration::from_secs(15);
        if uptime >= STABLE {
            self.current = std::time::Duration::from_secs(1);
        }
        let delay = self.current;
        self.current = (self.current * 2).min(MAX);
        delay
    }
}
/// Whether anything is already accepting connections on `port` on the loopback addresses the
/// services bind.
///
/// A **blocking** `std` connect with a short timeout, not an async one: an in-progress loopback
/// connect completes on a later reactor tick, so a single inlined poll cannot distinguish "nothing"
/// is listening" from "not ready yet", and the CLI deliberately carries no futures-util just for
/// this. Called twice at most, before anything is spawned; the bounded timeout keeps a hole
/// (e.g. a firewall accepting and dropping SYN) from hanging startup.
fn a_service_is_listening_on(port: u16) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    use std::time::Duration;

    const PROBE_TIMEOUT: Duration = Duration::from_millis(150);
    [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ]
    .iter()
    .any(|addr| TcpStream::connect_timeout(addr, PROBE_TIMEOUT).is_ok())
}

/// Refuse to double-start the services when their ports already answer.
///
/// The failure this replaces was the worst kind: *after* the spawn, so the operator saw a child's
/// `Address already in use` panic and an unrelated exit code, with nothing naming the actual cause.
/// Probing first turns that into a message that says what is running and what to do about it.
fn services_already_running(relay_port: u16, control_port: u16) -> Result<(), CliError> {
    let relay_busy = a_service_is_listening_on(relay_port);
    let control_busy = a_service_is_listening_on(control_port);
    if !relay_busy && !control_busy {
        return Ok(());
    }
    let which = match (relay_busy, control_busy) {
        (true, true) => format!(
            "both the relay port ({relay_port}) and the control port ({control_port}) are already answering"
        ),
        (true, false) => format!("the relay port ({relay_port}) is already answering"),
        (false, true) => format!("the control port ({control_port}) is already answering"),
        (false, false) => unreachable!("checked above"),
    };
    Err(CliError::failure(format!(
        "{which}. Manarouter is already running. `mr serve` is the foreground form and must not \
         share the machine's ports with the persistent installation; use \
         `systemctl --user stop manarouter-relay manarouter-conductor` first if a foreground \
         session is really what you want, or check the panel at http://127.0.0.1:{control_port}."
    )))
}

fn port_label(port: Option<u16>, setting: &str) -> String {
    match port {
        Some(p) => format!("port {p}"),
        None => format!("{setting} from config"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_configuration_falls_back_to_the_documented_ports() {
        // Only the two port numbers are needed to spawn. Falling back to the documented
        // defaults is what lets the relay bind and answer with the startup error, instead of
        // `serve` exiting as though the install were broken.
        let (relay, control) = ports_without_configuration(None, None);
        assert_eq!(relay, mr_core::DEFAULT_RELAY_PORT);
        assert_eq!(control, mr_core::DEFAULT_CONTROL_PORT);
    }

    #[test]
    fn an_explicit_port_survives_a_failed_configuration() {
        // A named port is a deliberate choice and must not be replaced by the default just
        // because the file on disk is unreadable.
        let (relay, control) = ports_without_configuration(Some(24900), Some(24901));
        assert_eq!(relay, 24900);
        assert_eq!(control, 24901);
    }

    #[test]
    fn a_crash_loop_backs_off_and_never_gives_up() {
        // A service that dies immediately must not be restarted in a hot loop: each failed
        // attempt waits longer, up to the ceiling.
        let mut backoff = Backoff::default();
        let dead = std::time::Duration::from_secs(0);
        let mut delays = Vec::new();
        for _ in 0..8 {
            delays.push(backoff.next(dead).as_secs());
        }
        assert_eq!(delays, vec![1, 2, 4, 8, 16, 30, 30, 30], "got {delays:?}");
    }

    #[test]
    fn a_stable_service_that_dies_restarts_immediately() {
        // The shutdown case in reverse: a service that ran healthily for a long time
        // and then exited (a deploy, an operator stop) is not a crash loop, so the next
        // attempt does not make the operator wait.
        let mut backoff = Backoff::default();
        let dead = std::time::Duration::from_secs(0);
        // Two quick failures first, to put the backoff into its escalated state.
        backoff.next(dead);
        backoff.next(dead);
        let stable = std::time::Duration::from_secs(20);
        // A stable run resets the backoff to its base delay, so the restart is not
        // made to wait by earlier crashes.
        assert_eq!(backoff.next(stable).as_secs(), 1);
        // ...and subsequent quick failures start escalating again from the base.
        assert_eq!(backoff.next(dead).as_secs(), 2);
    }
    use super::*;
    use crate::output::testutil::{cleanup, temp_dir};

    #[test]
    fn a_nonexistent_binary_is_a_clear_error_naming_both_places() {
        let err = locate("manarouter-definitely-not-a-real-binary").unwrap_err();
        let message = err.message;
        assert!(message.contains("beside"), "got: {message}");
        assert!(message.contains("PATH"), "got: {message}");
        assert!(
            message.contains("cargo build --release"),
            "the error must say how to fix it; got: {message}"
        );
    }

    #[test]
    fn an_executable_beside_this_test_binary_is_found_as_a_sibling() {
        // `current_exe` in a test is the test harness under `target/*/deps/`, so a file written there is
        // exactly the sibling case. Skipped rather than failed if the directory is not writable, since
        // that is an environment property and not the behaviour under test.
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let Some(dir) = exe.parent() else { return };
        let probe = dir.join("mr-serve-locate-probe");
        if std::fs::write(&probe, b"#!/bin/sh\n").is_err() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755));

        let found = locate("mr-serve-locate-probe");
        let _ = std::fs::remove_file(&probe);

        match found {
            Ok(Located::Sibling(p)) => assert_eq!(p.file_name().unwrap(), "mr-serve-locate-probe"),
            other => panic!("expected a sibling match, got {other:?}"),
        }
    }

    #[test]
    fn a_non_executable_file_is_not_mistaken_for_a_binary() {
        // Otherwise the failure surfaces as a bare `Permission denied` from `spawn`, with no hint that
        // the path chosen was the wrong one.
        let dir = temp_dir("serve-non-executable");
        let plain = dir.join("not-executable");
        std::fs::write(&plain, b"data").expect("write");
        let verdict = is_executable(&plain);
        cleanup(&dir);
        assert!(!verdict);
    }

    #[test]
    fn an_executable_file_is_recognised() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("serve-executable");
        let script = dir.join("script");
        std::fs::write(&script, b"#!/bin/sh\n").expect("write");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let verdict = is_executable(&script);
        cleanup(&dir);
        assert!(verdict);
    }

    #[test]
    fn a_directory_is_never_a_binary() {
        // `metadata().is_file()` is what stops a directory named like the binary from being "found" and
        // then failing at `spawn` with EISDIR.
        let dir = temp_dir("serve-directory");
        let verdict = is_executable(&dir);
        cleanup(&dir);
        assert!(!verdict);
    }

    #[test]
    fn the_port_label_says_where_the_value_came_from() {
        assert_eq!(port_label(Some(20900), "relay.port"), "port 20900");
        assert_eq!(port_label(None, "relay.port"), "relay.port from config");
    }

    #[test]
    fn a_port_that_accepts_a_connection_counts_as_listening() {
        // Bind a real loopback listener; the probe must find it. This is the exact situation the
        // pre-flight check exists for: the installer's systemd units already own the ports.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        assert!(a_service_is_listening_on(port));
    }

    #[test]
    fn a_port_with_no_listener_is_not_listening() {
        // Bind, note the OS-assigned port, and deliberately drop the listener before probing: the
        // socket is released, so nothing is answering there any more.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        assert!(!a_service_is_listening_on(port));
    }

    // Stubs shaped exactly like the real `sigint.recv()`/`sigterm.recv()` futures
    // (`Output = Option<()>`, resolving `Some(())` when the signal arrives): an mpsc receive, so
    // `backoff_interrupted` can be driven here without real signals or the tokio `test-util`
    // feature this crate deliberately does not carry.

    #[tokio::test]
    async fn a_signal_during_the_backoff_sleep_interrupts_it() {
        // The bug this module's fix exists for: Ctrl-C during the backoff used to be buffered
        // until the sleep ended, restarting a service the operator had just asked to stop.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        tx.send(()).expect("send");
        let interrupt = async move { rx.recv().await };
        let verdict = backoff_interrupted(
            std::time::Duration::from_secs(30),
            interrupt,
            std::future::pending(),
        )
        .await;
        assert_eq!(verdict, Some("SIGINT"));
    }

    #[tokio::test]
    async fn a_signal_during_the_backoff_sleep_interrupts_it_as_sigterm() {
        // Same path, other signal: whichever of the two arrives first wins, as in the main select.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        tx.send(()).expect("send");
        let terminate = async move { rx.recv().await };
        let verdict = backoff_interrupted(
            std::time::Duration::from_secs(30),
            std::future::pending(),
            terminate,
        )
        .await;
        assert_eq!(verdict, Some("SIGTERM"));
    }

    #[tokio::test]
    async fn a_backoff_sleep_without_a_signal_runs_to_completion() {
        // The restart path must still be reached when the operator does not interrupt: with both
        // signal stubs pending, the sleep wins (a short real delay; a paused tokio clock would
        // need the `test-util` feature this crate deliberately does not carry).
        let verdict = backoff_interrupted(
            std::time::Duration::from_millis(10),
            std::future::pending(),
            std::future::pending(),
        )
        .await;
        assert_eq!(verdict, None);
    }
}

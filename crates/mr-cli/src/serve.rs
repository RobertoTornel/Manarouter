//! `mr serve` — run the relay and the conductor together, for a foreground session.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::sync::watch;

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
        if tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .is_err()
        {
            // The group belongs to the child we just signalled.
            unsafe { libc::killpg(self.pgid, libc::SIGKILL) };
            let _ = self.child.wait().await;
        }
        tracing::debug!(service = self.name, "stopped");
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }
}

pub async fn run(cmd: ServeCmd, ctx: &Ctx) -> Result<(), CliError> {
    let relay_args = cmd
        .relay_port
        .map(|port| vec!["--port".to_owned(), port.to_string()])
        .unwrap_or_default();
    let conductor_env: Vec<_> = [
        (CONTROL_PORT_ENV, cmd.control_port),
        ("MANAROUTER_RELAY_PORT", cmd.relay_port),
    ]
    .into_iter()
    .filter_map(|(name, port)| Some((name, port?.to_string())))
    .collect();

    // Keep the diagnostic for a complete installation already listening. One occupied port
    // must not prevent the service on the other port from starting.
    let config = ctx.load().unwrap_or_default();
    let relay_port = cmd.relay_port.unwrap_or(config.relay.port);
    let control_port = cmd.control_port.unwrap_or(config.control.port);
    if relay_port != control_port && [relay_port, control_port].into_iter().all(is_listening) {
        return Err(CliError::failure(format!(
            "both the relay port ({relay_port}) and the control port ({control_port}) are already answering"
        )));
    }

    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|e| CliError::failure(format!("could not listen for SIGINT: {e}")))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|e| CliError::failure(format!("could not listen for SIGTERM: {e}")))?;
    let (shutdown, exit) = watch::channel(());
    let signals = async {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
        let _ = shutdown.send(());
    };
    tokio::join!(
        signals,
        supervise(
            "relay",
            "manarouter-relay",
            &relay_args,
            &conductor_env,
            exit.clone(),
            ctx.json
        ),
        supervise(
            "conductor",
            "manarouter-conductor",
            &[],
            &conductor_env,
            exit,
            ctx.json,
        ),
    );
    Ok(())
}

async fn supervise(
    service: &'static str,
    binary: &str,
    args: &[String],
    env: &[(&str, String)],
    mut shutdown: watch::Receiver<()>,
    quiet: bool,
) {
    let mut backoff = Backoff::default();
    while matches!(shutdown.has_changed(), Ok(false)) {
        let started = Instant::now();
        let detail = match locate(binary).and_then(|located| {
            let child = Child::spawn(service, located.path(), args, env)?;
            if !quiet {
                say(format!(
                    "{service} started from {} ({})",
                    located.path().display(),
                    located.where_()
                ));
            }
            Ok(child)
        }) {
            Ok(mut child) => {
                let status = tokio::select! {
                    _ = shutdown.changed() => {
                        child.stop().await;
                        return;
                    }
                    status = child.wait() => status,
                };
                match status {
                    Ok(status) => status.to_string(),
                    Err(error) => {
                        child.stop().await;
                        error.to_string()
                    }
                }
            }
            Err(error) => error.message,
        };
        let delay = backoff.next(started.elapsed());
        warn(format!(
            "{service}: {detail}. Retrying in {}s.",
            delay.as_secs()
        ));
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(delay) => {},
        }
    }
}

fn is_listening(port: u16) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ]
    .into_iter()
    .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok())
}

struct Backoff {
    current: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            current: Duration::from_secs(1),
        }
    }
}

impl Backoff {
    fn next(&mut self, uptime: Duration) -> Duration {
        if uptime >= Duration::from_secs(15) {
            self.current = Duration::from_secs(1);
        }
        let delay = self.current;
        self.current = (delay * 2).min(Duration::from_secs(30));
        delay
    }
}

#[cfg(test)]
mod tests {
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

    #[tokio::test]
    async fn shutdown_cancels_pending_restart() {
        let (shutdown, exit) = watch::channel(());
        shutdown.send(()).unwrap();
        tokio::time::timeout(
            Duration::from_secs(1),
            supervise("missing", "manarouter-test-missing", &[], &[], exit, true),
        )
        .await
        .expect("shutdown during a restart must be prompt");
    }
}

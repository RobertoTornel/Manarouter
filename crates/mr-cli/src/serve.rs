use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::output::{say, warn, CliError};
use crate::Ctx;

const CONTROL_PORT_ENV: &str = "MANAROUTER_CONTROL_PORT";

#[derive(clap::Args, Debug)]
pub struct ServeCmd {
    #[arg(
        long,
        value_name = "PORT",
        help = "Relay (data plane) port; defaults to config.json's `relay.port` (20900)."
    )]
    pub relay_port: Option<u16>,
    #[arg(
        long = "control-port",
        value_name = "PORT",
        help = "Conductor + panel port; defaults to config.json's `control.port` (20901)."
    )]
    pub control_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Located {
    Sibling(PathBuf),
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

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

struct Child {
    name: &'static str,
    child: tokio::process::Child,
    pgid: libc::pid_t,
}

impl Child {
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

    async fn stop(&mut self) {
        unsafe {
            libc::killpg(self.pgid, libc::SIGTERM);
        }
        if tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .is_err()
        {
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

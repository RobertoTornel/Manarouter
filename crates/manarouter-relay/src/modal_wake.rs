//! Auto-start for a down GPU rental: trigger the `modal deploy` of the staged bundle, and let the
//! request hold through the boot.
//!
//! # What this module is for
//!
//! A `modal-vllm` endpoint whose app is scaled to zero — never deployed, scaled down, or still
//! loading weights — answers a dial with a refused connection or a 502/503, and stays that way
//! until the app is re-deployed. The conductor already knows how to do that on demand
//! (`gpu_api::deploy_deployment`), and it is the one that stages the bundle this module finds.
//! This is the same action on the request path: when the `auto_start_rentals` flag is on and a
//! dial meets a down signal, the relay deploys the account's bundle and holds the client's request,
//! re-dialling on a growing backoff, until the provider's cold-start budget elapses. Only then does
//! the ordinary park and failover run, exactly as when the flag is off.
//!
//! Three things make the wake either work or fall back to today's behaviour, and each is checked
//! at wake time, honestly:
//!
//! * **The staged bundle.** The conductor writes
//!   `$MANAROUTER_CONFIG_DIR/gpu-deploys/{provider}/{account}/modal_app.py`. Without that file
//!   there is nothing to deploy: the wake reports it, logs it once per pair, and the request parks
//!   exactly as it does today.
//! * **The credential.** The vault id `rental:<account>` holds the combined Modal credential
//!   `wk-<token_id>.ws-<token_secret>`, the same string the relay already splits for the
//!   `modal-key`/`modal-secret` headers. The CLI authenticates from `MODAL_TOKEN_ID` and
//!   `MODAL_TOKEN_SECRET`, so the wake splits the string into the two halves and hands them over
//!   as environment — never as an argument, where they would sit in `ps`.
//! * **The CLI.** `modal deploy` is run through the PATH, exactly as the conductor runs it:
//!   `sh -c` in the account's staging directory. The deploy is idempotent and rolling, so one
//!   that lands on a running app costs nothing, and the billable boot happens only while the
//!   container is actually down.
//!
//! # Why holding the request is safe
//!
//! Modal's web-server functions queue incoming requests while the container boots, so a dial that
//! lands mid-boot is answered by Modal holding it until the first byte. Holding the client's
//! request through the boot is not a concession to the upstream: it is the shape of the answer
//! the upstream would give for a request that arrives while it is still loading.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long one `modal deploy` may run before it is cut off.
///
/// A boot that has to pull an image and load weights can take a while, but a deploy that has not
/// finished in seven minutes is a broken CLI or a broken credential, and the request's cold-start
/// budget is the honest place to discover that — not another long block on the dial path.
pub const DEPLOY_CAP: Duration = Duration::from_secs(420);

/// How often the same (provider, account) pair may be re-deployed.
///
/// A boot that has begun is in progress: a second deploy is a no-op at best, and a wasted CLI
/// round trip at worst. The interval is measured from the last deploy's start, so a boot that
/// takes ninety seconds is not interrupted by a deploy that started ten seconds into it.
pub const MIN_DEPLOY_INTERVAL: Duration = Duration::from_secs(30);

/// The first re-dial delay of the hold loop, and the ceiling the backoff grows to.
///
/// Five seconds is long enough that a deploy which just started has a chance to answer, and short
/// enough that a request already held for the boot is not punished with a full extra round trip on
/// every probe; fifteen seconds is the ceiling, because past it the probe is slower than the boot
/// it is waiting for and the delay is pure tax on the client.
pub const RETRY_BACKOFF_START: Duration = Duration::from_secs(5);
pub const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(15);

/// The bundle file the conductor stages, one per (provider, account) pair.
pub const BUNDLE_FILENAME: &str = "modal_app.py";
/// The staging tree under the configuration directory.
pub const STAGING_ROOT: &str = "gpu-deploys";

/// Split a stored Modal credential into the two halves the CLI authenticates with.
///
/// The contract is the one the readers already enforce: the conductor's validator
/// (`gpu_api::modal_credential_problem`) rejects a value without exactly one dot, with empty
/// halves, or with whitespace, and the relay's header builder splits on the first dot — so this
/// rejects the same shapes rather than inventing a looser one. The value never leaves this
/// process: it is handed to the CLI as environment, not as an argument, and it is never written to
/// a log line.
pub fn split_credential(credential: &str) -> Option<(String, String)> {
    let mut parts = credential.split('.');
    let id = parts.next().unwrap_or_default();
    let secret = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        // A second dot would corrupt the secret half; the readers already say so.
        return None;
    }
    if id.trim().is_empty() || secret.trim().is_empty() {
        return None;
    }
    if credential.chars().any(char::is_whitespace) {
        return None;
    }
    Some((id.to_owned(), secret.to_owned()))
}

/// The staging directory the conductor wrote the bundle for this pair.
pub fn bundle_dir(config_dir: &Path, provider_id: &str, account_id: &str) -> PathBuf {
    config_dir
        .join(STAGING_ROOT)
        .join(provider_id)
        .join(account_id)
}

/// What asking the waker to start a pair came back with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeOutcome {
    /// A deploy is in flight — this caller started it, or joined one already running. Hold the
    /// request: Modal queues dials that land while the container boots.
    Waking,
    /// A deploy for this pair started less than [`MIN_DEPLOY_INTERVAL`] ago, so this one is
    /// not re-run; the boot it started may still be in progress. Hold the request.
    RecentDeploy,
    /// No bundle is staged for the pair. The wake is impossible; fall back to today's park and
    /// failover, and let the log say so — once, not once per held request.
    NoBundle,
    /// The credential is not shaped like a Modal token pair. Fall back as with [`NoBundle`];
    /// deploying with a mangled half would only 401 and burn the interval.
    NoCredential,
}

impl WakeOutcome {
    /// Whether the request should hold through the boot rather than park now.
    ///
    /// The two "impossible" answers are the ones the dial path treats exactly as if the flag were
    /// off: one dial, the ordinary park, the ordinary failover. That is the contract "flag off
    /// leaves behaviour unchanged" rests on — the fallback is the *same* code path, not a new one.
    pub fn holds(self) -> bool {
        matches!(self, WakeOutcome::Waking | WakeOutcome::RecentDeploy)
    }
}

/// What starts the deploy: the staging directory and the split credential halves. The error is
/// what the log carries; the credential is an environment variable of the child and never appears
/// in it.
type DeployRunner = dyn Fn(PathBuf, String, String) -> Result<(), String> + Send + Sync;
type Pairs = Arc<Mutex<HashMap<(String, String), Arc<PairState>>>>;

/// Per-pair state, shared through the Arc so the detached deploy task can release its mark when
/// the CLI comes back.
#[derive(Default)]
struct PairState {
    /// Deploys currently running for this pair. The mark is set by the starter before the spawn
    /// and released when the CLI returns; everyone else reads it and joins.
    in_flight: AtomicUsize,
    /// When the most recent deploy started, or `None` if none ever did.
    last_deploy: Mutex<Option<Instant>>,
    /// The missing-bundle warning has been logged for this pair; one per pair, not one per request.
    missing_logged: Mutex<bool>,
    /// The same, for a credential the split cannot turn into a token pair.
    credential_logged: Mutex<bool>,
}

/// The process's waker: one shared handle, deciding per pair.
///
/// Clone is cheap — every field is an `Arc` or a path — and a clone is the same waker, which is
/// what lets ten requests on ten threads join one deploy instead of ten-folding it.
#[derive(Clone)]
pub struct ModalWaker {
    /// The configuration directory the staging tree lives under: the relay's own, which honours
    /// `MANAROUTER_CONFIG_DIR` — the same directory the conductor stages into, because both
    /// services get the variable.
    config_dir: PathBuf,
    pairs: Pairs,
    runner: Arc<DeployRunner>,
}

impl ModalWaker {
    /// Build the waker the relay runs: the real CLI, over the given configuration directory.
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self::with_runner(config_dir, run_deploy)
    }

    /// Build a waker over a test's runner: the fake takes the staging directory and the split
    /// credential, and its answer stands in for the CLI's.
    pub fn with_runner<F>(config_dir: impl Into<PathBuf>, runner: F) -> Self
    where
        F: Fn(PathBuf, String, String) -> Result<(), String> + Send + Sync + 'static,
    {
        Self {
            config_dir: config_dir.into(),
            pairs: Arc::new(Mutex::new(HashMap::new())),
            runner: Arc::new(runner),
        }
    }

    /// The configuration directory the staging tree is read from.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The number of deploys currently in flight for this pair.
    ///
    /// Exposed for the tests that pin the dedup: ten held requests must read one, and the mark
    /// must be released when the CLI comes back.
    pub fn in_flight(&self, provider_id: &str, account_id: &str) -> usize {
        let pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs
            .get(&(provider_id.to_owned(), account_id.to_owned()))
            .map(|pair| pair.in_flight.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// When the pair's most recent deploy started, if one ever did.
    pub fn last_deploy(&self, provider_id: &str, account_id: &str) -> Option<Instant> {
        let pairs = Arc::clone(&self.pairs);
        let guard = pairs.lock().unwrap_or_else(|e| e.into_inner());
        let pair = guard.get(&(provider_id.to_owned(), account_id.to_owned()))?;
        let lock = pair.last_deploy.lock().unwrap_or_else(|e| e.into_inner());
        *lock
    }

    /// Ask this pair's endpoint to start, and whether the request should hold.
    ///
    /// The gates run in the order that makes each one's log line honest: the bundle before the
    /// credential (no bundle means no deploy would run at all, so the credential question is
    /// moot), the in-flight mark before the interval (an in-flight deploy is the strongest
    /// "do not run another" signal there is), and the interval last, because it is the one gate
    /// that says "do not run, but keep holding".
    ///
    /// The deploy itself is detached: the caller holds and re-dials on its own schedule, and a
    /// `modal deploy` that runs for two minutes must not pin a request for two minutes. The
    /// detached task is what releases the mark when the CLI comes back.
    pub async fn wake(
        &self,
        provider_id: &str,
        account_id: &str,
        credential: Option<&str>,
    ) -> WakeOutcome {
        let pair = self.pair_state(provider_id, account_id);
        let dir = bundle_dir(&self.config_dir, provider_id, account_id);

        // No bundle: be honest once, and not once per held request. A second request in the same
        // boot finds the flag already set and says nothing, which is the difference between a log
        // the operator reads and a log the operator learns to ignore.
        if !dir.join(BUNDLE_FILENAME).exists() {
            let mut logged = pair
                .missing_logged
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !*logged {
                *logged = true;
                tracing::warn!(
                    provider = %provider_id,
                    account = %account_id,
                    bundle = %dir.display(),
                    "auto-start is on but no deployment bundle is staged; the request will park                      and fail over as before. Stage one with a deployment from the panel, or set                      auto_start_rentals false"
                );
            }
            return WakeOutcome::NoBundle;
        }

        // No usable credential: same honesty, same once-per-pair log. The value is not echoed —
        // a mangled half of a token pair in the journal is how a credential ends up rotated for
        // the wrong reason.
        let Some((token_id, token_secret)) = credential.and_then(split_credential) else {
            let mut logged = pair
                .credential_logged
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !*logged {
                *logged = true;
                tracing::warn!(
                    provider = %provider_id,
                    account = %account_id,
                    "auto-start is on but the account's credential is not a usable Modal token                      pair; the request will park and fail over as before"
                );
            }
            return WakeOutcome::NoCredential;
        };

        // The dedup: the mark flips from 0 to 1 exactly once per deploy, and the flip is the
        // whole decision. Whoever flips it starts the CLI; everyone who finds it already set
        // joins the one in flight, because the deploy that is running is exactly the thing the
        // hold is waiting on. A 0/1 mark that only the starter sets and only the starter's task
        // releases cannot underflow: a joiner never touches it, and that is what keeps a joiner
        // arriving at the same instant as the CLI's completion from corrupting the count.
        let is_starter = pair
            .in_flight
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if !is_starter {
            return WakeOutcome::Waking;
        }
        // The interval: the last deploy is recent enough that a boot may be in progress, and a
        // second one would only race it. Holding is still the right answer — Modal queues dials
        // that land during the boot — so this is a skip of the *deploy*, not of the hold, and
        // the mark is released before the return rather than left to the task that will never
        // run.
        {
            let mut last = pair.last_deploy.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(since) = *last {
                if since.elapsed() < MIN_DEPLOY_INTERVAL {
                    pair.in_flight.store(0, Ordering::SeqCst);
                    return WakeOutcome::RecentDeploy;
                }
            }
            *last = Some(Instant::now());
        }

        // The mark is set, so a request that arrives between now and the spawn sees the in-flight
        // state and joins rather than starting a second deploy of the same app. The task is what
        // releases it, on the CLI's answer. The provider and account are owned copies: the task
        // outlives this call, and a log line that borrows the caller's strings would not compile
        // for the same reason a request that outlives its handler would not.
        let provider_owned = provider_id.to_owned();
        let account_owned = account_id.to_owned();
        let runner = Arc::clone(&self.runner);
        let pair = Arc::clone(&pair);
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                // The runner is the seam a test owns: the real one runs the CLI, the fake one
                // records the call. Either way the deploy is a blocking call, and the cap lives
                // inside it.
                runner(dir.clone(), token_id, token_secret)
            })
            .await;
            match result {
                Ok(Ok(())) => tracing::info!(
                    provider = %provider_owned,
                    account = %account_owned,
                    "auto-start: the deployment finished"
                ),
                Ok(Err(e)) => tracing::warn!(
                    provider = %provider_owned,
                    account = %account_owned,
                    error = %e,
                    "auto-start: the deployment failed; the held requests keep polling their own budget"
                ),
                Err(e) => tracing::warn!(
                    provider = %provider_owned,
                    account = %account_owned,
                    error = %e,
                    "auto-start: the deployment task was dropped"
                ),
            }
            pair.in_flight.store(0, Ordering::SeqCst);
        });
        WakeOutcome::Waking
    }

    fn pair_state(&self, provider_id: &str, account_id: &str) -> Arc<PairState> {
        let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs
            .entry((provider_id.to_owned(), account_id.to_owned()))
            .or_insert_with(|| Arc::new(PairState::default()))
            .clone()
    }
}

/// The real runner: `modal deploy` of the staged bundle, in the account's staging directory,
/// with the credential as environment.
///
/// The command is the conductor's own — `sh -c` of the bundle's line — so the two planes agree
/// on what "deploy" means. Output is appended to a log in the staging directory rather than
/// captured through pipes: a pipe no one drains is a deadlock waiting for a long deploy, and the
/// operator who needs the tail has the directory the bundle is in. The cap is a hard one: a child
/// that is still running at [`DEPLOY_CAP`] is killed, because a deploy that needs more than
/// two minutes is not a cold start and the request's budget is the honest place to say so.
fn run_deploy(dir: PathBuf, token_id: String, token_secret: String) -> Result<(), String> {
    let log_path = dir.join("modal-deploy.last.log");
    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("could not open the deploy log {}: {e}", log_path.display()))?;
    let stderr = stdout.try_clone().map_err(|e| {
        format!(
            "could not open a second handle on the deploy log {}: {e}",
            log_path.display()
        )
    })?;
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg("modal deploy modal_app.py")
        .current_dir(&dir)
        .env("MODAL_TOKEN_ID", &token_id)
        .env("MODAL_TOKEN_SECRET", &token_secret)
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("could not start the modal CLI: {e}"))?;
    let deadline = Instant::now() + DEPLOY_CAP;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "the deployment exited with {status}; the tail is in {}",
                    log_path.display()
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    // The cap is hard: a deploy that outlives it is not a boot, it is a broken
                    // CLI or credential, and holding the mark would only hide that.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "the deployment did not finish within {:?} and was killed",
                        DEPLOY_CAP
                    ));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(format!("could not watch the deployment: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stage a bundle for the pair under a fresh root, the way the conductor does.
    fn stage(root: &std::path::Path, provider: &str, account: &str) {
        let dir = root.join(STAGING_ROOT).join(provider).join(account);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(BUNDLE_FILENAME),
            "app = modal.App()
",
        )
        .unwrap();
    }

    /// Wait for the pair's in-flight mark to drain, with a cap so a leaked mark fails the test
    /// instead of hanging it.
    async fn wait_drained(waker: &ModalWaker, provider: &str, account: &str) {
        for _ in 0..100 {
            if waker.in_flight(provider, account) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "the in-flight mark was still held after 5s: {}",
            waker.in_flight(provider, account)
        );
    }

    #[test]
    fn the_credential_split_accepts_the_shape_the_readers_use_and_rejects_the_rest() {
        // The shape every Modal reader already accepts: `wk-<id>.ws-<secret>`.
        let (id, secret) = split_credential("wk-a1b2c3.ws-9d8e7f").unwrap();
        assert_eq!(id, "wk-a1b2c3");
        assert_eq!(secret, "ws-9d8e7f");

        // No dot at all: one half of a pair is not a pair.
        assert!(split_credential("wk-only").is_none());
        // Empty halves: the split found the dot, not a credential.
        assert!(split_credential(".ws-x").is_none());
        assert!(split_credential("wk-x.").is_none());
        // Whitespace is a paste artifact, and a pasted credential is a rotated one.
        assert!(split_credential("wk-x. ws-y").is_none());
        // More than one dot: the CLI would 401 on a corrupt half.
        assert!(split_credential("wk-x.ws-y.ws-z").is_none());
    }

    #[tokio::test]
    async fn a_missing_bundle_deploys_nothing_and_says_so_once() {
        let root = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(0usize));
        let counted = Arc::clone(&calls);
        let waker = ModalWaker::with_runner(root.path(), move |_dir, _id, _secret| {
            *counted.lock().unwrap() += 1;
            Ok(())
        });
        assert_eq!(
            waker.wake("p", "a", Some("wk-x.ws-y")).await,
            WakeOutcome::NoBundle,
            "no bundle is not a wake"
        );
        assert_eq!(waker.in_flight("p", "a"), 0);
        assert!(waker.last_deploy("p", "a").is_none());
        // A second ask gets the same answer, and the runner still never ran.
        assert_eq!(
            waker.wake("p", "a", Some("wk-x.ws-y")).await,
            WakeOutcome::NoBundle
        );
        assert_eq!(*calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn a_malformed_credential_rejects_without_deploying() {
        let root = tempfile::tempdir().unwrap();
        stage(root.path(), "p", "a");
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&calls);
        let waker = ModalWaker::with_runner(root.path(), move |dir, id, _secret| {
            recorded
                .lock()
                .unwrap()
                .push(format!("{} {}", dir.display(), id));
            Ok(())
        });
        assert_eq!(
            waker.wake("p", "a", Some("no-dot-here")).await,
            WakeOutcome::NoCredential,
            "a one-half credential is not a deploy"
        );
        assert_eq!(
            waker.wake("p", "a", None).await,
            WakeOutcome::NoCredential,
            "no credential at all is the same answer"
        );
        assert!(calls.lock().unwrap().is_empty(), "the runner never ran");
    }

    #[tokio::test]
    async fn ten_held_requests_start_one_deploy() {
        let root = tempfile::tempdir().unwrap();
        stage(root.path(), "p", "a");
        let waker = Arc::new(ModalWaker::with_runner(
            root.path(),
            |_dir, _id, _secret| Ok(()),
        ));
        // The starter holds the mark for the whole pair until the deploy finishes.
        let starter = waker.wake("p", "a", Some("wk-x.ws-y")).await;
        assert_eq!(starter, WakeOutcome::Waking);
        assert_eq!(waker.in_flight("p", "a"), 1, "the starter holds the mark");
        // The other nine requests of the same held moment all join the one deploy: nobody starts
        // a second CLI invocation, and every joiner still holds.
        let mut joins = Vec::new();
        for _ in 0..9 {
            joins.push(waker.wake("p", "a", Some("wk-x.ws-y")).await);
        }
        assert!(
            joins.iter().all(|o| *o == WakeOutcome::Waking),
            "a joiner holds, it does not start a second deploy: {joins:?}"
        );
        assert_eq!(
            waker.in_flight("p", "a"),
            1,
            "the joiners did not start their own deploys"
        );
        // The deploy finishes, the mark drains, and a fresh ask inside the interval is a skip,
        // not a second deploy of the same app.
        wait_drained(&waker, "p", "a").await;
        assert_eq!(
            waker.wake("p", "a", Some("wk-x.ws-y")).await,
            WakeOutcome::RecentDeploy,
            "a boot that just began is not re-deployed"
        );
    }

    #[tokio::test]
    async fn a_failed_deploy_still_releases_the_mark() {
        let root = tempfile::tempdir().unwrap();
        stage(root.path(), "p", "a");
        let waker = ModalWaker::with_runner(root.path(), |_dir, _id, _secret| {
            Err("the CLI said no".to_owned())
        });
        assert_eq!(
            waker.wake("p", "a", Some("wk-x.ws-y")).await,
            WakeOutcome::Waking
        );
        wait_drained(&waker, "p", "a").await;
        // The interval ran regardless of the CLI's answer, so the next wake inside it is a
        // skip, not a second deploy of the same app.
        assert!(
            waker.last_deploy("p", "a").is_some(),
            "a failed deploy still spent the interval"
        );
        assert_eq!(
            waker.wake("p", "a", Some("wk-x.ws-y")).await,
            WakeOutcome::RecentDeploy
        );
    }
}

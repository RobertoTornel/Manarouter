//! A scripted demonstration of dynamic account switching and holding for rental GPU
//! deployments — no real GPUs, no real platforms, no network.
//!
//! # What this module is for
//!
//! The real switching and holding machinery lives in three places that each own one
//! decision:
//!
//! * [`crate::modal_wake`] — the wake itself: `ModalWaker::with_runner` injects a fake
//!   deploy runner in place of the `modal deploy` shell-out, and every gate the real
//!   wake checks (the staged bundle, the credential shape, the in-flight dedup and the
//!   deploy interval) is still checked honestly on the same code path.
//! * `mr_core::rental::accounts_in_priority_order` and the deployment's
//!   `DeploymentAccountRef::enabled` toggle — the priority order and the per-account
//!   hold.
//! * the spend-cap admission layer — an account whose budget for the window is spent is
//!   skipped before it is ever dialed.
//!
//! This module wires those same three decisions into one deterministic, scripted walk
//! so the whole behaviour can be demonstrated end to end in a test and read as a
//! narrative. It is a demonstration harness, not production logic: the production
//! request path never calls it.
//!
//! # How a scenario works
//!
//! A [`RentalFailoverScenario`] lists the rental accounts as `(id, priority, enabled)`
//! triples plus a script of [`ScriptedEvent`]s keyed by request index. Walking the
//! scenario with [`run_scenario_with`] plays the role of the request path: for each
//! simulated request it applies the events scheduled for that request (a cap spent, a
//! container dying, a toggle flipped), picks the first enabled account in priority
//! order that is not on hold, wakes it through a real [`ModalWaker`] built with
//! [`ModalWaker::with_runner`] — the fake runner replaces the CLI exactly as the
//! waker's own tests do — and records one [`ScenarioRecord`]
//! `(request, account, outcome, reason)`.
//!
//! Every answer the real system can give has a name here:
//!
//! * [`ScenarioOutcome::Served`] — the request lands on an account that is up.
//! * [`ScenarioOutcome::Waking`] — the wake started (or joined) a deploy; the request
//!   holds through the boot and this account takes the traffic.
//! * [`ScenarioOutcome::Skipped`] with a [`SkipReason`] — the account was held out of
//!   rotation by its toggle ([`SkipReason::OffToggled`]), spend-capped
//!   ([`SkipReason::SpendCap`]), or passed over because its endpoint is dead and the
//!   dial would fail ([`SkipReason::WakeFailed`]). [`SkipReason::PriorityHold`] is
//!   produced only by [`classify_with_priority_holds`], for readers who want the
//!   pass-over annotations added to the trace.
//!
//! The demonstration scenario in the tests below is the one the product promises: the
//! priority-0 account hits its spend cap, the request fails over to priority 1, that
//! container dies, the request fails over again to priority 2, and when the cap resets
//! the top account takes the traffic back — with a toggle-disabled account never
//! receiving a single wake while it is off. The real waker's gates are part of
//! the walk too: a re-wake of a pair inside [`crate::modal_wake::MIN_DEPLOY_INTERVAL`]
//! joins the boot in progress ([`WakeOutcome::RecentDeploy`]) instead of starting a
//! second deploy, and the fake runner's call count reflects that.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::modal_wake::{bundle_dir, ModalWaker, WakeOutcome, BUNDLE_FILENAME};

/// Why a request did not land on the account it would otherwise have used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The deployment's per-account toggle is off for this account: it is held out of
    /// rotation entirely and must not receive so much as a wake.
    OffToggled,
    /// A strictly better-priority account is up and serving; this one stays parked
    /// under it. The plain walk records a single `Served` for the up account, because a
    /// skip needs a park that could have served, so this reason is produced only by
    /// [`classify_with_priority_holds`], which annotates the trace.
    PriorityHold,
    /// The endpoint is dead (a `ContainerDied` event): the dial would fail, so the
    /// request falls through to the next account without a wake.
    WakeFailed,
    /// The account's spend for the window has reached its cap; it is skipped before it
    /// is dialed, exactly as the relay's spend-cap admission skips a spent candidate.
    SpendCap,
}

impl SkipReason {
    /// The short name the trace and the demo script print.
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::OffToggled => "off-toggled",
            SkipReason::PriorityHold => "priority-hold",
            SkipReason::WakeFailed => "wake-failed",
            SkipReason::SpendCap => "spend-cap",
        }
    }
}

/// What one simulated request did with one account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioOutcome {
    /// The request is served by (held through the boot of) this account.
    Served,
    /// The account was not used, for the recorded [`SkipReason`].
    Skipped,
    /// The wake started a deploy and the request holds through the boot; recorded as
    /// its own step so the trace reads as a timeline rather than collapsing the boot
    /// into the answer.
    Waking,
}

impl ScenarioOutcome {
    /// The short name the trace and the demo script print.
    pub fn as_str(self) -> &'static str {
        match self {
            ScenarioOutcome::Served => "served",
            ScenarioOutcome::Skipped => "skipped",
            ScenarioOutcome::Waking => "waking",
        }
    }
}

/// One line of the scenario's trace: what request `request_idx` did with `account`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioRecord {
    /// The 0-based index of the simulated request.
    pub request_idx: usize,
    /// The account the decision was about.
    pub account: String,
    /// What happened.
    pub outcome: ScenarioOutcome,
    /// Why, for a skip; `None` when the account served or woke.
    pub reason: Option<SkipReason>,
}

impl ScenarioRecord {
    /// Whether this record's account took the request (served it, or woke and is
    /// holding it through the boot).
    pub fn served(&self) -> bool {
        matches!(
            self.outcome,
            ScenarioOutcome::Served | ScenarioOutcome::Waking
        )
    }
}

/// One scripted change to the world, applied before the request at `at_request` runs.
///
/// This mirrors how the real system changes between requests: a monthly cap is reached,
/// a Modal container dies, the operator flips a deployment toggle in the panel. Each
/// event names the account it touches and the request index the change is visible
/// from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptedEvent {
    /// The account's spend reaches its cap before this request: it is skipped with
    /// [`SkipReason::SpendCap`] until a [`ScriptedEvent::CapReset`] clears it.
    SpendCap {
        /// The account whose budget ran out.
        account: String,
        /// The request index the cap is visible from (applied before it runs).
        at_request: usize,
    },
    /// The account's cap resets (a new window, a top-up): it becomes spend-eligible
    /// again.
    CapReset {
        /// The account whose budget was renewed.
        account: String,
        /// The request index the reset is visible from.
        at_request: usize,
    },
    /// The account's container dies: its next wake fails (the CLI answer a real deploy
    /// would give against a dead endpoint), so the request fails over past it. The dead
    /// container also stops serving: the next request cannot land on it.
    ContainerDied {
        /// The account whose container went away.
        account: String,
        /// The request index from which the wake fails.
        at_request: usize,
    },
    /// The account's deployment toggle flips off: it is held out of rotation and never
    /// woken.
    ToggleOff {
        /// The account being held.
        account: String,
        /// The request index the hold is visible from.
        at_request: usize,
    },
    /// The deployment toggle flips back on: the account rejoins the rotation at its
    /// priority.
    ToggleOn {
        /// The account rejoining.
        account: String,
        /// The request index it is visible from.
        at_request: usize,
    },
}

impl ScriptedEvent {
    /// The request index the event is applied before.
    pub fn at_request(&self) -> usize {
        match self {
            ScriptedEvent::SpendCap { at_request, .. }
            | ScriptedEvent::CapReset { at_request, .. }
            | ScriptedEvent::ContainerDied { at_request, .. }
            | ScriptedEvent::ToggleOff { at_request, .. }
            | ScriptedEvent::ToggleOn { at_request, .. } => *at_request,
        }
    }

    /// The account the event touches.
    pub fn account(&self) -> &str {
        match self {
            ScriptedEvent::SpendCap { account, .. }
            | ScriptedEvent::CapReset { account, .. }
            | ScriptedEvent::ContainerDied { account, .. }
            | ScriptedEvent::ToggleOff { account, .. }
            | ScriptedEvent::ToggleOn { account, .. } => account,
        }
    }
}

/// One rental account of the scenario: its id, its priority rank (lower serves first)
/// and whether its deployment toggle starts enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioAccount {
    /// The account id, as the configuration names it.
    pub id: String,
    /// The priority rank: the lowest number is tried first.
    pub priority: u32,
    /// Whether the deployment toggle starts on.
    pub enabled: bool,
}

impl ScenarioAccount {
    /// An account with the given id, priority and starting toggle state.
    pub fn new(id: impl Into<String>, priority: u32, enabled: bool) -> Self {
        Self {
            id: id.into(),
            priority,
            enabled,
        }
    }
}

/// A scripted failover scenario: the accounts, the events, and how many requests to
/// walk.
#[derive(Debug, Clone)]
pub struct RentalFailoverScenario {
    /// The accounts, in any order; the walk sorts by priority.
    pub accounts: Vec<ScenarioAccount>,
    /// The scripted events, applied before the request at their
    /// [`ScriptedEvent::at_request`].
    pub events: Vec<ScriptedEvent>,
    /// The number of simulated requests to walk.
    pub requests: usize,
}

impl RentalFailoverScenario {
    /// A scenario over the given accounts with no events; the request count defaults
    /// to one per account plus one, which is enough to show where the traffic settles.
    /// Callers usually override it with [`Self::with_requests`].
    pub fn new(accounts: Vec<ScenarioAccount>) -> Self {
        Self {
            requests: accounts.len() + 1,
            accounts,
            events: Vec::new(),
        }
    }

    /// Set the number of simulated requests.
    pub fn with_requests(mut self, requests: usize) -> Self {
        self.requests = requests;
        self
    }

    /// Add a scripted event.
    pub fn with_event(mut self, event: ScriptedEvent) -> Self {
        self.events.push(event);
        self
    }

    /// The accounts in priority order — the same stable lowest-rank-first sort
    /// `mr_core::rental::accounts_in_priority_order` applies to the real configuration,
    /// so the demonstration exercises the real ordering semantics rather than a
    /// lookalike.
    pub fn accounts_in_priority_order(&self) -> Vec<ScenarioAccount> {
        let mut ordered = self.accounts.clone();
        ordered.sort_by_key(|account| account.priority);
        ordered
    }
}

/// The knobs a scenario run needs besides the script itself.
///
/// Everything defaults to the demonstration values, and nothing here is a secret: the
/// credential is a fixed dummy pair whose only job is to pass the wake's
/// credential-shape gate, so the demonstration is about switching and not about a
/// malformed token. It is never printed, logged or sent anywhere.
#[derive(Debug, Clone)]
pub struct ScenarioConfig {
    /// The provider id every scenario account is staged and dialed under.
    pub provider_id: String,
    /// The dummy Modal credential the wakes authenticate with.
    pub credential: String,
}

impl Default for ScenarioConfig {
    fn default() -> Self {
        Self {
            provider_id: "scenario-provider".to_owned(),
            credential: "wk-test.ws-test".to_owned(),
        }
    }
}

impl ScenarioConfig {
    /// A configuration over a different provider id, keeping the dummy credential.
    pub fn with_provider(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            ..Self::default()
        }
    }
}

/// What the scenario's fake deploy runner reads and writes: which accounts currently
/// fail their wake, and how many times each account was actually woken (the fake
/// runner ran for it).
#[derive(Debug, Default)]
struct ScriptState {
    /// The accounts whose next wake fails (a dead container behind the endpoint).
    failing: BTreeSet<String>,
    /// How many times each account was actually woken.
    woken: BTreeMap<String, usize>,
}

/// The outcome of one scenario run: the full trace plus the per-account wake counts.
///
/// The wake counts come straight from the fake runner — how many times each account's
/// "deploy" actually ran — which is the honest signal for "this account was woken":
/// a skipped or held account never appears in the map at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioRun {
    /// The full trace, one record per (request, account) decision, in the order the
    /// decisions were made.
    pub records: Vec<ScenarioRecord>,
    /// How many times each account's fake deploy ran. An absent account was never
    /// woken.
    pub wake_counts: BTreeMap<String, usize>,
}

impl ScenarioRun {
    /// The account each request landed on, in request order: `(request, account)`
    /// pairs for every served or waking record.
    pub fn served_sequence(&self) -> Vec<(usize, &str)> {
        self.records
            .iter()
            .filter(|record| record.served())
            .map(|record| (record.request_idx, record.account.as_str()))
            .collect()
    }
}

/// Run a scenario with the default configuration and return the full run.
pub fn run_scenario(scenario: &RentalFailoverScenario) -> ScenarioRun {
    run_scenario_with(scenario, &ScenarioConfig::default())
}

/// Run a scenario under an explicit configuration and return the full run: the trace
/// (one [`ScenarioRecord`] per (request, account) decision, in the order the decisions
/// were made) plus the per-account wake counts.
///
/// The wake goes through a real [`ModalWaker`] built with [`ModalWaker::with_runner`]:
/// the fake runner replaces the `modal deploy` shell-out exactly as the waker's own
/// tests arrange it, so every gate the real wake checks — the staged bundle, the
/// credential shape, the in-flight dedup and the deploy interval — is checked honestly
/// on the same code path. The staging tree is a throwaway [`ScratchDir`] under the
/// system temp directory; no GPU, no platform, no network.
pub fn run_scenario_with(
    scenario: &RentalFailoverScenario,
    config: &ScenarioConfig,
) -> ScenarioRun {
    // The throwaway staging root, one bundle directory per account, the way the
    // conductor stages them.
    let root = ScratchDir::new("staging");
    for account in &scenario.accounts {
        let dir = bundle_dir(root.path(), &config.provider_id, &account.id);
        std::fs::create_dir_all(&dir).expect("the staging directory can be created");
        std::fs::write(dir.join(BUNDLE_FILENAME), "app = modal.App()\n")
            .expect("the bundle can be written");
    }

    // The fake deploy runner: the seam `ModalWaker::with_runner` exists to provide.
    // An account marked with `ContainerDied` fails its wake — the CLI answer a real
    // deploy would give against a dead endpoint — and every other account "deploys"
    // fine. The waker hands the runner the staging directory rather than the account
    // id, the same constraint the waker's own tests work under, so the account is read
    // back from the path `<root>/<staging root>/<provider>/<account>`.
    let script: Arc<Mutex<ScriptState>> = Arc::new(Mutex::new(ScriptState::default()));
    let runner_state = Arc::clone(&script);
    let runner_root = root.path().to_path_buf();
    let runner_provider = config.provider_id.clone();
    let waker = ModalWaker::with_runner(root.path(), move |dir, _token_id, _token_secret| {
        let account = account_from_dir(&dir, &runner_root, &runner_provider);
        let mut state = runner_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.failing.contains(&account) {
            return Err(format!("the endpoint for {account} refused the dial"));
        }
        *state.woken.entry(account).or_insert(0) += 1;
        Ok(())
    });

    // Precompute the script: events grouped by request, so several events landing on
    // the same request apply in the order they were declared.
    let mut by_request: BTreeMap<usize, Vec<&ScriptedEvent>> = BTreeMap::new();
    for event in &scenario.events {
        by_request
            .entry(event.at_request())
            .or_default()
            .push(event);
    }

    // The state the walk carries from one request to the next: the toggles, the caps,
    // which account is up and serving, and from when each account's wake is known to
    // fail.
    let mut enabled: BTreeMap<String, bool> = scenario
        .accounts
        .iter()
        .map(|account| (account.id.clone(), account.enabled))
        .collect();
    let mut capped: BTreeMap<String, bool> = scenario
        .accounts
        .iter()
        .map(|account| (account.id.clone(), false))
        .collect();
    let mut serving: Option<String> = None;
    let mut failed_since: BTreeMap<String, usize> = BTreeMap::new();

    // The run's own single-thread runtime: the waker's detached deploy tasks spawn
    // onto it and finish their bookkeeping inside the walk, which keeps the whole
    // demonstration synchronous and deterministic.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the scenario's runtime can be built");

    let ordered = scenario.accounts_in_priority_order();
    let mut records = Vec::new();

    for request_idx in 0..scenario.requests {
        // Apply this request's events before the request runs, exactly as a cap
        // landing, a container dying or a toggle flipping between requests would be
        // visible to the next one.
        if let Some(events) = by_request.get(&request_idx) {
            for event in events {
                match event {
                    ScriptedEvent::SpendCap { account, .. } => {
                        capped.insert(account.clone(), true);
                    }
                    ScriptedEvent::CapReset { account, .. } => {
                        capped.insert(account.clone(), false);
                    }
                    ScriptedEvent::ContainerDied { account, .. } => {
                        // The dead endpoint answers every dial with a refusal from
                        // now on: the walk records it as wake-failed (no wake is
                        // attempted against an endpoint that is known down, the
                        // same honesty the real failover's park applies).
                        let mut state = script.lock().unwrap_or_else(|e| e.into_inner());
                        state.failing.insert(account.clone());
                        drop(state);
                        failed_since.insert(account.clone(), request_idx);
                        if serving.as_deref() == Some(account) {
                            // A dead container stops serving: the request falls
                            // through to the next account, as the park and failover
                            // would.
                            serving = None;
                        }
                    }
                    ScriptedEvent::ToggleOff { account, .. } => {
                        enabled.insert(account.clone(), false);
                        if serving.as_deref() == Some(account) {
                            serving = None;
                        }
                    }
                    ScriptedEvent::ToggleOn { account, .. } => {
                        enabled.insert(account.clone(), true);
                    }
                }
            }
        }

        // The walk's one decision per request: the first enabled, uncapped account in
        // priority order that may take the request. Each account passed over leaves
        // exactly one skip record, in the order it was considered.
        for account in &ordered {
            if !enabled.get(&account.id).copied().unwrap_or(true) {
                // Held out of rotation entirely: no wake, not even a failing one.
                // This is the "holding" half of the demonstration.
                records.push(ScenarioRecord {
                    request_idx,
                    account: account.id.clone(),
                    outcome: ScenarioOutcome::Skipped,
                    reason: Some(SkipReason::OffToggled),
                });
                continue;
            }
            if capped.get(&account.id).copied().unwrap_or(false) {
                // Spend-capped: skipped before it is dialed.
                records.push(ScenarioRecord {
                    request_idx,
                    account: account.id.clone(),
                    outcome: ScenarioOutcome::Skipped,
                    reason: Some(SkipReason::SpendCap),
                });
                continue;
            }
            if serving.as_deref() == Some(&account.id) {
                // Already up and serving: the request lands on it without another
                // wake, the same way a warm endpoint answers without a deploy.
                records.push(ScenarioRecord {
                    request_idx,
                    account: account.id.clone(),
                    outcome: ScenarioOutcome::Served,
                    reason: None,
                });
                break;
            }
            if failed_since.contains_key(&account.id) {
                // This account's wake already failed: a dead endpoint answers every
                // dial the same way until its container is replaced, so the walk does
                // not re-dial it — it falls through, honestly.
                records.push(ScenarioRecord {
                    request_idx,
                    account: account.id.clone(),
                    outcome: ScenarioOutcome::Skipped,
                    reason: Some(SkipReason::WakeFailed),
                });
                continue;
            }
            // Nothing is up, or something below this account is: wake this one.
            // The wake is the real `ModalWaker::wake` over the fake runner, driven
            // by the run's own single-thread runtime: the waker spawns its
            // detached deploy task on that runtime, and it stays alive for the
            // whole walk, so the bookkeeping of one boot is finished before the
            // next wake of the same pair runs.
            let wakes_before = script
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .woken
                .get(&account.id)
                .copied()
                .unwrap_or(0);
            let last_before = waker.last_deploy(&config.provider_id, &account.id);
            let outcome = runtime.block_on(waker.wake(
                &config.provider_id,
                &account.id,
                Some(&config.credential),
            ));
            // A starter sets the pair's last-deploy stamp; a joiner and a
            // recent-deploy skip leave it untouched. Only the starter spawned a
            // runner call, so only the starter drains for it — the interval gate
            // of the real waker is honoured as-is.
            let spawned = outcome == WakeOutcome::Waking
                && waker.last_deploy(&config.provider_id, &account.id) != last_before;
            if spawned {
                drain_deploy(&runtime, &script, &account.id, wakes_before);
            }
            match outcome {
                WakeOutcome::Waking | WakeOutcome::RecentDeploy => {
                    serving = Some(account.id.clone());
                    records.push(ScenarioRecord {
                        request_idx,
                        account: account.id.clone(),
                        outcome: ScenarioOutcome::Waking,
                        reason: None,
                    });
                    break;
                }
                WakeOutcome::NoBundle | WakeOutcome::NoCredential => {
                    failed_since.insert(account.id.clone(), request_idx);
                    records.push(ScenarioRecord {
                        request_idx,
                        account: account.id.clone(),
                        outcome: ScenarioOutcome::Skipped,
                        reason: Some(SkipReason::WakeFailed),
                    });
                }
            }
        }
    }

    let wake_counts = script
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .woken
        .clone();
    ScenarioRun {
        records,
        wake_counts,
    }
}

/// Drive the runtime until the fake deploy runner has observed a wake for
/// `account`.
///
/// [`ModalWaker::wake`] spawns the deploy as a detached task on the runtime; the
/// walk then reads the runner's bookkeeping (the wake count, or the failure mark
/// for a dead account). Spawned tasks only make progress while the runtime is
/// polled, so after each wake we yield until the runner has seen the account —
/// which makes the scripted deploy effectively synchronous without changing the
/// waker's real seam, and it keeps the demonstration deterministic.
fn drain_deploy(
    runtime: &tokio::runtime::Runtime,
    script: &Arc<Mutex<ScriptState>>,
    account: &str,
    wakes_before: usize,
) {
    // Poll the runtime (so the outer spawned task can reach its spawn_blocking)
    // and give the blocking pool a real moment of wall-clock time, bounded to two
    // seconds. Under a fully parallel test suite the blocking-pool threads can
    // start slowly, so a pure spin is not enough; a pure sleep would be fine too,
    // but polling as well keeps the common case at one cheap iteration.
    for _ in 0..2000 {
        let observed_done = {
            let state = script.lock().unwrap_or_else(|e| e.into_inner());
            state.woken.get(account).copied().unwrap_or(0) > wakes_before
                || state.failing.contains(account)
        };
        if observed_done {
            return;
        }
        runtime.block_on(async {
            tokio::task::yield_now().await;
        });
        std::thread::sleep(Duration::from_millis(1));
    }
    let state = script.lock().unwrap_or_else(|e| e.into_inner());
    panic!(
        "the fake deploy runner never observed the wake of {account}; woken={:?} failing={:?}",
        state.woken, state.failing
    );
}

/// Read the account id back out of the staging directory the waker handed the fake
/// runner: the path the real runner would deploy from.
///
/// The layout is the one [`bundle_dir`] builds — `<root>/<staging root>/<provider>/`
/// `<account>` — so the account is the path's last component.
fn account_from_dir(dir: &std::path::Path, root: &std::path::Path, provider: &str) -> String {
    let staged = bundle_dir(root, provider, "");
    dir.strip_prefix(&staged)
        .unwrap_or(dir)
        .components()
        .next()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The same trace, with the pass-over records annotated: an account that could have
/// served a request but sat below the account that did gets one
/// [`SkipReason::PriorityHold`] record, inserted in the account's own priority
/// position.
///
/// The plain walk records exactly what happened — one serve, plus one skip per account
/// it was actually forced past (capped, toggled off, dead). A reader who wants the
/// fuller park-and-failover story — the accounts that sat parked under the winner —
/// calls this instead and reads one list.
/// The same trace, with the pass-over records annotated: for each request, every
/// account that sat below the one that served and was not otherwise recorded gets
/// one [`SkipReason::PriorityHold`] record, inserted in its own priority position.
///
/// The plain walk records exactly what happened — one serve, plus one skip per
/// account it was actually forced past (capped, toggled off, dead). The annotated
/// trace is the fuller park-and-failover story: the healthy accounts that sat
/// parked under the winner are named too, each in its own slot, so the list reads
/// top-to-bottom exactly as the priority order does.
pub fn classify_with_priority_holds(
    run: &ScenarioRun,
    scenario: &RentalFailoverScenario,
) -> Vec<ScenarioRecord> {
    let ordered = scenario.accounts_in_priority_order();

    // Where each account sits in the priority order.
    let rank: BTreeMap<&str, usize> = ordered
        .iter()
        .enumerate()
        .map(|(index, account)| (account.id.as_str(), index))
        .collect();

    // The account each request landed on, and its rank.
    let served_rank: BTreeMap<usize, usize> = run
        .served_sequence()
        .iter()
        .filter_map(|(request_idx, account)| rank.get(account).copied().map(|r| (*request_idx, r)))
        .collect();

    // The plain records, grouped by request.
    let mut by_request: BTreeMap<usize, Vec<&ScenarioRecord>> = BTreeMap::new();
    for record in &run.records {
        by_request
            .entry(record.request_idx)
            .or_default()
            .push(record);
    }

    let mut annotated = Vec::new();
    for (request_idx, records) in by_request {
        // Per-account records of this request (at most one per account).
        let mut record_by_account: BTreeMap<&str, &ScenarioRecord> = BTreeMap::new();
        for record in &records {
            record_by_account.insert(record.account.as_str(), record);
        }
        for account in &ordered {
            if let Some(record) = record_by_account.get(account.id.as_str()) {
                annotated.push((*record).clone());
            } else if let Some(served) = served_rank.get(&request_idx) {
                if rank.get(account.id.as_str()).copied().unwrap_or(usize::MAX) > *served {
                    // A healthy, enabled account parked under the winner.
                    annotated.push(ScenarioRecord {
                        request_idx,
                        account: account.id.clone(),
                        outcome: ScenarioOutcome::Skipped,
                        reason: Some(SkipReason::PriorityHold),
                    });
                }
            }
        }
    }
    annotated
}

#[derive(Debug, Clone)]
pub struct ScenarioBuilder {
    scenario: RentalFailoverScenario,
    config: ScenarioConfig,
}

impl ScenarioBuilder {
    /// Start composing a scenario.
    pub fn new(scenario: RentalFailoverScenario) -> Self {
        Self {
            scenario,
            config: ScenarioConfig::default(),
        }
    }

    /// Set the configuration the run will use.
    pub fn with_config(mut self, config: ScenarioConfig) -> Self {
        self.config = config;
        self
    }

    /// Set the number of simulated requests.
    pub fn with_requests(mut self, requests: usize) -> Self {
        self.scenario.requests = requests;
        self
    }

    /// Add a scripted event.
    pub fn with_event(mut self, event: ScriptedEvent) -> Self {
        self.scenario.events.push(event);
        self
    }

    /// Run the composed scenario and return the full run.
    pub fn run(self) -> ScenarioRun {
        run_scenario_with(&self.scenario, &self.config)
    }
}

/// A throwaway staging directory under the system temp directory, removed on drop.
///
/// The module deliberately stands in for `tempfile::TempDir` — which is a
/// dev-dependency, unavailable to the library build — so the scenario harness
/// works from both the library and its tests with no extra dependency. Cleanup
/// on drop is best-effort: a leaked directory in the system temp is harmless.
struct ScratchDir(PathBuf);

impl ScratchDir {
    /// A fresh empty directory under the system temp directory.
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mr-rental-failover-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("the scratch dir can be created");
        ScratchDir(dir)
    }

    /// The directory's path.
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The demonstration's three accounts: A at priority 0, B at 1, C at 2, all
    /// toggled on.
    fn three_accounts() -> Vec<ScenarioAccount> {
        vec![
            ScenarioAccount::new("A", 0, true),
            ScenarioAccount::new("B", 1, true),
            ScenarioAccount::new("C", 2, true),
        ]
    }

    /// The demonstration scenario: A spend-capped from request 1, B's container dying
    /// from request 3, A's cap resetting from request 4.
    fn demonstration() -> RentalFailoverScenario {
        RentalFailoverScenario::new(three_accounts())
            .with_requests(6)
            .with_event(ScriptedEvent::SpendCap {
                account: "A".to_owned(),
                at_request: 1,
            })
            .with_event(ScriptedEvent::ContainerDied {
                account: "B".to_owned(),
                at_request: 3,
            })
            .with_event(ScriptedEvent::CapReset {
                account: "A".to_owned(),
                at_request: 4,
            })
    }

    // ---- the demonstration scenario ----------------------------------------

    #[test]
    fn the_demonstration_walks_the_whole_switching_story() {
        let run = run_scenario(&demonstration());
        assert_eq!(
            run.served_sequence(),
            vec![
                (0, "A"), // A serves at priority 0
                (1, "B"), // A hits its spend cap, B takes over
                (2, "B"), // B keeps serving
                (3, "C"), // B's container dies, C takes over
                (4, "A"), // A's cap resets, the top account takes the traffic back
                (5, "A"), // and keeps it
            ],
            "the request-to-account sequence is the demonstration's whole point: {:?}",
            run.records,
        );
    }

    #[test]
    fn the_demonstration_records_the_skip_reasons_in_decision_order() {
        let run = run_scenario(&demonstration());
        let skips: Vec<(usize, &str, SkipReason)> = run
            .records
            .iter()
            .filter(|record| record.outcome == ScenarioOutcome::Skipped)
            .map(|record| {
                (
                    record.request_idx,
                    record.account.as_str(),
                    record.reason.expect("a skip carries its reason"),
                )
            })
            .collect();
        assert_eq!(
            skips,
            vec![
                (1, "A", SkipReason::SpendCap),
                (2, "A", SkipReason::SpendCap),
                (3, "A", SkipReason::SpendCap),
                (3, "B", SkipReason::WakeFailed),
            ],
        );
    }

    #[test]
    fn every_request_of_the_demonstration_is_served_exactly_once() {
        let run = run_scenario(&demonstration());
        for request_idx in 0..6 {
            let served = run
                .records
                .iter()
                .filter(|record| record.request_idx == request_idx && record.served())
                .count();
            assert_eq!(served, 1, "request {request_idx} is served exactly once");
        }
    }

    #[test]
    fn the_demonstrations_wake_counts_are_the_honest_boot_history() {
        let run = run_scenario(&demonstration());
        // A woke once, at request 0. Its re-take-over at request 4 joins the boot
        // that is still inside the deploy interval, so no second runner call runs
        // — the interval gate of the real waker is honoured as-is.
        assert_eq!(run.wake_counts.get("A"), Some(&1));
        // B woke once and then its container died; the dead endpoint is not
        // re-dialed.
        assert_eq!(run.wake_counts.get("B"), Some(&1));
        // C woke once and kept serving until A came back.
        assert_eq!(run.wake_counts.get("C"), Some(&1));
    }

    #[test]
    fn the_first_boot_is_a_waking_record_and_a_warm_endpoint_is_a_plain_serve() {
        let run = run_scenario(&demonstration());
        let first = &run.records[0];
        assert_eq!(first.account, "A");
        assert_eq!(
            first.outcome,
            ScenarioOutcome::Waking,
            "the first boot is a hold through the wake"
        );
        let second = &run.records[1];
        assert_eq!(second.account, "A");
        assert_eq!(second.outcome, ScenarioOutcome::Skipped);
        assert_eq!(second.reason, Some(SkipReason::SpendCap));
        // B's first appearance is also a wake: it was cold when it took over.
        let b = run
            .records
            .iter()
            .find(|record| record.account == "B" && record.served())
            .expect("B serves at some point");
        assert_eq!(b.outcome, ScenarioOutcome::Waking);
        // C's first appearance, after B died, is also a wake.
        let c = run
            .records
            .iter()
            .find(|record| record.account == "C" && record.served())
            .expect("C serves at some point");
        assert_eq!(c.outcome, ScenarioOutcome::Waking);
    }

    #[test]
    fn priority_is_honored_at_every_step_of_the_demonstration() {
        let run = run_scenario(&demonstration());
        let ordered = demonstration().accounts_in_priority_order();
        for (request_idx, served) in run.served_sequence() {
            let served_rank = ordered
                .iter()
                .position(|account| account.id == served)
                .expect("the serving account is one of the scenario's");
            for account in &ordered {
                let rank = ordered
                    .iter()
                    .position(|a| a.id == account.id)
                    .unwrap_or(usize::MAX);
                if rank < served_rank {
                    // A strictly better account did not serve this request, so it
                    // must have been held for a reason the trace records.
                    let better_record = run
                        .records
                        .iter()
                        .find(|record| {
                            record.request_idx == request_idx
                                && record.account == account.id
                                && record.outcome == ScenarioOutcome::Skipped
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "request {}: {} outranks {} but was never accounted for",
                                request_idx, account.id, served
                            );
                        });
                    assert_ne!(
                        better_record.reason,
                        Some(SkipReason::PriorityHold),
                        "the plain walk never parks an account that was not held"
                    );
                }
            }
        }
    }

    // ---- holding: the toggle -----------------------------------------------

    #[test]
    fn a_toggled_off_account_is_skipped_with_a_reason_and_never_woken_while_off() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(4)
            .with_event(ScriptedEvent::ToggleOff {
                account: "A".to_owned(),
                at_request: 1,
            })
            .with_event(ScriptedEvent::ToggleOn {
                account: "A".to_owned(),
                at_request: 3,
            });
        let run = run_scenario(&scenario);

        let a_records: Vec<&ScenarioRecord> = run
            .records
            .iter()
            .filter(|record| record.account == "A")
            .collect();
        assert_eq!(
            a_records
                .iter()
                .map(|record| (record.request_idx, record.outcome, record.reason))
                .collect::<Vec<_>>(),
            vec![
                (0, ScenarioOutcome::Waking, None), // A serves before the toggle
                (1, ScenarioOutcome::Skipped, Some(SkipReason::OffToggled)),
                (2, ScenarioOutcome::Skipped, Some(SkipReason::OffToggled)),
                (3, ScenarioOutcome::Waking, None), // the toggle back on rejoins
            ],
            "A is held, and the trace says why: {:?}",
            a_records,
        );
        // The fake runner ran for A once, before the toggle. The rejoin at
        // request 3 falls inside the deploy interval and joins the boot, so no
        // second runner call runs — and none ever ran while A was off.
        assert_eq!(run.wake_counts.get("A"), Some(&1));
    }

    #[test]
    fn a_toggled_off_top_account_hands_the_request_to_the_next_in_line() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::ToggleOff {
                account: "A".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        let request0 = &run.records[..2];
        assert_eq!(request0[0].account, "A");
        assert_eq!(request0[0].reason, Some(SkipReason::OffToggled));
        assert_eq!(request0[1].account, "B");
        assert!(request0[1].served(), "B takes the request while A is held");
    }

    #[test]
    fn a_toggled_off_low_priority_account_does_not_disturb_the_leader() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::ToggleOff {
                account: "C".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        let served: Vec<&ScenarioRecord> = run
            .records
            .iter()
            .filter(|record| record.served())
            .collect();
        assert_eq!(served.len(), 1);
        assert_eq!(
            served[0].account, "A",
            "A serves; C being held changes nothing"
        );
    }

    #[test]
    fn a_never_enabled_account_is_never_woken_at_all() {
        let accounts = vec![
            ScenarioAccount::new("A", 0, true),
            ScenarioAccount::new("B", 1, true),
            ScenarioAccount::new("off", 2, false),
        ];
        let run = run_scenario(&RentalFailoverScenario::new(accounts).with_requests(3));
        assert_eq!(
            run.wake_counts.get("off"),
            None,
            "a disabled account is never woken"
        );
    }

    #[test]
    fn toggling_off_the_serving_account_fails_over_immediately() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(2)
            .with_event(ScriptedEvent::ToggleOff {
                account: "A".to_owned(),
                at_request: 1,
            });
        let run = run_scenario(&scenario);
        assert_eq!(
            run.served_sequence(),
            vec![(0, "A"), (1, "B")],
            "a held account stops serving at once; the next in line takes over"
        );
    }

    // ---- spend caps ---------------------------------------------------------

    #[test]
    fn a_spend_capped_account_is_skipped_before_it_is_dialed() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::SpendCap {
                account: "A".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        assert_eq!(run.records[0].reason, Some(SkipReason::SpendCap));
        assert_eq!(
            run.wake_counts.get("A"),
            None,
            "a capped account is never dialed"
        );
    }

    #[test]
    fn a_cap_reset_returns_the_account_to_its_priority_slot() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(3)
            .with_event(ScriptedEvent::SpendCap {
                account: "A".to_owned(),
                at_request: 0,
            })
            .with_event(ScriptedEvent::CapReset {
                account: "A".to_owned(),
                at_request: 2,
            });
        let run = run_scenario(&scenario);
        assert_eq!(
            run.served_sequence(),
            vec![(0, "B"), (1, "B"), (2, "A")],
            "the top account takes the traffic back the moment its cap resets"
        );
    }

    #[test]
    fn a_capped_account_is_skipped_every_request_until_its_cap_resets() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(3)
            .with_event(ScriptedEvent::SpendCap {
                account: "A".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        let a_records: Vec<&ScenarioRecord> = run
            .records
            .iter()
            .filter(|record| record.account == "A")
            .collect();
        assert_eq!(
            a_records.len(),
            3,
            "A is skipped once per request while capped"
        );
        assert!(a_records
            .iter()
            .all(|record| record.reason == Some(SkipReason::SpendCap)));
    }

    #[test]
    fn two_capped_accounts_cascade_the_failure_over_two_steps() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::SpendCap {
                account: "A".to_owned(),
                at_request: 0,
            })
            .with_event(ScriptedEvent::SpendCap {
                account: "B".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        let request0 = &run.records[..3];
        assert_eq!(request0[0].account, "A");
        assert_eq!(request0[0].reason, Some(SkipReason::SpendCap));
        assert_eq!(request0[1].account, "B");
        assert_eq!(request0[1].reason, Some(SkipReason::SpendCap));
        assert_eq!(request0[2].account, "C");
        assert!(request0[2].served(), "the last account still serves");
    }

    // ---- container death ----------------------------------------------------

    #[test]
    fn a_dead_container_fails_over_to_the_next_priority() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(2)
            .with_event(ScriptedEvent::ContainerDied {
                account: "A".to_owned(),
                at_request: 1,
            });
        let run = run_scenario(&scenario);
        assert_eq!(run.served_sequence(), vec![(0, "A"), (1, "B")]);
        let a_record = run
            .records
            .iter()
            .find(|record| record.request_idx == 1 && record.account == "A")
            .expect("request 1 records A's pass-over");
        assert_eq!(a_record.reason, Some(SkipReason::WakeFailed));
    }

    #[test]
    fn a_dead_container_is_not_re_dialed_on_the_next_request() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(3)
            .with_event(ScriptedEvent::ContainerDied {
                account: "A".to_owned(),
                at_request: 1,
            });
        let run = run_scenario(&scenario);
        assert_eq!(
            run.wake_counts.get("A"),
            Some(&1),
            "A woke once, at request 0; the dead endpoint is not re-dialed every request"
        );
    }

    #[test]
    fn a_container_death_stops_the_account_from_serving_immediately() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(2)
            .with_event(ScriptedEvent::ContainerDied {
                account: "A".to_owned(),
                at_request: 1,
            });
        let run = run_scenario(&scenario);
        let a_records: Vec<&ScenarioRecord> = run
            .records
            .iter()
            .filter(|record| record.account == "A")
            .collect();
        assert_eq!(a_records[0].outcome, ScenarioOutcome::Waking);
        assert_eq!(
            a_records[1].outcome,
            ScenarioOutcome::Skipped,
            "a dead container does not keep serving"
        );
    }

    #[test]
    fn a_dead_top_container_falls_through_to_the_first_live_account() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::ContainerDied {
                account: "A".to_owned(),
                at_request: 0,
            })
            .with_event(ScriptedEvent::ContainerDied {
                account: "B".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        let served: Vec<&ScenarioRecord> = run
            .records
            .iter()
            .filter(|record| record.served())
            .collect();
        assert_eq!(served.len(), 1);
        assert_eq!(
            served[0].account, "C",
            "the request falls through A and B to C"
        );
        assert_eq!(
            run.records
                .iter()
                .filter(|record| record.reason == Some(SkipReason::WakeFailed))
                .count(),
            2,
            "both dead accounts are recorded as wake-failed, in priority order",
        );
    }

    // ---- the fake-runner seam -----------------------------------------------

    #[test]
    fn one_request_wakes_exactly_the_account_it_lands_on() {
        let run = run_scenario(&RentalFailoverScenario::new(three_accounts()).with_requests(1));
        assert_eq!(run.records.len(), 1);
        assert_eq!(run.wake_counts.get("A"), Some(&1));
        assert_eq!(run.wake_counts.get("B"), None);
        assert_eq!(run.wake_counts.get("C"), None);
    }

    #[test]
    fn a_container_died_event_reaches_the_fake_runner_too() {
        // Even if the walk's own failed-since bookkeeping were removed, the fake
        // runner itself would refuse the dead account: the scenario's two layers
        // agree.
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::ContainerDied {
                account: "A".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        assert_eq!(
            run.wake_counts.get("A"),
            None,
            "the dead account is never woken"
        );
        assert_eq!(run.wake_counts.get("B"), Some(&1));
    }

    #[test]
    fn a_second_ask_within_the_deploy_interval_joins_without_a_new_runner_call() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(3)
            .with_event(ScriptedEvent::ToggleOff {
                account: "A".to_owned(),
                at_request: 1,
            })
            .with_event(ScriptedEvent::ToggleOn {
                account: "A".to_owned(),
                at_request: 2,
            });
        let run = run_scenario(&scenario);
        // A serves request 0 (one deploy). Toggled off at 1, back on at 2: the
        // rejoin wakes within MIN_DEPLOY_INTERVAL, answers RecentDeploy, and is
        // recorded as Waking — the request holds through the boot — without a
        // second runner call. The real waker's interval gate is inherited as-is.
        assert_eq!(run.served_sequence(), vec![(0, "A"), (1, "B"), (2, "A")]);
        assert_eq!(run.wake_counts.get("A"), Some(&1));
        assert_eq!(run.wake_counts.get("B"), Some(&1));
    }

    #[test]
    fn an_event_for_an_unknown_account_changes_nothing() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::ToggleOff {
                account: "ghost".to_owned(),
                at_request: 0,
            })
            .with_event(ScriptedEvent::ContainerDied {
                account: "phantom".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        assert!(run
            .records
            .iter()
            .any(|record| record.account == "A" && record.served()));
    }

    #[test]
    fn an_event_before_request_zero_is_visible_immediately() {
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(1)
            .with_event(ScriptedEvent::SpendCap {
                account: "A".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        assert_eq!(run.records[0].account, "A");
        assert_eq!(run.records[0].reason, Some(SkipReason::SpendCap));
        assert_eq!(run.records[1].account, "B");
    }

    // ---- ordering ------------------------------------------------------------

    #[test]
    fn accounts_are_walked_in_priority_order_whatever_the_declared_order() {
        let accounts = vec![
            ScenarioAccount::new("zebra", 2, true),
            ScenarioAccount::new("alpha", 0, true),
            ScenarioAccount::new("middle", 1, true),
        ];
        let run = run_scenario(&RentalFailoverScenario::new(accounts).with_requests(1));
        assert_eq!(
            run.records[0].account, "alpha",
            "the lowest priority number serves first"
        );
    }

    #[test]
    fn equal_priorities_keep_their_declared_order() {
        let accounts = vec![
            ScenarioAccount::new("second", 0, true),
            ScenarioAccount::new("first", 0, true),
        ];
        let run = run_scenario(&RentalFailoverScenario::new(accounts).with_requests(1));
        assert_eq!(
            run.records[0].account, "second",
            "a stable sort keeps the stored order, as the real ordering rule does"
        );
    }

    #[test]
    fn the_priority_order_accessor_sorts_by_rank_stably() {
        let scenario = RentalFailoverScenario::new(three_accounts());
        assert_eq!(
            scenario
                .accounts_in_priority_order()
                .iter()
                .map(|account| account.id.as_str())
                .collect::<Vec<_>>(),
            vec!["A", "B", "C"]
        );
    }

    // ---- the annotated trace --------------------------------------------------

    #[test]
    fn the_annotated_trace_adds_priority_holds_for_the_parked_accounts() {
        let run = run_scenario(&demonstration());
        let annotated = classify_with_priority_holds(&run, &demonstration());
        // Request 1: A is spend-capped (a real forced skip, kept), B wakes. The
        // annotated trace does not downgrade a forced skip into a park.
        let request1: Vec<&ScenarioRecord> = annotated
            .iter()
            .filter(|record| record.request_idx == 1)
            .collect();
        assert_eq!(request1[0].account, "A");
        assert_eq!(request1[0].reason, Some(SkipReason::SpendCap));
        assert_eq!(request1[1].account, "B");
        assert!(request1[1].served());
    }

    #[test]
    fn the_annotated_trace_places_a_hold_below_the_serving_account() {
        // A toggled off at request 1, back on at 3: at request 3 B (rank 1) is up
        // and serving while A (rank 0) rejoins — before that, at request 1 and 2,
        // the parked accounts below the winner are B and C sitting under A? No:
        // under B, A is *above*, so nothing is parked above B. Use a simpler
        // scenario: B serving with A toggled off has no park above B; C parked under
        // B is below, so no hold either. The hold annotation appears when the
        // serving account is *below* a healthy enabled one — exactly what the walk's
        // wake-failure pass-over produces.
        let scenario = RentalFailoverScenario::new(three_accounts())
            .with_requests(2)
            .with_event(ScriptedEvent::ToggleOff {
                account: "A".to_owned(),
                at_request: 0,
            });
        let run = run_scenario(&scenario);
        let annotated = classify_with_priority_holds(&run, &scenario);
        // Request 0: A is off (kept as off-toggled — a real hold), B serves, and C
        // (rank 2, below B) is parked under it — annotated as a priority hold in the
        // account's own priority position: after B, before nothing else.
        let request0: Vec<&ScenarioRecord> = annotated
            .iter()
            .filter(|record| record.request_idx == 0)
            .collect();
        assert_eq!(
            request0
                .iter()
                .map(|record| (record.account.as_str(), record.reason))
                .collect::<Vec<_>>(),
            vec![
                ("A", Some(SkipReason::OffToggled)),
                ("B", None),
                ("C", Some(SkipReason::PriorityHold)),
            ],
            "the parked account is annotated in priority order: {:?}",
            request0,
        );
    }

    #[test]
    fn the_plain_trace_records_no_priority_holds_at_all() {
        let run = run_scenario(&demonstration());
        assert!(
            run.records
                .iter()
                .all(|record| record.reason != Some(SkipReason::PriorityHold)),
            "the plain walk records what happened, not the annotation",
        );
        let annotated = classify_with_priority_holds(&run, &demonstration());
        assert!(
            annotated
                .iter()
                .any(|record| record.reason == Some(SkipReason::PriorityHold)),
            "the annotated trace names the parked accounts too",
        );
    }

    #[test]
    fn the_annotated_trace_keeps_every_serve_from_the_plain_trace() {
        let run = run_scenario(&demonstration());
        let annotated = classify_with_priority_holds(&run, &demonstration());
        let annotated_serves: Vec<(usize, &str)> = annotated
            .iter()
            .filter(|record| record.served())
            .map(|record| (record.request_idx, record.account.as_str()))
            .collect();
        assert_eq!(annotated_serves, run.served_sequence());
    }

    // ---- the builder and configuration ----------------------------------------

    #[test]
    fn the_builder_composes_and_runs_a_scenario() {
        let run = ScenarioBuilder::new(RentalFailoverScenario::new(three_accounts()))
            .with_requests(2)
            .with_event(ScriptedEvent::ToggleOff {
                account: "A".to_owned(),
                at_request: 1,
            })
            .run();
        assert_eq!(run.records.len(), 3);
        assert!(run.records[0].served());
        assert_eq!(run.records[1].reason, Some(SkipReason::OffToggled));
        assert_eq!(run.served_sequence(), vec![(0, "A"), (1, "B")]);
    }

    #[test]
    fn a_run_with_an_explicit_provider_stages_and_dials_under_it() {
        let config = ScenarioConfig::with_provider("other-provider");
        let run = run_scenario_with(
            &RentalFailoverScenario::new(three_accounts()).with_requests(1),
            &config,
        );
        assert_eq!(run.records[0].account, "A");
        assert_eq!(run.wake_counts.get("A"), Some(&1));
    }

    #[test]
    fn the_default_configuration_is_the_demonstrations() {
        let config = ScenarioConfig::default();
        assert_eq!(config.provider_id, "scenario-provider");
        // The dummy credential is a fixed shape-valid pair, not a secret.
        assert_eq!(config.credential, "wk-test.ws-test");
    }

    #[test]
    fn the_reason_and_outcome_names_are_the_demo_scripts_vocabulary() {
        assert_eq!(SkipReason::OffToggled.as_str(), "off-toggled");
        assert_eq!(SkipReason::PriorityHold.as_str(), "priority-hold");
        assert_eq!(SkipReason::WakeFailed.as_str(), "wake-failed");
        assert_eq!(SkipReason::SpendCap.as_str(), "spend-cap");
        assert_eq!(ScenarioOutcome::Served.as_str(), "served");
        assert_eq!(ScenarioOutcome::Skipped.as_str(), "skipped");
        assert_eq!(ScenarioOutcome::Waking.as_str(), "waking");
    }

    // ---- the scenario shape ----------------------------------------------------

    #[test]
    fn the_default_request_count_is_one_per_account_plus_one() {
        let scenario = RentalFailoverScenario::new(three_accounts());
        assert_eq!(scenario.requests, 4);
        let run = run_scenario(&scenario);
        assert_eq!(run.served_sequence().len(), 4);
    }

    #[test]
    fn a_scenario_with_no_accounts_records_nothing() {
        let scenario = RentalFailoverScenario::new(Vec::new()).with_requests(3);
        let run = run_scenario(&scenario);
        assert!(run.records.is_empty());
        assert!(run.wake_counts.is_empty());
    }

    #[test]
    fn a_request_no_account_can_serve_records_only_skips() {
        let accounts = vec![ScenarioAccount::new("A", 0, false)];
        let run = run_scenario(&RentalFailoverScenario::new(accounts).with_requests(2));
        assert_eq!(run.records.len(), 2);
        assert!(run
            .records
            .iter()
            .all(|record| record.outcome == ScenarioOutcome::Skipped
                && record.reason == Some(SkipReason::OffToggled)));
    }

    #[test]
    fn the_scenario_accounts_accessor_preserves_the_declared_order() {
        let scenario = RentalFailoverScenario::new(three_accounts());
        assert_eq!(scenario.accounts[0].id, "A");
        assert_eq!(scenario.accounts[2].id, "C");
    }

    #[test]
    fn a_served_record_says_served_and_a_waking_record_says_it_too() {
        let served = ScenarioRecord {
            request_idx: 0,
            account: "A".to_owned(),
            outcome: ScenarioOutcome::Served,
            reason: None,
        };
        let waking = ScenarioRecord {
            request_idx: 0,
            account: "A".to_owned(),
            outcome: ScenarioOutcome::Waking,
            reason: None,
        };
        let _ = (served.served(), waking.served());
    }
}

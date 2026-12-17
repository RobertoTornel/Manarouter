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

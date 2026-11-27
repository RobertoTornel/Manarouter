//! Counting declared quota windows, generically.
//!
//! # What this is for
//!
//! A provider's allowance is often stated in a shape no upstream reports: "500 requests per
//! minute", "2,000,000 tokens a day", "the weekly pool resets on Monday". Those numbers are facts
//! about a *plan*, not about any single response, so the operator declares them as
//! [`crate::model::QuotaWindow`]s — and until now they were a label: the panel printed them beside
//! whatever the upstream said, and routing ignored them.
//!
//! This module is the part of enforcement that knows nothing about HTTP: given the declared windows
//! and a log of what was actually spent, it answers *is a window full, and when does it come back*.
//! The relay feeds it events and cools an account down on the answer; the conductor can serve the
//! same numbers for display. One implementation, both readers.
//!
//! # Nothing here is provider-specific — with one deliberate exception
//!
//! reports one blended window per pool family and cannot attribute a single request to a pool,
//! the router classifies each dial by its model at dial time and measures the pool from its own
//! ledger. The classification lives on \`SpendPool\` itself; everything else stays generic.
//!
//! # What is counted, and what is deliberately not
//!
//! * **Requests** are counted when the relay dials the account, not when the answer arrives. A
//!   request the upstream refuses still spent a request against a plan's rate, and counting only
//!   the successful ones would let a malfunctioning account be dialled without limit.
//! * **Tokens** are counted from what the upstream reported, and a response that reported nothing
//!   contributes nothing. This *undercounts* a stream whose usage frame never arrived, and that is
//!   the honest direction: the alternative is inventing token counts, and a budget decided from
//!   invented numbers would take a working account out of rotation.
//! * A **\`reset_only\`** window is a reset clock, not a limit. It never makes an account unusable,
//!   because the operator who wrote it said so by leaving every limit at zero.
//! * A **\`provider_declared\`** window has no local basis for a verdict: the upstream's own
//!   \`retry-after\` is what decides, and the relay's cooldown path already handles that. This module
//!   reports it as unmeasured rather than guessing a schedule.
//!
//! # Rolling windows recover gradually, and the reset instant says so
//!
//! A rolling window is not a bucket that empties: it is a moving interval, and a full one becomes
//! usable at the instant the *oldest spend that must age out* does. For a 60-second window of 500
//! requests that has seen 512, the account is usable again 60 seconds after its 13th-oldest request,
//! not 60 seconds after the most recent one. Computing it any other way would park an account for
//! longer than its plan requires, which is the same bug as over-spending it, seen from the other
//! side.
//!
//! A fixed window is the bucket, so it recovers at the boundary and that is what [`WindowSpend`]
//! reports.

use crate::dialect::WindowKind;
use crate::model::QuotaWindow;

/// One thing an account spent, recorded as it happens.
///
/// The token fields are optional because the counts are unknown until the upstream reports them.
/// An event with no token counts is a dialled request whose usage never arrived — a real request
/// against a request budget, and an unknown one against a token budget.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct SpendEvent {
    /// Millisecond timestamp at which the request was dialled.
    pub at_ms: u64,
    /// Prompt tokens the upstream reported, when it reported any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Completion tokens the upstream reported, when it reported any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Upstream-reported spend in US cents, when it reported any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_cents: Option<u64>,
    /// The model the request was dialled with, when the caller knew it.
    ///
    /// The generic windows are provider- and model-agnostic and ignore this field; it exists for
    /// the pooled windows ([\`QuotaWindow::pool\`]), which can only be measured over the spend of
    /// the models that draw on the same pool. \`None\` on a historical or unknown-model row means
    /// the event is credited to *every* pool, never to none — the under-count direction is the one
    /// that spends real allowance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl SpendEvent {
    /// A request dialled at \`at_ms\`, with no reported tokens yet.
    pub const fn request(at_ms: u64) -> Self {
        Self {
            at_ms,
            input_tokens: None,
            output_tokens: None,
            cost_cents: None,
            model: None,
        }
    }

    /// The same event with the upstream's token counts attached.
    pub const fn with_tokens(mut self, input: Option<u64>, output: Option<u64>) -> Self {
        self.input_tokens = input;
        self.output_tokens = output;
        self
    }

    /// The same event with the upstream-reported spend attached.
    pub const fn with_cost_cents(mut self, cost_cents: Option<u64>) -> Self {
        self.cost_cents = cost_cents;
        self
    }

    /// Attribute the dial to the model it was about.
    ///
    /// The pooled windows read this off the event, so a writer that knows the model must say so:
    /// an unattributed event is charged to every pool.
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    /// Total tokens this event is known to have cost. Unknown counts cost nothing, by the rule in
    /// the module docs.
    pub fn tokens(&self) -> u64 {
        self.input_tokens.unwrap_or(0) + self.output_tokens.unwrap_or(0)
    }
}

/// The pools one provider's account can spend against.
///
/// Most providers have one allowance per account. Google Antigravity has several that never
/// touch: the Claude tiers draw on one pool and the Gemini models on another, so a gemini request
/// must not spend claude allowance. Which pool a request spends is decided by the model it was
/// dialled with, at dial time, and stored on the ledger row; the pool enum is only the mapping
/// from model id to allowance, and everything downstream reads that stored name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpendPool {
    /// Claude and GPT tiers, which upstream draws from one allowance (the \`claude\` family of
    /// `antigravityQuotaFamily`: \`claude-*\`, \`cloud-*\`, \`anthropic\`).
    ///
    /// Earlier builds named this pool for the 5.5 tiers alone; those spellings deserialize as
    /// aliases so an existing config or snapshot keeps parsing.
    #[serde(alias = "claude-5-5", alias = "claude55")]
    Claude,
    /// \`gemini-*\`, which upstream reports as its own allowance family.
    Gemini,
    /// Every other model: \`gpt-oss-*\`, tab previews, anything unknown.
    Other,
}

impl SpendPool {
    /// Every pool, for readers that must consider them all.
    pub const ALL: [SpendPool; 3] = [SpendPool::Claude, SpendPool::Gemini, SpendPool::Other];

    /// The stable string stored in the database and reported by the panel.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Other => "other",
        }
    }

    /// Parse the stored string; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" | "claude-5-5" | "claude55" => Some(Self::Claude),
            "gemini" => Some(Self::Gemini),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    /// Whether `model` — already stripped of any `provider/` prefix and lower-cased — is one of
    /// the Claude 5.5 tiers that shares the first pool.
    ///
    /// The two id shapes this router has met are `claude-opus-5-5` and `claude-sonnet-5-5`,
    /// each with a reasoning-suffix variant (`-low`, `-high`, …) that selects a reasoning
    /// level rather than a different model: `claude-sonnet-5.5-low` is the user-reported
    /// spelling of the same tier.
    /// Whether the bare id (provider prefix stripped, lower-cased) is a Claude or GPT model,
    /// which upstream draws from the claude allowance family: claude-*, cloud-*, anthropic.
    fn is_claude(bare: &str) -> bool {
        bare.starts_with("claude-") || bare.starts_with("cloud-") || bare.contains("anthropic")
    }

    /// Whether the bare id is a Gemini model, the family upstream reports with its own
    /// allowance. Mirrors quota/antigravity.rs::quota_family: any id that carries gemini.
    fn is_gemini(bare: &str) -> bool {
        bare.starts_with("gemini-") || bare.contains("gemini")
    }

    /// The pool a request for `model` draws from.
    ///
    /// `None` when no model was recorded: the event is then credited to every pool by the
    /// slicing helper, never to none.
    pub fn for_model(model: Option<&str>) -> Option<Self> {
        let model = model?;
        let normalized = model.trim().trim_start_matches("antigravity/");
        let normalized = normalized.trim_start_matches("agy/");
        let bare = normalized
            .rsplit('/')
            .next()
            .unwrap_or(normalized)
            .to_ascii_lowercase();
        if Self::is_gemini(&bare) {
            Some(Self::Gemini)
        } else if Self::is_claude(&bare) {
            Some(Self::Claude)
        } else {
            Some(Self::Other)
        }
    }

    /// Whether this event counts against `pool`.
    ///
    /// An event whose model is unknown counts against every pool: a generic window reads it through
    /// any pool slice, and a pooled one may then park early — the direction that protects the
    /// operator's allowance rather than spending it behind their back.
    pub fn counts(self, event: &SpendEvent) -> bool {
        match &event.model {
            None => true,
            Some(model) => Self::for_model(Some(model.as_str())) == Some(self),
        }
    }
}

/// The events of one pool, in the order given.
fn events_for_pool(pool: SpendPool, events: &[SpendEvent]) -> Vec<&SpendEvent> {
    events.iter().filter(|event| pool.counts(event)).collect()
}

/// Measure every pooled window of `pool` that constrains anything, at `now_ms`.
///
/// This is [`measure`] restricted to one pool's slice of the ledger: the window arithmetic —
/// rolling and fixed boundaries, per-dimension limits, recovery instants — is the shared
/// implementation, not a re-derivation.
pub fn measure_pools(
    pool: SpendPool,
    windows: &[QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Vec<WindowSpend> {
    let slice = events_for_pool(pool, events);
    windows
        .iter()
        .filter(|window| window.pool == Some(pool) && window.constrains())
        .map(|window| measure_one(window, &slice, now_ms))
        .collect()
}

/// Whether any pooled window of `pool` is full, and when the last full one recovers.
///
/// The latest reset among the full windows wins, for the same reason [`exhaustion`] takes the
/// latest: freeing at the first window would let a request through while a second is still full.
pub fn pools_exhaustion(
    pool: SpendPool,
    windows: &[QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<Exhaustion> {
    let slice = events_for_pool(pool, events);
    let mut worst: Option<Exhaustion> = None;
    for (window_index, window) in windows.iter().enumerate() {
        if window.pool != Some(pool) || !window.constrains() {
            continue;
        }
        let measured = measure_one(window, &slice, now_ms);
        if !measured.spent {
            continue;
        }
        let Some(reset_at_ms) = measured.reset_at_ms else {
            continue;
        };
        worst = match worst {
            Some(current) if current.reset_at_ms >= reset_at_ms => Some(current),
            _ => Some(Exhaustion {
                window_index,
                reset_at_ms,
            }),
        };
    }
    worst
}

/// Whether the pool `model` draws from has a full window, and when it recovers.
///
/// A model with no pool (an unknown or empty id) and windows with no pool both measure nothing
/// here: the generic [`exhaustion`] remains the authority for everything this function declines.
pub fn pool_exhaustion_for_model(
    model: Option<&str>,
    windows: &[QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<Exhaustion> {
    let pool = SpendPool::for_model(model)?;
    pools_exhaustion(pool, windows, events, now_ms)
}

/// What one declared window looks like right now.
///
/// Reported for every window that constrains anything, spent or not, because "3 of 500 used" is the
/// number an operator wants before the account stops working — a counter that only appears once it
/// is too late to act on is a counter nobody can act on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WindowSpend {
    /// The operator's name for the window, or a generated one when they wrote none.
    pub name: String,
    /// The window's length in seconds, as declared.
    pub seconds: i64,
    /// The window's kind, as declared.
    pub kind: WindowKind,
    /// Requests counted in the window.
    pub requests: u64,
    /// The declared request limit. Zero means unlimited.
    pub limit_requests: u64,
    /// Total tokens counted in the window.
    pub tokens: u64,
    /// The declared total-token limit. Zero means unlimited.
    pub limit_tokens: u64,
    /// Input tokens counted in the window.
    pub input_tokens: u64,
    /// The declared input-token limit. Zero means unlimited.
    pub limit_input_tokens: u64,
    /// Output tokens counted in the window.
    pub output_tokens: u64,
    /// The declared output-token limit. Zero means unlimited.
    pub limit_output_tokens: u64,
    /// Spend counted in the window, in US cents.
    pub cost_cents: u64,
    /// The declared spend limit in US cents. Zero means unlimited.
    pub limit_usd_cents: u64,
    /// Whether the window is full, so the account must not be used until it recovers.
    pub spent: bool,
    /// When the window becomes usable again, when that is knowable. `None` means the window is not
    /// currently spent, or that it cannot be measured locally.
    pub reset_at_ms: Option<u64>,
    /// Whether the window was measured at all. A `provider_declared` window, or one with a
    /// non-positive length, is reported with this `false`: absence of measurement is not a verdict
    /// of "plenty left".
    pub measured: bool,
}

impl WindowSpend {
    /// The fraction of the window still available, when a limit is known and quantified.
    ///
    /// `None` when nothing is limited, when nothing has been measured, or when the window is
    /// unmeasured — the panel renders `N/A` for those rather than a bar that implies a reading.
    pub fn remaining_fraction(&self) -> Option<f64> {
        let fractions: Vec<f64> = [
            (self.requests, self.limit_requests),
            (self.tokens, self.limit_tokens),
            (self.input_tokens, self.limit_input_tokens),
            (self.output_tokens, self.limit_output_tokens),
            (self.cost_cents, self.limit_usd_cents),
        ]
        .into_iter()
        .filter(|(_, limit)| *limit > 0)
        .map(|(used, limit)| {
            let remaining = limit.saturating_sub(used) as f64 / limit as f64;
            remaining.clamp(0.0, 1.0)
        })
        .collect();
        if fractions.is_empty() || !self.measured {
            return None;
        }
        // The most constrained dimension decides: a window with 90% of its requests left and 5% of
        // its tokens left is a window that is 5% left.
        fractions.into_iter().fold(1.0, f64::min).into()
    }
}

/// Whether every declared dimension of a window is full.
///
/// A window with more than one limit is spent when **any** of them is reached: they are separate
/// allowances granted together, not alternatives, so the first one to run out is the one that
/// stops work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhaustion {
    /// The declared window that is full.
    pub window_index: usize,
    /// When that window becomes usable again.
    pub reset_at_ms: u64,
}

/// Measure every window that constrains anything, at `now_ms`.
///
/// The returned vector is in declaration order so a reader can line it up with the authored
/// configuration without a second lookup.
pub fn measure(windows: &[QuotaWindow], events: &[SpendEvent], now_ms: u64) -> Vec<WindowSpend> {
    let all: Vec<&SpendEvent> = events.iter().collect();
    windows
        .iter()
        .filter(|window| window.pool.is_none() && window.constrains())
        .map(|window| measure_one(window, &all, now_ms))
        .collect()
}

/// Whether any declared window is full, and when the last one of them recovers.
///
/// The *latest* reset among the full windows is what matters: parking an account until the first
/// window recovers would let the request through while a second window is still full, which is
/// exactly the over-spend the declaration exists to prevent.
pub fn exhaustion(
    windows: &[QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<Exhaustion> {
    let all: Vec<&SpendEvent> = events.iter().collect();
    let mut worst: Option<Exhaustion> = None;
    for (window_index, window) in windows.iter().enumerate() {
        // A pooled window is invisible here: measured over every event it would read the whole
        // account's traffic as one pool's spend, which is the misattribution the pools exist to
        // prevent. The pool functions are its only correct readers.
        if window.pool.is_some() || !window.constrains() {
            continue;
        }
        let measured = measure_one(window, &all, now_ms);
        if !measured.spent {
            continue;
        }
        let Some(reset_at_ms) = measured.reset_at_ms else {
            continue;
        };
        worst = match worst {
            Some(current) if current.reset_at_ms >= reset_at_ms => Some(current),
            _ => Some(Exhaustion {
                window_index,
                reset_at_ms,
            }),
        };
    }
    worst
}

/// Measure one window, whatever it declares.
///
/// The events arrive borrowed so the pooled callers can hand a filtered slice without copying:
/// a generic caller passes every event, a pooled one only its pool's.
fn measure_one(window: &QuotaWindow, events: &[&SpendEvent], now_ms: u64) -> WindowSpend {
    let mut spend = WindowSpend {
        name: window_name(window),
        seconds: window.seconds,
        kind: window.kind,
        requests: 0,
        limit_requests: window.limit_requests,
        tokens: 0,
        limit_tokens: window.limit_tokens,
        input_tokens: 0,
        limit_input_tokens: window.limit_input_tokens,
        output_tokens: 0,
        limit_output_tokens: window.limit_output_tokens,
        cost_cents: 0,
        limit_usd_cents: window.limit_usd_cents,
        spent: false,
        reset_at_ms: None,
        measured: false,
    };

    // A window can only be measured from local events when it has a length and a kind whose
    // boundaries are knowable here. `provider_declared` boundaries are learned from the upstream's
    // own reset headers, which is the cooldown path's business, not this module's.
    let span_ms = match u64::try_from(window.seconds) {
        Ok(seconds) if seconds > 0 => seconds.saturating_mul(1000),
        _ => return spend,
    };
    if window.kind == WindowKind::ProviderDeclared {
        return spend;
    }

    let (start_ms, boundary_end_ms) = match window.kind {
        WindowKind::Rolling => (now_ms.saturating_sub(span_ms), None),
        // Fixed: the interval that contains `now_ms`, aligned to the epoch. Alignment to the epoch
        // is what "hourly" means for every provider this router has met; a plan that resets at a
        // different wall clock is expressed as a rolling window, which does not need one.
        WindowKind::Fixed => {
            let start = (now_ms / span_ms).saturating_mul(span_ms);
            (start, Some(start.saturating_add(span_ms)))
        }
        WindowKind::ProviderDeclared => return spend,
    };

    let in_window: Vec<&SpendEvent> = events
        .iter()
        .copied()
        .filter(|event| event.at_ms >= start_ms && event.at_ms <= now_ms)
        .collect();
    spend.measured = true;
    spend.requests = in_window.len() as u64;
    spend.input_tokens = in_window.iter().filter_map(|e| e.input_tokens).sum();
    spend.output_tokens = in_window.iter().filter_map(|e| e.output_tokens).sum();
    spend.cost_cents = in_window.iter().filter_map(|e| e.cost_cents).sum();
    spend.tokens = in_window.iter().map(|e| e.tokens()).sum();

    // Each limited dimension is checked against the same events; the window is spent on the first
    // one that is reached, and recovery is the latest instant any of them frees up.
    let mut resets: Vec<u64> = Vec::new();
    if window.limit_requests > 0 && spend.requests >= window.limit_requests {
        resets.extend(recovery(
            &in_window,
            window.limit_requests,
            span_ms,
            boundary_end_ms,
            |_| 1,
        ));
    }
    if window.limit_tokens > 0 && spend.tokens >= window.limit_tokens {
        resets.extend(recovery(
            &in_window,
            window.limit_tokens,
            span_ms,
            boundary_end_ms,
            SpendEvent::tokens,
        ));
    }
    if window.limit_input_tokens > 0 && spend.input_tokens >= window.limit_input_tokens {
        resets.extend(recovery(
            &in_window,
            window.limit_input_tokens,
            span_ms,
            boundary_end_ms,
            |event| event.input_tokens.unwrap_or(0),
        ));
    }
    if window.limit_output_tokens > 0 && spend.output_tokens >= window.limit_output_tokens {
        resets.extend(recovery(
            &in_window,
            window.limit_output_tokens,
            span_ms,
            boundary_end_ms,
            |event| event.output_tokens.unwrap_or(0),
        ));
    }
    if window.limit_usd_cents > 0 && spend.cost_cents >= window.limit_usd_cents {
        resets.extend(recovery(
            &in_window,
            window.limit_usd_cents,
            span_ms,
            boundary_end_ms,
            |event| event.cost_cents.unwrap_or(0),
        ));
    }

    if let Some(reset_at_ms) = resets.into_iter().max() {
        spend.spent = true;
        spend.reset_at_ms = Some(reset_at_ms);
    }
    spend
}

/// When a full window frees up, given the events that filled it.
///
/// A fixed window frees at its boundary, always. A rolling window frees when enough of the oldest
/// spend has aged out: for a count, when the oldest `used - limit + 1` requests have expired; for a
/// sum, when the oldest events whose total exceeds the overrun have. The result is the instant the
/// *last of those* expires, which is the earliest moment the window is under its limit again.
fn recovery(
    in_window: &[&SpendEvent],
    limit: u64,
    span_ms: u64,
    boundary_end_ms: Option<u64>,
    value_of: impl Fn(&SpendEvent) -> u64,
) -> Option<u64> {
    if let Some(end) = boundary_end_ms {
        return Some(end);
    }
    let total: u64 = in_window.iter().map(|event| value_of(event)).sum();
    let mut remaining = total;
    let mut dropped = 0usize;
    while remaining >= limit && dropped < in_window.len() {
        remaining -= value_of(in_window[dropped]);
        dropped += 1;
    }
    if remaining >= limit || dropped == 0 {
        return None;
    }
    // The event at `dropped - 1` is the last that had to age out; the window is under its limit the
    // moment it expires.
    in_window
        .get(dropped - 1)
        .map(|event| event.at_ms.saturating_add(span_ms))
}

/// The name to report a window under, generated when the operator wrote none.
///
/// A generated name is a duration, never a plan label: calling an unlabelled 86,400-second window
/// "daily" would be this module asserting something the operator did not.
fn window_name(window: &QuotaWindow) -> String {
    match window.name.as_deref() {
        Some(name) if !name.trim().is_empty() => name.trim().to_owned(),
        _ => format_window_seconds(window.seconds),
    }
}

/// A duration as a short human string: `60` → `1m`, `86400` → `1d`.
fn format_window_seconds(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds == 0 {
        return "window".to_owned();
    }
    if seconds % 86_400 == 0 {
        format!("{}d", seconds / 86_400)
    } else if seconds % 3_600 == 0 {
        format!("{}h", seconds / 3_600)
    } else if seconds % 60 == 0 {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rolling(seconds: i64, limit_requests: u64) -> QuotaWindow {
        QuotaWindow::requests_per(seconds, limit_requests)
    }

    #[test]
    fn a_rolling_request_window_fills_at_its_limit_and_not_before() {
        let window = rolling(60, 3);
        let events: Vec<SpendEvent> = (0..2).map(|i| SpendEvent::request(10_000 + i)).collect();
        let spend = measure(std::slice::from_ref(&window), &events, 10_500);
        assert_eq!(spend.len(), 1);
        assert_eq!(spend[0].requests, 2);
        assert!(
            !spend[0].spent,
            "two of three requests is not a full window"
        );
        assert_eq!(spend[0].remaining_fraction(), Some(1.0 / 3.0));
        assert!(exhaustion(&[window], &events, 10_500).is_none());
    }

    #[test]
    fn a_rolling_window_recovers_when_the_oldest_required_request_ages_out() {
        // Five requests in a 10-second window of limit 3: the window stays full until three of them
        // have expired (five minus a limit of three, plus one), which happens when the third-oldest
        // (t=3000) ages out at t=13000.
        let window = rolling(10, 3);
        let events: Vec<SpendEvent> = [1_000, 2_000, 3_000, 4_000, 5_000]
            .into_iter()
            .map(SpendEvent::request)
            .collect();
        let exhausted = exhaustion(std::slice::from_ref(&window), &events, 5_500).expect("full");
        assert_eq!(exhausted.window_index, 0);
        assert_eq!(
            exhausted.reset_at_ms, 13_000,
            "the window frees when the third-oldest request expires, not the newest"
        );
        // The oldest two have aged out by t=12_500, leaving three in the window: still full, and it
        // frees as soon as the request at t=3000 expires.
        let still = exhaustion(&[window], &events, 12_500).expect("still full");
        assert_eq!(still.reset_at_ms, 13_000);
    }

    #[test]
    fn a_fixed_window_recovers_at_its_boundary() {
        let window = QuotaWindow {
            kind: WindowKind::Fixed,
            ..rolling(60, 2)
        };
        let events = vec![SpendEvent::request(10_000), SpendEvent::request(20_000)];
        let exhausted = exhaustion(&[window], &events, 30_000).expect("full");
        assert_eq!(
            exhausted.reset_at_ms, 60_000,
            "a fixed window is a bucket: it empties at the boundary, not gradually"
        );
    }

    #[test]
    fn token_limits_are_counted_from_what_the_upstream_reported() {
        let window = QuotaWindow {
            limit_tokens: 100,
            ..rolling(3_600, 0)
        };
        let events = vec![
            SpendEvent::request(1_000).with_tokens(Some(60), Some(20)),
            // A response that reported nothing costs nothing against the budget: unknown is not
            // zero, and it is certainly not a guess.
            SpendEvent::request(2_000),
        ];
        let spend = measure(std::slice::from_ref(&window), &events, 3_000);
        assert_eq!(spend[0].tokens, 80);
        assert!(!spend[0].spent);
        let exhausted = exhaustion(
            &[window],
            &[
                SpendEvent::request(1_000).with_tokens(Some(60), Some(20)),
                SpendEvent::request(2_000).with_tokens(Some(30), None),
            ],
            3_000,
        )
        .expect("full at 110 of 100");
        assert_eq!(
            exhausted.reset_at_ms, 3_601_000,
            "the 60-token event is the last that has to age out"
        );
    }

    #[test]
    fn input_and_output_limits_are_separate_allowances() {
        let window = QuotaWindow {
            limit_input_tokens: 100,
            limit_output_tokens: 10,
            ..rolling(3_600, 0)
        };
        // Input is well under, output is over: the window is full on the dimension that ran out.
        let events = vec![SpendEvent::request(1_000).with_tokens(Some(50), Some(12))];
        assert!(measure(std::slice::from_ref(&window), &events, 2_000)[0].spent);
        // The reverse: output under, input over.
        let events = vec![SpendEvent::request(1_000).with_tokens(Some(250), Some(2))];
        assert!(measure(&[window], &events, 2_000)[0].spent);
    }

    #[test]
    fn a_reset_only_window_never_stops_an_account() {
        let window = QuotaWindow {
            reset_only: true,
            ..rolling(3_600, 0)
        };
        let events: Vec<SpendEvent> = (0..1_000).map(SpendEvent::request).collect();
        assert!(
            measure(std::slice::from_ref(&window), &events, 10_000).is_empty(),
            "a window that constrains nothing is not measured at all"
        );
        assert!(exhaustion(&[window], &events, 10_000).is_none());
    }

    #[test]
    fn a_provider_declared_window_is_unmeasured_rather_than_assumed_available() {
        let window = QuotaWindow {
            kind: WindowKind::ProviderDeclared,
            ..rolling(3_600, 5)
        };
        let events: Vec<SpendEvent> = (0..50).map(SpendEvent::request).collect();
        let spend = measure(std::slice::from_ref(&window), &events, 10_000);
        assert!(!spend[0].measured);
        assert_eq!(spend[0].remaining_fraction(), None);
        assert!(
            exhaustion(&[window], &events, 10_000).is_none(),
            "the upstream's own retry-after decides this window, not a local guess"
        );
    }

    #[test]
    fn the_latest_reset_among_full_windows_is_the_one_that_holds_the_account() {
        let minute = rolling(60, 1);
        let hour = rolling(3_600, 1);
        let events = vec![SpendEvent::request(1_000)];
        let exhausted = exhaustion(&[minute, hour], &events, 2_000).expect("both full");
        assert_eq!(
            exhausted.window_index, 1,
            "the hourly window is the later one"
        );
        assert_eq!(exhausted.reset_at_ms, 3_601_000);
    }

    #[test]
    fn a_window_with_no_declared_name_is_reported_as_its_length() {
        assert_eq!(window_name(&rolling(60, 1)), "1m");
        assert_eq!(window_name(&rolling(3_600, 1)), "1h");
        assert_eq!(window_name(&rolling(86_400, 1)), "1d");
        assert_eq!(window_name(&rolling(90, 1)), "90s");
        assert_eq!(
            window_name(&QuotaWindow {
                name: Some("weekly".into()),
                ..rolling(604_800, 1)
            }),
            "weekly"
        );
    }

    #[test]
    fn dollar_spend_is_counted_and_limits_the_window() {
        let window = QuotaWindow::usd_cents_per(3_600, 500);
        let events = vec![
            SpendEvent::request(1_000).with_cost_cents(Some(250)),
            SpendEvent::request(2_000).with_cost_cents(Some(250)),
        ];
        let exhausted = exhaustion(&[window], &events, 3_000).expect("full");
        assert_eq!(exhausted.reset_at_ms, 3_601_000);
        let spend = measure(&[QuotaWindow::usd_cents_per(3_600, 500)], &events, 3_000);
        assert_eq!(spend[0].cost_cents, 500);
        assert_eq!(spend[0].limit_usd_cents, 500);
    }

    #[test]
    fn events_outside_the_window_do_not_count() {
        let window = rolling(60, 2);
        let events = vec![
            SpendEvent::request(1_000),
            SpendEvent::request(100_000),
            SpendEvent::request(100_500),
        ];
        let spend = measure(&[window], &events, 101_000);
        assert_eq!(
            spend[0].requests, 2,
            "the request from long before the window is not part of it"
        );
    }

    // -- spend pools -------------------------------------------------------------------------

    /// A pooled window, the shape the Antigravity directive asks for.
    fn pooled(seconds: i64, limit_requests: u64, pool: SpendPool) -> QuotaWindow {
        QuotaWindow {
            pool: Some(pool),
            ..QuotaWindow::requests_per(seconds, limit_requests)
        }
    }

    fn dial(model: &str, at_ms: u64) -> SpendEvent {
        SpendEvent::request(at_ms).with_model(Some(model.to_owned()))
    }

    #[test]
    fn the_pool_follows_the_upstream_allowance_families() {
        assert_eq!(
            SpendPool::for_model(Some("claude-opus-5-5")),
            Some(SpendPool::Claude),
            "opus 5.5 shares the first pool"
        );
        assert_eq!(
            SpendPool::for_model(Some("claude-sonnet-5-5")),
            Some(SpendPool::Claude),
            "sonnet 5.5 shares the same pool as opus 5.5"
        );
        assert_eq!(
            SpendPool::for_model(Some("claude-sonnet-5.5-low")),
            Some(SpendPool::Claude),
            "the reasoning-suffix spelling the user reports is the same tier"
        );
        assert_eq!(
            SpendPool::for_model(Some("antigravity/claude-sonnet-5-5-high")),
            Some(SpendPool::Claude),
            "the provider slug does not change the pool"
        );
        // Any Claude tier (5.5 or not) shares upstream's claude allowance family.
        assert_eq!(
            SpendPool::for_model(Some("claude-sonnet-4-5")),
            Some(SpendPool::Claude),
            "every claude-* tier draws on the claude pool"
        );
        assert_eq!(
            SpendPool::for_model(Some("gemini-3-pro")),
            Some(SpendPool::Gemini),
            "gemini has its own allowance"
        );
        assert_eq!(
            SpendPool::for_model(Some("gpt-oss-120b")),
            Some(SpendPool::Other),
            "neither family, neither pool"
        );
        assert_eq!(SpendPool::for_model(None), None, "no model, no pool");
    }

    #[test]
    fn pools_split_the_ledger_so_one_spent_pool_leaves_the_other_usable() {
        // Pool A (claude) is spent to its limit of 2; the other pools have seen nothing.
        let windows = [
            pooled(18, 2, SpendPool::Claude),
            pooled(18, 50, SpendPool::Other),
        ];
        let events = vec![
            dial("claude-opus-5-5", 1_000),
            dial("claude-sonnet-5-5-low", 2_000),
            dial("gemini-3-pro", 3_000),
        ];
        let opus = pool_exhaustion_for_model(Some("claude-sonnet-5-5"), &windows, &events, 3_000);
        assert!(opus.is_some(), "the claude-5-5 pool is full at two dials");
        assert_eq!(
            opus.expect("full").reset_at_ms,
            19_000,
            "it frees when the oldest 5.5 dial ages out of the 5h window"
        );
        let gemini = pool_exhaustion_for_model(Some("gemini-3-pro"), &windows, &events, 3_000);
        assert!(
            gemini.is_none(),
            "the other pool has its own allowance and is nearly untouched"
        );
    }

    #[test]
    fn an_unknown_model_event_counts_against_every_pool() {
        // A row written before the model column existed carries no model. The pool it belongs to
        // cannot be known, so every pool is charged: parking early is the recoverable direction.
        let windows = [
            pooled(60, 1, SpendPool::Claude),
            pooled(60, 1, SpendPool::Gemini),
            pooled(60, 1, SpendPool::Other),
        ];
        let events = vec![SpendEvent::request(1_000)];
        assert!(pools_exhaustion(SpendPool::Claude, &windows, &events, 2_000).is_some());
        assert!(pools_exhaustion(SpendPool::Gemini, &windows, &events, 2_000).is_some());
        assert!(pools_exhaustion(SpendPool::Other, &windows, &events, 2_000).is_some());
        // A *named* model spends exactly one pool, never both.
        let events = vec![dial("gemini-3-pro", 1_000)];
        assert!(pools_exhaustion(SpendPool::Gemini, &windows, &events, 2_000).is_some());
        assert!(pools_exhaustion(SpendPool::Claude, &windows, &events, 2_000).is_none());
        assert!(pools_exhaustion(SpendPool::Other, &windows, &events, 2_000).is_none());
    }

    #[test]
    fn a_generic_window_still_measures_every_event_and_ignores_pools() {
        // The provider-agnostic path must not change: measure()/exhaustion() read the whole
        // ledger regardless of pool, and a pooled window never appears in their output.
        let generic = QuotaWindow::requests_per(60, 3);
        let windows = [generic, pooled(60, 1, SpendPool::Claude)];
        let events = vec![dial("claude-opus-5-5", 1_000), dial("gemini-3-pro", 2_000)];
        let spend = measure(&windows, &events, 3_000);
        assert_eq!(spend.len(), 1, "only the generic window is measured");
        assert_eq!(
            spend[0].requests, 2,
            "both dials count against the account window"
        );
        assert!(exhaustion(&windows, &events, 3_000).is_none());
        // ... and the pool verdict is the narrow one the model asked about.
        assert!(
            pool_exhaustion_for_model(Some("claude-opus-5-5"), &windows, &events, 3_000).is_some(),
            "the claude-5-5 pool of one is full"
        );
    }

    #[test]
    fn the_latest_full_pool_window_decides_the_reset() {
        // Two full windows on the same pool recover at different instants; the route comes back
        // when the *later* one frees, or a second window would admit a request while full.
        let windows = [
            pooled(60, 1, SpendPool::Claude),
            pooled(600, 1, SpendPool::Claude),
        ];
        let events = vec![dial("claude-opus-5-5", 1_000)];
        let hit = pools_exhaustion(SpendPool::Claude, &windows, &events, 2_000).expect("full");
        assert_eq!(hit.reset_at_ms, 601_000, "the later reset wins");
        assert_eq!(
            hit.window_index, 1,
            "it is the 600-second window that decides"
        );
    }

    #[test]
    fn measure_pools_reports_only_that_pool_and_keeps_the_window_arithmetic() {
        // A cost window: the pool slice is measured with the same rolling-boundary and
        // recovery arithmetic as the generic path, only over fewer events.
        let window = QuotaWindow {
            limit_usd_cents: 500,
            pool: Some(SpendPool::Other),
            ..QuotaWindow::default()
        };
        let events = vec![
            SpendEvent {
                cost_cents: Some(400),
                model: Some("gpt-oss-120b".to_owned()),
                ..SpendEvent::request(1_000)
            },
            SpendEvent {
                cost_cents: Some(400),
                model: Some("claude-opus-5-5".to_owned()),
                ..SpendEvent::request(2_000)
            },
        ];
        let spend = measure_pools(SpendPool::Other, &[window], &events, 3_000);
        assert_eq!(spend.len(), 1);
        assert_eq!(spend[0].cost_cents, 400, "only the claude dial counts here");
        assert!(!spend[0].spent, "400 of 500 is under the limit");
    }
}

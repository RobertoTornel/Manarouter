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
        self.input_tokens
            .unwrap_or(0)
            .saturating_add(self.output_tokens.unwrap_or(0))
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
    measure_matching(windows, Some(pool), slice.iter().copied(), now_ms)
        .map(|(_, spend)| spend)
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
    latest_reset(measure_matching(
        windows,
        Some(pool),
        slice.iter().copied(),
        now_ms,
    ))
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
    measure_matching(windows, None, events.iter(), now_ms)
        .map(|(_, spend)| spend)
        .collect()
}

/// Whether any declared window is full, and when the last one recovers.
pub fn exhaustion(
    windows: &[QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<Exhaustion> {
    latest_reset(measure_matching(windows, None, events.iter(), now_ms))
}

fn measure_matching<'a>(
    windows: &'a [QuotaWindow],
    pool: Option<SpendPool>,
    events: impl Iterator<Item = &'a SpendEvent> + Clone + 'a,
    now_ms: u64,
) -> impl Iterator<Item = (usize, WindowSpend)> + 'a {
    windows
        .iter()
        .enumerate()
        .filter(move |(_, window)| window.pool == pool && window.constrains())
        .map(move |(index, window)| (index, measure_one(window, events.clone(), now_ms)))
}

fn latest_reset(measured: impl Iterator<Item = (usize, WindowSpend)>) -> Option<Exhaustion> {
    measured
        .filter_map(|(window_index, spend)| {
            spend.reset_at_ms.map(|reset_at_ms| Exhaustion {
                window_index,
                reset_at_ms,
            })
        })
        .max_by_key(|hit| (hit.reset_at_ms, std::cmp::Reverse(hit.window_index)))
}

fn measure_one<'a>(
    window: &QuotaWindow,
    events: impl Iterator<Item = &'a SpendEvent> + Clone,
    now_ms: u64,
) -> WindowSpend {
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

    let in_window = events.filter(|event| event.at_ms >= start_ms && event.at_ms <= now_ms);
    spend.measured = true;
    for event in in_window.clone() {
        spend.requests = spend.requests.saturating_add(1);
        spend.input_tokens = spend
            .input_tokens
            .saturating_add(event.input_tokens.unwrap_or(0));
        spend.output_tokens = spend
            .output_tokens
            .saturating_add(event.output_tokens.unwrap_or(0));
        spend.cost_cents = spend
            .cost_cents
            .saturating_add(event.cost_cents.unwrap_or(0));
        spend.tokens = spend.tokens.saturating_add(event.tokens());
    }

    // Every dimension is a separate allowance. The window opens at the latest recovery instant.
    type EventValue = fn(&SpendEvent) -> u64;
    let dimensions: [(u64, u64, EventValue); 5] = [
        (window.limit_requests, spend.requests, |_| 1),
        (window.limit_tokens, spend.tokens, SpendEvent::tokens),
        (window.limit_input_tokens, spend.input_tokens, |event| {
            event.input_tokens.unwrap_or(0)
        }),
        (window.limit_output_tokens, spend.output_tokens, |event| {
            event.output_tokens.unwrap_or(0)
        }),
        (window.limit_usd_cents, spend.cost_cents, |event| {
            event.cost_cents.unwrap_or(0)
        }),
    ];
    spend.reset_at_ms = dimensions
        .into_iter()
        .filter(|&(limit, used, _)| limit > 0 && used >= limit)
        .filter_map(|(limit, used, value)| {
            boundary_end_ms.or_else(|| recovery(in_window.clone(), used, limit, span_ms, value))
        })
        .max();
    spend.spent = spend.reset_at_ms.is_some();
    spend
}

/// When a full window frees up, given the events that filled it.
///
/// A fixed window frees at its boundary, always. A rolling window frees when enough of the oldest
/// spend has aged out: for a count, when the oldest `used - limit + 1` requests have expired; for a
/// sum, when the oldest events whose total exceeds the overrun have. The result is the instant the
/// *last of those* expires, which is the earliest moment the window is under its limit again.
fn recovery<'a>(
    in_window: impl Iterator<Item = &'a SpendEvent>,
    mut remaining: u64,
    limit: u64,
    span_ms: u64,
    value_of: fn(&SpendEvent) -> u64,
) -> Option<u64> {
    for event in in_window {
        remaining = remaining.saturating_sub(value_of(event));
        if remaining < limit {
            return Some(event.at_ms.saturating_add(span_ms));
        }
    }
    None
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

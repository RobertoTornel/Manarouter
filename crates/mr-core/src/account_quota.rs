use crate::dialect::WindowKind;
use crate::model::QuotaWindow;

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct SpendEvent {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_cents: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl SpendEvent {
    pub const fn request(at_ms: u64) -> Self {
        Self {
            at_ms,
            input_tokens: None,
            output_tokens: None,
            cost_cents: None,
            model: None,
        }
    }

    pub const fn with_tokens(mut self, input: Option<u64>, output: Option<u64>) -> Self {
        self.input_tokens = input;
        self.output_tokens = output;
        self
    }

    pub const fn with_cost_cents(mut self, cost_cents: Option<u64>) -> Self {
        self.cost_cents = cost_cents;
        self
    }

    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    pub fn tokens(&self) -> u64 {
        self.input_tokens
            .unwrap_or(0)
            .saturating_add(self.output_tokens.unwrap_or(0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpendPool {
    #[serde(alias = "claude-5-5", alias = "claude55")]
    Claude,
    Gemini,
    Other,
}

impl SpendPool {
    pub const ALL: [SpendPool; 3] = [SpendPool::Claude, SpendPool::Gemini, SpendPool::Other];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "claude" | "claude-5-5" | "claude55" => Some(Self::Claude),
            "gemini" => Some(Self::Gemini),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    fn is_claude(bare: &str) -> bool {
        bare.starts_with("claude-") || bare.starts_with("cloud-") || bare.contains("anthropic")
    }

    fn is_gemini(bare: &str) -> bool {
        bare.contains("gemini")
    }

    pub fn for_model(model: Option<&str>) -> Option<Self> {
        let model = model?.trim();
        let bare = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
        if Self::is_gemini(&bare) {
            Some(Self::Gemini)
        } else if Self::is_claude(&bare) {
            Some(Self::Claude)
        } else {
            Some(Self::Other)
        }
    }

    pub fn counts(self, event: &SpendEvent) -> bool {
        match &event.model {
            None => true,
            Some(model) => Self::for_model(Some(model.as_str())) == Some(self),
        }
    }
}

fn events_for_pool(pool: SpendPool, events: &[SpendEvent]) -> Vec<&SpendEvent> {
    events.iter().filter(|event| pool.counts(event)).collect()
}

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

pub fn pool_exhaustion_for_model(
    model: Option<&str>,
    windows: &[QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<Exhaustion> {
    let pool = SpendPool::for_model(model)?;
    pools_exhaustion(pool, windows, events, now_ms)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WindowSpend {
    pub name: String,
    pub seconds: i64,
    pub kind: WindowKind,
    pub requests: u64,
    pub limit_requests: u64,
    pub tokens: u64,
    pub limit_tokens: u64,
    pub input_tokens: u64,
    pub limit_input_tokens: u64,
    pub output_tokens: u64,
    pub limit_output_tokens: u64,
    pub cost_cents: u64,
    pub limit_usd_cents: u64,
    pub spent: bool,
    pub reset_at_ms: Option<u64>,
    pub measured: bool,
}

impl WindowSpend {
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
        fractions.into_iter().fold(1.0, f64::min).into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhaustion {
    pub window_index: usize,
    pub reset_at_ms: u64,
}

pub fn measure(windows: &[QuotaWindow], events: &[SpendEvent], now_ms: u64) -> Vec<WindowSpend> {
    measure_matching(windows, None, events.iter(), now_ms)
        .map(|(_, spend)| spend)
        .collect()
}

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

    let span_ms = match u64::try_from(window.seconds) {
        Ok(seconds) if seconds > 0 => seconds.saturating_mul(1000),
        _ => return spend,
    };
    let (start_ms, boundary_end_ms) = match window.kind {
        WindowKind::Rolling => (now_ms.saturating_sub(span_ms), None),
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

fn window_name(window: &QuotaWindow) -> String {
    match window.name.as_deref() {
        Some(name) if !name.trim().is_empty() => name.trim().to_owned(),
        _ => format_window_seconds(window.seconds),
    }
}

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

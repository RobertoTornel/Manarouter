use serde::{Deserialize, Serialize};

pub use crate::quota::window::WindowFamily;

pub const MAX_AVAILABLE_MODELS: usize = 512;

pub const MAX_AVAILABLE_MODEL_ID: usize = 200;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaDetail {
    pub name: String,
    #[serde(default)]
    pub used: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageQuota {
    #[serde(default)]
    pub used: f64,
    #[serde(default)]
    pub total: f64,
    #[serde(default)]
    pub remaining: f64,
    #[serde(default)]
    pub remaining_percentage: f64,
    #[serde(default)]
    pub reset_at: Option<i64>,
    #[serde(default)]
    pub unlimited: bool,
    #[serde(default)]
    pub fraction_reported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<QuotaDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<QuotaWindow>,
}

impl UsageQuota {
    fn normalized(used: f64, total: f64) -> (f64, f64, f64, f64) {
        let total = if total.is_finite() && total > 0.0 {
            total
        } else {
            0.0
        };
        if total == 0.0 {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let used = if used.is_finite() {
            used.clamp(0.0, total)
        } else {
            0.0
        };
        let remaining = (total - used).max(0.0);
        let percentage = (remaining * 100.0 / total).clamp(0.0, 100.0);
        (used, total, remaining, percentage)
    }

    pub fn from_counts(used: f64, total: f64, reset_at: Option<i64>) -> Self {
        let (used, total, remaining, remaining_percentage) = Self::normalized(used, total);
        Self {
            used,
            total,
            remaining,
            remaining_percentage,
            reset_at,
            unlimited: false,
            fraction_reported: true,
            source: None,
            display_name: None,
            details: Vec::new(),
            unit: None,
            available_models: Vec::new(),
            windows: Vec::new(),
        }
    }

    pub fn from_counts_unreported(used: f64, total: f64, reset_at: Option<i64>) -> Self {
        let mut quota = Self::from_counts(used, total, reset_at);
        quota.fraction_reported = false;
        quota.remaining = 0.0;
        quota.remaining_percentage = 0.0;
        quota
    }

    pub fn from_usage(used: f64, total: f64, reset: &serde_json::Value) -> Self {
        Self::from_counts(used, total, parse_reset_time(reset))
    }

    pub fn from_usage_unreported(used: f64, total: f64, reset: &serde_json::Value) -> Self {
        Self::from_counts_unreported(used, total, parse_reset_time(reset))
    }

    pub fn unlimited() -> Self {
        Self {
            used: 0.0,
            total: 0.0,
            remaining: 0.0,
            remaining_percentage: 0.0,
            reset_at: None,
            unlimited: true,
            fraction_reported: false,
            source: None,
            display_name: None,
            details: Vec::new(),
            unit: None,
            available_models: Vec::new(),
            windows: Vec::new(),
        }
    }

    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    pub fn with_windows(mut self, windows: Vec<QuotaWindow>) -> Self {
        self.windows = windows;
        self
    }

    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    pub fn with_available_models<I, S>(mut self, models: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut ids: Vec<String> = models
            .into_iter()
            .map(|model| model.as_ref().trim().to_owned())
            .filter(|model| !model.is_empty() && model.len() <= MAX_AVAILABLE_MODEL_ID)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids.truncate(MAX_AVAILABLE_MODELS);
        self.available_models = ids;
        self
    }

    pub fn proves_model_unavailable(&self, model: &str) -> bool {
        if self.available_models.is_empty() {
            return false;
        }
        let bare = model.rsplit('/').next().unwrap_or(model);
        !self
            .available_models
            .iter()
            .any(|known| known.eq_ignore_ascii_case(bare))
    }

    pub fn with_detail(mut self, detail: QuotaDetail) -> Self {
        self.details.push(detail);
        self
    }

    pub fn fraction_reported(&self) -> bool {
        self.fraction_reported
    }

    pub fn remaining_fraction(&self) -> Option<f64> {
        if self.unlimited || !self.fraction_reported || self.total <= 0.0 {
            return None;
        }
        Some((self.remaining / self.total).clamp(0.0, 1.0))
    }

    pub fn reported_percentage(&self) -> Option<f64> {
        if self.fraction_reported && !self.unlimited && self.total > 0.0 {
            Some(self.remaining_percentage)
        } else {
            None
        }
    }

    pub fn is_exhausted(&self) -> bool {
        !self.unlimited && self.fraction_reported && self.total > 0.0 && self.remaining <= 0.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub family: WindowFamily,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub used: f64,
    #[serde(default)]
    pub total: f64,
    #[serde(default)]
    pub remaining: f64,
    #[serde(default)]
    pub remaining_percentage: f64,
    #[serde(default)]
    pub reset_at: Option<i64>,
    #[serde(default)]
    pub unlimited: bool,
    #[serde(default)]
    pub fraction_reported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl QuotaWindow {
    pub fn new(family: WindowFamily, used: f64, total: f64, reset_at: Option<i64>) -> Self {
        let quota = UsageQuota::from_counts(used, total, reset_at);
        Self::from_quota(family, &quota)
    }

    pub fn from_quota(family: WindowFamily, quota: &UsageQuota) -> Self {
        Self {
            family,
            key: None,
            display_name: quota.display_name.clone(),
            used: quota.used,
            total: quota.total,
            remaining: quota.remaining,
            remaining_percentage: quota.remaining_percentage,
            reset_at: quota.reset_at,
            unlimited: quota.unlimited,
            fraction_reported: quota.fraction_reported,
            unit: quota.unit.clone(),
        }
    }

    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    pub fn label(&self) -> String {
        self.family.label()
    }

    pub fn remaining_fraction(&self) -> Option<f64> {
        if self.unlimited || !self.fraction_reported || self.total <= 0.0 {
            return None;
        }
        Some((self.remaining / self.total).clamp(0.0, 1.0))
    }

    pub fn is_exhausted(&self) -> bool {
        !self.unlimited && self.fraction_reported && self.total > 0.0 && self.remaining <= 0.0
    }
}

pub fn parse_reset_time(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(number) => number.as_f64().and_then(epoch_number_millis),
        serde_json::Value::String(text) => parse_reset_time_str(text),
        _ => None,
    }
}

pub fn parse_reset_time_str(raw: &str) -> Option<i64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(millis) = numeric_millis(text) {
        return Some(millis);
    }
    if let Some(millis) = rfc3339_millis(text) {
        return Some(millis);
    }
    httpdate::parse_http_date(text)
        .ok()
        .and_then(system_time_millis)
}

fn epoch_number_millis(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let millis = if value.abs() < 1e12 {
        value * 1000.0
    } else {
        value
    };
    let millis = millis as i64;
    if millis <= 0 {
        None
    } else {
        Some(millis)
    }
}

fn numeric_millis(text: &str) -> Option<i64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || digits.matches('.').count() > 1 {
        return None;
    }
    if !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    epoch_number_millis(value)
}

fn system_time_millis(time: std::time::SystemTime) -> Option<i64> {
    let since_epoch = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    let millis = i64::try_from(since_epoch.as_millis()).ok()?;
    if millis <= 0 {
        None
    } else {
        Some(millis)
    }
}

fn rfc3339_millis(text: &str) -> Option<i64> {
    let mut normalized = text.trim().to_owned();
    if normalized.len() > 10 && normalized.as_bytes()[10] == b' ' {
        normalized.replace_range(10..11, "T");
    }
    if normalized.len() >= 5 {
        let tail = &normalized[normalized.len() - 5..];
        let b = tail.as_bytes();
        if matches!(b[0], b'+' | b'-') && b[1..].iter().all(u8::is_ascii_digit) {
            let split = normalized.len() - 2;
            normalized.insert(split, ':');
        }
    }
    let dt = time::OffsetDateTime::parse(
        &normalized,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()?;
    let millis = i64::try_from(dt.unix_timestamp_nanos() / 1_000_000).ok()?;
    (millis > 0).then_some(millis)
}

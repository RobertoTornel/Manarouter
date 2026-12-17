//! The pure parts of the tool: percentile arithmetic and the budget verdict.
//!
//! Nothing in this module touches the network, the clock or the filesystem, so the numbers the
//! tool reports can be checked by reading the code, and the verdict can be tested without a
//! relay, an upstream or a machine that is quiet.

use std::cmp::Ordering;

/// The percentile convention this tool uses.
///
/// **Nearest rank**: the `p`-th percentile of `n` sorted samples is the sample at 1-based rank
/// `ceil(p/100 * n)`. No interpolation, so every reported percentile is a value that was actually
/// observed, which is the only property worth having in a latency report: an interpolated
/// percentile is a number that never happened.
pub const PERCENTILE_METHOD: &str = "nearest-rank";

/// The `p`-th percentile of `values`, by [`PERCENTILE_METHOD`].
///
/// `values` need not be sorted. Returns `None` for an empty series, because a percentile of
/// nothing is not a number.
pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let p = p.clamp(0.0, 100.0);
    // `ceil` of a non-negative quantity, floored at 1 so that p = 0 still names a real sample.
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    let index = rank.min(sorted.len()) - 1;
    Some(sorted[index])
}

/// The shape of a latency series as reported by this tool.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    /// How many samples the series holds. Warmups are excluded before it gets here.
    pub count: usize,
    /// The fastest sample.
    pub min: f64,
    /// The median.
    pub p50: f64,
    /// The 90th percentile.
    pub p90: f64,
    /// The 99th percentile.
    pub p99: f64,
    /// The slowest sample.
    pub max: f64,
    /// The arithmetic mean.
    pub mean: f64,
}

/// Summarise a series of microsecond measurements.
pub fn summarize(values: &[f64]) -> Option<Summary> {
    if values.is_empty() {
        return None;
    }
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    Some(Summary {
        count: values.len(),
        min,
        p50: percentile(values, 50.0).unwrap_or_default(),
        p90: percentile(values, 90.0).unwrap_or_default(),
        p99: percentile(values, 99.0).unwrap_or_default(),
        max,
        mean,
    })
}

/// What the measurement says about the budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Both budgets are met.
    Pass,
    /// At least one budget is breached; the strings say which.
    Fail(Vec<String>),
}

impl Verdict {
    /// Whether the measurement met the budget.
    pub fn is_pass(&self) -> bool {
        matches!(self, Verdict::Pass)
    }
}

/// Judge a measurement against the budget.
///
/// A budget is breached when the measured value is **at or above** it: the budget is stated as
/// "under 150 µs", so a measurement of exactly 150 µs is not under it.
pub fn judge(p50_us: f64, p99_us: f64, budget_p50_us: f64, budget_p99_us: f64) -> Verdict {
    let mut reasons = Vec::new();
    if p50_us >= budget_p50_us {
        reasons.push(format!(
            "added-overhead p50 {p50_us:.1} µs is at or above the {budget_p50_us:.1} µs budget"
        ));
    }
    if p99_us >= budget_p99_us {
        reasons.push(format!(
            "added-overhead p99 {p99_us:.1} µs is at or above the {budget_p99_us:.1} µs budget"
        ));
    }
    if reasons.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail(reasons)
    }
}

#[cfg(test)]
mod contract {
    use super::{judge, summarize};

    #[test]
    fn reports_observed_percentiles_and_enforces_strict_budgets() {
        assert!(summarize(&[]).is_none());
        let report = summarize(&[80.0, 10.0, 30.0, 20.0]).unwrap();
        assert_eq!((report.p50, report.p99, report.count), (20.0, 80.0, 4));
        for (median, tail, pass) in [(19.0, 79.0, true), (20.0, 79.0, false), (19.0, 80.0, false)] {
            assert_eq!(judge(median, tail, 20.0, 80.0).is_pass(), pass);
        }
    }
}

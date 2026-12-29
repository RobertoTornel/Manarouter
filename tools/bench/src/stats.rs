use std::cmp::Ordering;

pub const PERCENTILE_METHOD: &str = "nearest-rank";

pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let p = p.clamp(0.0, 100.0);
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    let index = rank.min(sorted.len()) - 1;
    Some(sorted[index])
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p99: f64,
    pub max: f64,
    pub mean: f64,
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail(Vec<String>),
}

impl Verdict {
    pub fn is_pass(&self) -> bool {
        matches!(self, Verdict::Pass)
    }
}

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

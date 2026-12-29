use serde_json::Value;

pub const MONTHLY_CAP_KEY: &str = "monthly_cap_usd";

pub fn monthly_cap_usd_from_extra(
    extra: &std::collections::BTreeMap<String, Value>,
) -> Option<f64> {
    extra
        .get(crate::rental::RENTAL_EXTRA_KEY)?
        .get(MONTHLY_CAP_KEY)?
        .as_f64()
        .filter(|cap| *cap >= 0.0)
}

fn utc_datetime(now_ms: u64) -> time::OffsetDateTime {
    let secs = i64::try_from(now_ms / 1000).unwrap_or(i64::MAX);
    time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
}

pub fn month_start_ms(now_ms: u64) -> u64 {
    let dt = utc_datetime(now_ms);
    let first = dt
        .replace_day(1)
        .map(|d| d.replace_time(time::Time::MIDNIGHT))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    u64::try_from(first.unix_timestamp()).unwrap_or(0).saturating_mul(1000)
}

pub fn month_window_label(now_ms: u64) -> String {
    let dt = utc_datetime(now_ms);
    format!("{:04}-{:02}", dt.year(), dt.month() as u8)
}

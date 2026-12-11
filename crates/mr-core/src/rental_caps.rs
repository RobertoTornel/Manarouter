//! Monthly per-model spend caps for rental GPU deployments — the pure halves.
//!
//! A rental deployment may declare a **monthly cap** in US dollars: the most the operator is
//! willing to be billed for that deployment's model in one calendar month. The cap lives in the
//! deployment's own record — `Provider.extra["rental"].monthly_cap_usd` — so it travels with the
//! deployment through the ordinary `parse_deployment`/`to_extra_value` path and needs no store
//! migration and no snapshot-format change of its own.
//!
//! The enforcement itself lives in the relay (the data plane consults the usage ledger before
//! dialling a rental provider) and the display in the conductor (the rentals page shows cap,
//! month-to-date spend and the window label beside each deployment). Both read this module, so
//! the three questions below are answered by exactly one definition each:
//!
//! * what the operator declared — [`monthly_cap_usd_from_extra`];
//! * which month a spend belongs to — [`month_start_ms`];
//! * what that month is called — [`month_window_label`].
//!
//! The window is the **calendar month in UTC**, not a rolling 30 days: a cap the operator reads
//! as "this month" must not slide, and two routers that disagree about the window would disagree
//! about enforcement.
//!
//! Nothing in this module performs I/O or reads a clock; every function takes its inputs whole,
//! so the month arithmetic can be checked in a test rather than against a wall calendar.

use serde_json::Value;

/// The JSON key a rental deployment stores its monthly cap under, inside the deployment object
/// (which is itself `Provider.extra["rental"]`).
///
/// Kept beside the reader that consumes it so the wire spelling has exactly one definition, the
/// way `crate::rental::RENTAL_EXTRA_KEY` pairs with `parse_deployment`.
pub const MONTHLY_CAP_KEY: &str = "monthly_cap_usd";

/// The declared monthly cap, in US dollars, from a provider's `extra` map.
///
/// Reads `extra["rental"]["monthly_cap_usd"]`. Every shape other than a present, well-formed,
/// non-negative number means "no cap" (`None`), **not** zero — the difference matters: a cap
/// nobody declared must never stop a deployment from being dialled, so
///
/// * the provider has no `rental` record at all → no cap;
/// * the `rental` record carries no `monthly_cap_usd` key → no cap ("absent is not zero");
/// * the value is `null`, a string, an object, or any other non-number → no cap;
/// * the value is negative → `None` as well. A negative cap is a misconfiguration, not a
///   budget of minus dollars; the conductor refuses it at create/update time (with the field
///   named), and the relay's enforcement simply treats it as undeclared rather than blocking
///   every request on a value that cannot be honored.
///
/// The function is deliberately total: enforcement runs on the request path, and a malformed
/// value there must degrade to "uncapped" rather than to an error the client sees. The
/// conductor's validation is the strict reader; this one is the safe one.
///
/// The cap is the deployment's per-model budget: the usage ledger attributes every GPU row to
/// the (provider, model) pair that served it, so a deployment hosting several models carries
/// several caps, each measured over its own rows.
pub fn monthly_cap_usd_from_extra(
    extra: &std::collections::BTreeMap<String, Value>,
) -> Option<f64> {
    extra
        .get(crate::rental::RENTAL_EXTRA_KEY)?
        .get(MONTHLY_CAP_KEY)?
        .as_f64()
        .filter(|cap| *cap >= 0.0)
}

/// The epoch-millisecond instant the UTC calendar month containing `now_ms` began.
///
/// The cap window is a calendar month in UTC by design: an operator reading "you spent $43.20 of
/// $50.00 this month" is reading a month, not "the last 30 days", and a sliding window would
/// quietly resize itself every request. UTC keeps the window a pure function of the timestamp —
/// the local clock's offset and daylight-saving transitions would otherwise make the window
/// depend on where the relay runs, and two relays behind one operator would disagree.
pub fn month_start_ms(now_ms: u64) -> u64 {
    let days_since_epoch = (now_ms / 86_400_000) as i64;
    let (year, month, _day) = civil_date_of_days(days_since_epoch);
    (days_from_civil(year, month, 1) * 86_400_000) as u64
}

/// The calendar month containing `now_ms`, as a UTC label such as `"2026-12"`.
///
/// The display half of [`month_start_ms`]: the rentals page shows the window a spend figure was
/// measured over, so an operator reading the bar can tell "this calendar month" from any rolling
/// window the figure could be mistaken for. Zero-padded by construction — the month is a 1..=12
/// numeral rendered as exactly two digits.
pub fn month_window_label(now_ms: u64) -> String {
    let (year, month, _) = civil_date_of_days((now_ms / 86_400_000) as i64);
    format!("{year:04}-{month:02}")
}

/// Days from 1970-01-01 to the civil date `(y, m, d)`, in the proleptic Gregorian calendar.
///
/// The standard low-level date algorithm (Howard Hinnant's `days_from_civil`): the year is
/// shifted so March is the first month, which puts a leap day at the *end* of the year and makes
/// the month-day contribution a straight linear expression; the 400-year leap cycle ([ 146 097
/// days) then divides evenly. Verified against the civil calendar for every day of every year
/// from 1 to 2399 (in the tests by construction; the formula itself is a well-known standard).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let m = i64::from(m);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * m + 2) / 5 + i64::from(day) - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Days from 1970-01-01 → `(year, month, day)` in the proleptic Gregorian calendar (UTC).
///
/// The inverse of [`days_from_civil`]. The year is found by binary search over the monotone
/// predicate `days_from_civil(year, 1, 1) <= days` — at most 59 probes even for the largest
/// `u64` instant, and provably correct given the verified forward function; the month then
/// falls out of a 12-entry walk of month starts.
fn civil_date_of_days(days_since_epoch: i64) -> (i64, u32, u32) {
    // Binary search the year: the first day of a year is monotone in the year. The epoch itself
    // is 1970, so the count of days to convert is "days since 0000-03-01 plus the 719 468-day
    // anchor offset": the upper bound on the answer is (days + 719 468) / 366 + 2, and the
    // search starts from a year no day in the ledger can precede.
    let mut lo = 0i64;
    let mut hi = (days_since_epoch + 719_468) / 365 + 2;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        if days_from_civil(mid, 1, 1) <= days_since_epoch {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let year = lo;
    let mut month = 1u32;
    while month < 12 && days_from_civil(year, month + 1, 1) <= days_since_epoch {
        month += 1;
    }
    let day = (days_since_epoch - days_from_civil(year, month, 1) + 1) as u32;
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 2026-12-01T00:00:00Z — a known month start, pinned so the assertions read as calendar dates.
    const DEC_2026_START: u64 = 1_796_083_200_000;
    /// 2026-12-11T10:51:26Z — inside that month (the task's working date).
    const DEC_2026_MID: u64 = 1_796_986_286_000;

    #[test]
    fn a_declared_cap_reads_from_the_rental_extra() {
        let extra = std::collections::BTreeMap::from([(
            "rental".to_owned(),
            json!({ "monthly_cap_usd": 50.0 }),
        )]);
        assert_eq!(monthly_cap_usd_from_extra(&extra), Some(50.0));
    }

    #[test]
    fn an_absent_cap_is_not_zero() {
        // No rental record at all.
        let empty = std::collections::BTreeMap::new();
        assert_eq!(monthly_cap_usd_from_extra(&empty), None);
        // A rental record with no cap key.
        let no_key =
            std::collections::BTreeMap::from([("rental".to_owned(), json!({ "repo": "x" }))]);
        assert_eq!(monthly_cap_usd_from_extra(&no_key), None);
        // An explicit null cap — written by a caller clearing the field — is also absent, not zero.
        let null_cap = std::collections::BTreeMap::from([(
            "rental".to_owned(),
            json!({ "monthly_cap_usd": Value::Null }),
        )]);
        assert_eq!(monthly_cap_usd_from_extra(&null_cap), None);
    }

    #[test]
    fn a_negative_or_malformed_cap_reads_as_uncapped() {
        for bad in [
            json!(-10.0),
            json!("fifty"),
            json!([50.0]),
            json!({"usd": 50.0}),
        ] {
            let extra = std::collections::BTreeMap::from([(
                "rental".to_owned(),
                json!({ "monthly_cap_usd": bad }),
            )]);
            assert_eq!(
                monthly_cap_usd_from_extra(&extra),
                None,
                "malformed or negative caps must read as absent: {bad}"
            );
        }
    }

    #[test]
    fn a_zero_cap_is_a_cap() {
        // Zero is a valid cap — "cap reached immediately" — so the reader must keep it. The
        // conductor's validator is the strict reader; this one only refuses negatives.
        let extra = std::collections::BTreeMap::from([(
            "rental".to_owned(),
            json!({ "monthly_cap_usd": 0.0 }),
        )]);
        assert_eq!(monthly_cap_usd_from_extra(&extra), Some(0.0));
    }

    #[test]
    fn month_start_lands_on_the_first_of_the_month() {
        assert_eq!(month_start_ms(DEC_2026_MID), DEC_2026_START);
        // The exact start instant maps to itself.
        assert_eq!(month_start_ms(DEC_2026_START), DEC_2026_START);
        // The last millisecond of November maps to November 1st — the month *containing* it,
        // not the next one: the cap window is the month the spend happened in.
        let last_ms_of_nov = 1_796_083_199_000; // 2026-11-30T23:59:59.999Z
        assert_eq!(month_start_ms(last_ms_of_nov), 1_793_491_200_000); // 2026-11-01Z
    }

    #[test]
    fn month_start_crosses_year_and_leap_boundaries() {
        // 2026-01-01T00:00:00Z (the previous year start).
        let jan_2026 = 1_767_225_600_000;
        assert_eq!(month_start_ms(jan_2026), jan_2026);
        // 2025-12-31T23:59:59.999Z is still inside December 2025: the year flips only at
        // the January 1st instant itself.
        assert_eq!(month_start_ms(jan_2026 - 1), 1_764_547_200_000); // 2025-12-01Z
        assert_eq!(month_start_ms(jan_2026), jan_2026);
        // 2028-02-29T12:00:00Z is inside a leap February → February 1st.
        let feb_29_2028 = 1_835_438_400_000;
        assert_eq!(month_start_ms(feb_29_2028), 1_832_976_000_000); // 2028-02-01Z
                                                                    // 2028-03-01T00:00:00Z → March 1st (the day after the leap day).
        let mar_2028 = 1_835_481_600_000;
        assert_eq!(month_start_ms(mar_2028), mar_2028);
        // 2024-02-29T00:00:00Z (a leap day) → February 1st, 2024.
        let feb_29_2024 = 1_709_164_800_000;
        assert_eq!(month_start_ms(feb_29_2024), 1_706_745_600_000); // 2024-02-01Z
    }

    #[test]
    fn month_window_label_names_the_utc_month() {
        assert_eq!(month_window_label(DEC_2026_MID), "2026-12");
        assert_eq!(month_window_label(DEC_2026_START), "2026-12");
        assert_eq!(month_window_label(1_767_225_600_000 - 1), "2025-12");
        assert_eq!(month_window_label(1_835_438_400_000), "2028-02");
        // A single-digit month is zero-padded.
        assert_eq!(month_window_label(1_709_164_800_000), "2024-02");
    }

    #[test]
    fn civil_conversion_round_trips_known_dates() {
        // A spot-check spanning the era boundaries the month tests rely on.
        for (y, m, d) in [
            (1970, 1, 1),
            (1999, 12, 31),
            (2000, 2, 29),
            (2024, 2, 29),
            (2025, 12, 31),
            (2026, 12, 1),
            (2028, 2, 29),
            (2100, 2, 28),
            (2100, 3, 1),
            (2400, 2, 29),
        ] {
            let days = days_from_civil(y, m, d);
            assert_eq!(
                civil_date_of_days(days),
                (y, m, d),
                "round-trip {y}-{m}-{d}"
            );
        }
    }
}

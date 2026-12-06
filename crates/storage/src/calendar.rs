//! UTC hours, days and calendar months, in Unix milliseconds.
//!
//! Rollups are per UTC hour, status-page bars per UTC day, and email limits
//! per UTC calendar month. All rounding here floors toward negative infinity,
//! so it is correct before 1970 too.

use uptimeworker_core::Timestamp;

pub(crate) const HOUR_MS: i64 = 3_600_000;
pub(crate) const DAY_MS: i64 = 24 * HOUR_MS;

/// The start of the `width`-millisecond slot containing `t`, counted from the
/// epoch.
pub(crate) fn floor_to(t: i64, width: i64) -> i64 {
    t.div_euclid(width).saturating_mul(width)
}

/// The start of the first slot at or after `t`.
pub(crate) fn ceil_to(t: i64, width: i64) -> i64 {
    let floor = floor_to(t, width);
    if floor == t {
        t
    } else {
        floor.saturating_add(width)
    }
}

/// The start of the UTC calendar month containing `at`, and of the next one.
pub fn month_bounds(at: Timestamp) -> (Timestamp, Timestamp) {
    let day = at.as_unix_millis().div_euclid(DAY_MS);
    let (year, month, _) = civil_from_days(day);
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let start = days_from_civil(year, month, 1).saturating_mul(DAY_MS);
    let end = days_from_civil(next_year, next_month, 1).saturating_mul(DAY_MS);
    (
        Timestamp::from_unix_millis(start),
        Timestamp::from_unix_millis(end),
    )
}

/// Days since 1970-01-01 for a proleptic Gregorian date. Howard Hinnant's
/// `days_from_civil`.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date of a day number from [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn rounding() {
        assert_eq!(floor_to(7_199_999, HOUR_MS), HOUR_MS);
        assert_eq!(floor_to(-1, HOUR_MS), -HOUR_MS);
        assert_eq!(ceil_to(HOUR_MS, HOUR_MS), HOUR_MS);
        assert_eq!(ceil_to(HOUR_MS + 1, HOUR_MS), 2 * HOUR_MS);
        assert_eq!(ceil_to(-1, HOUR_MS), 0);
    }

    #[test]
    fn civil_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(civil_from_days(11_017), (2000, 3, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        for day in -800_000..800_000 {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m, d), day);
        }
    }

    #[test]
    fn month_bounds_at_edges() {
        // 2026-12-31T23:59:59.999Z and 2027-01-01T00:00:00Z.
        let jan_2027 = days_from_civil(2027, 1, 1) * DAY_MS;
        let dec_2026 = days_from_civil(2026, 12, 1) * DAY_MS;
        let feb_2027 = days_from_civil(2027, 2, 1) * DAY_MS;
        assert_eq!(month_bounds(ts(jan_2027 - 1)), (ts(dec_2026), ts(jan_2027)));
        assert_eq!(month_bounds(ts(jan_2027)), (ts(jan_2027), ts(feb_2027)));
        // February in a leap year.
        let feb_2028 = days_from_civil(2028, 2, 1) * DAY_MS;
        let mar_2028 = days_from_civil(2028, 3, 1) * DAY_MS;
        assert_eq!(mar_2028 - feb_2028, 29 * DAY_MS);
        assert_eq!(month_bounds(ts(mar_2028 - 1)), (ts(feb_2028), ts(mar_2028)));
        assert_eq!(month_bounds(ts(-1)).0, ts(-31 * DAY_MS));
    }
}

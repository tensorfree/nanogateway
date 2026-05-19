//! Aligned-window math.
//!
//! All time-window arithmetic lives in Rust. The storage backend (Lua, SQL)
//! only sees pre-computed deltas — no date logic in scripts. Boundaries are
//! UTC:
//!
//! - `second` / `minute` / `hour` / `day`: floor to a fixed multiple of micros.
//! - `week`: floor to the most recent Monday 00:00 UTC.
//! - `month`: floor to the 1st of the current calendar month 00:00 UTC.
//!
//! Calendar-interval helpers can in principle fail if a timestamp falls
//! outside chrono's representable range (~±262_000 years from epoch). That's
//! unreachable for real wall-clock inputs, but rather than silently degrading
//! we propagate it as [`AlignError`] so a regression in the clock source
//! surfaces loudly.

use chrono::{DateTime, Datelike, NaiveDate, TimeDelta, TimeZone, Utc};
use nanogateway_config::Interval;

const MICROS_PER_SECOND: i64 = 1_000_000;
const MICROS_PER_MINUTE: i64 = 60 * MICROS_PER_SECOND;
const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MINUTE;
const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;
const MICROS_PER_WEEK: i64 = 7 * MICROS_PER_DAY;

/// Calendar arithmetic failure. Only fires for inputs outside chrono's
/// representable `DateTime<Utc>` range.
#[derive(Debug, thiserror::Error)]
pub enum AlignError {
    #[error("timestamp out of representable range: {0} micros")]
    TimestampOutOfRange(i64),
}

/// Floor `now_micros` to the most recent aligned window start for `interval`.
pub fn align_floor_micros(now_micros: i64, interval: Interval) -> Result<i64, AlignError> {
    match interval {
        Interval::Second => Ok(floor_to_multiple(now_micros, MICROS_PER_SECOND)),
        Interval::Minute => Ok(floor_to_multiple(now_micros, MICROS_PER_MINUTE)),
        Interval::Hour => Ok(floor_to_multiple(now_micros, MICROS_PER_HOUR)),
        Interval::Day => Ok(floor_to_multiple(now_micros, MICROS_PER_DAY)),
        Interval::Week => align_week_floor(now_micros),
        Interval::Month => align_month_floor(now_micros),
    }
}

/// The next aligned boundary strictly after `now_micros`. Used to compute the
/// `Retry-After` value on a 429.
pub fn next_aligned_boundary_micros(
    now_micros: i64,
    interval: Interval,
) -> Result<i64, AlignError> {
    let current = align_floor_micros(now_micros, interval)?;
    match interval {
        Interval::Second => Ok(current + MICROS_PER_SECOND),
        Interval::Minute => Ok(current + MICROS_PER_MINUTE),
        Interval::Hour => Ok(current + MICROS_PER_HOUR),
        Interval::Day => Ok(current + MICROS_PER_DAY),
        Interval::Week => Ok(current + MICROS_PER_WEEK),
        Interval::Month => advance_month(current),
    }
}

/// Number of whole aligned intervals elapsed between `last_refilled_at_micros`
/// and `now_micros`. Returns 0 if `last_refilled_at_micros` is already in the
/// current window (or in the future, which would only happen under backward
/// clock skew).
pub fn intervals_elapsed(
    last_refilled_at_micros: i64,
    now_micros: i64,
    interval: Interval,
) -> Result<u64, AlignError> {
    let aligned_now = align_floor_micros(now_micros, interval)?;
    if last_refilled_at_micros >= aligned_now {
        return Ok(0);
    }
    let aligned_last = align_floor_micros(last_refilled_at_micros, interval)?;
    match interval {
        Interval::Second => Ok(count_fixed(aligned_last, aligned_now, MICROS_PER_SECOND)),
        Interval::Minute => Ok(count_fixed(aligned_last, aligned_now, MICROS_PER_MINUTE)),
        Interval::Hour => Ok(count_fixed(aligned_last, aligned_now, MICROS_PER_HOUR)),
        Interval::Day => Ok(count_fixed(aligned_last, aligned_now, MICROS_PER_DAY)),
        Interval::Week => Ok(count_fixed(aligned_last, aligned_now, MICROS_PER_WEEK)),
        Interval::Month => count_calendar_months(aligned_last, aligned_now),
    }
}

/// Monotonic per-aligned-window index. Adjacent windows differ by 1, so the
/// storage backend can compute `intervals_elapsed = now_index - last_index`
/// without any date arithmetic of its own. Defined for each interval as:
///
/// - `second`/`minute`/`hour`/`day`: `aligned_floor / interval_micros`
/// - `week`: number of full weeks since 1970-01-05 00:00 UTC (the first
///   Monday after the Unix epoch)
/// - `month`: `year * 12 + (month - 1)` UTC
pub fn window_index(now_micros: i64, interval: Interval) -> Result<i64, AlignError> {
    let aligned = align_floor_micros(now_micros, interval)?;
    match interval {
        Interval::Second => Ok(aligned / MICROS_PER_SECOND),
        Interval::Minute => Ok(aligned / MICROS_PER_MINUTE),
        Interval::Hour => Ok(aligned / MICROS_PER_HOUR),
        Interval::Day => Ok(aligned / MICROS_PER_DAY),
        Interval::Week => {
            // 1970-01-05 00:00 UTC was the first Monday after the epoch
            // (the epoch itself was a Thursday). Subtracting that offset
            // makes `aligned` a multiple of MICROS_PER_WEEK.
            const FIRST_MONDAY_MICROS: i64 = 4 * MICROS_PER_DAY;
            Ok((aligned - FIRST_MONDAY_MICROS) / MICROS_PER_WEEK)
        }
        Interval::Month => {
            let dt = DateTime::<Utc>::from_timestamp_micros(aligned)
                .ok_or(AlignError::TimestampOutOfRange(aligned))?;
            Ok(i64::from(dt.year()) * 12 + i64::from(dt.month()) - 1)
        }
    }
}

/// Seconds until the next aligned boundary, rounded up to at least 1.
/// Returned as `Retry-After: <secs>` in the 429 response.
pub fn retry_after_secs(now_micros: i64, interval: Interval) -> Result<u64, AlignError> {
    let next = next_aligned_boundary_micros(now_micros, interval)?;
    let delta_micros = (next - now_micros).max(0);
    // Round up; never return 0 (which clients interpret as "retry now",
    // potentially producing a 429 loop).
    let secs = (delta_micros + MICROS_PER_SECOND - 1) / MICROS_PER_SECOND;
    Ok(u64::try_from(secs.max(1)).unwrap_or(1))
}

// --- internals ---

/// Floor `n` to the nearest non-positive-offset multiple of `denom`. Handles
/// negative `n` correctly via `rem_euclid` (e.g. pre-1970 timestamps).
fn floor_to_multiple(n: i64, denom: i64) -> i64 {
    n - n.rem_euclid(denom)
}

fn align_week_floor(now_micros: i64) -> Result<i64, AlignError> {
    let dt = DateTime::<Utc>::from_timestamp_micros(now_micros)
        .ok_or(AlignError::TimestampOutOfRange(now_micros))?;
    let weekday_offset = i64::from(dt.weekday().num_days_from_monday());
    let midnight = dt
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .ok_or(AlignError::TimestampOutOfRange(now_micros))?;
    let midnight_utc = Utc.from_utc_datetime(&midnight);
    let monday_utc = midnight_utc - TimeDelta::days(weekday_offset);
    Ok(monday_utc.timestamp_micros())
}

fn align_month_floor(now_micros: i64) -> Result<i64, AlignError> {
    let dt = DateTime::<Utc>::from_timestamp_micros(now_micros)
        .ok_or(AlignError::TimestampOutOfRange(now_micros))?;
    let first = NaiveDate::from_ymd_opt(dt.year(), dt.month(), 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .ok_or(AlignError::TimestampOutOfRange(now_micros))?;
    Ok(Utc.from_utc_datetime(&first).timestamp_micros())
}

/// Compute the start of the month after `aligned_month_micros` (which is
/// expected to itself be the 1st of some month at 00:00 UTC).
fn advance_month(aligned_month_micros: i64) -> Result<i64, AlignError> {
    let dt = DateTime::<Utc>::from_timestamp_micros(aligned_month_micros)
        .ok_or(AlignError::TimestampOutOfRange(aligned_month_micros))?;
    let (year, month) = if dt.month() == 12 {
        (dt.year() + 1, 1)
    } else {
        (dt.year(), dt.month() + 1)
    };
    let first = NaiveDate::from_ymd_opt(year, month, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .ok_or(AlignError::TimestampOutOfRange(aligned_month_micros))?;
    Ok(Utc.from_utc_datetime(&first).timestamp_micros())
}

fn count_fixed(aligned_last: i64, aligned_now: i64, denom: i64) -> u64 {
    let delta = (aligned_now - aligned_last).max(0);
    u64::try_from(delta / denom).unwrap_or(0)
}

fn count_calendar_months(
    aligned_last_month: i64,
    aligned_now_month: i64,
) -> Result<u64, AlignError> {
    let dt_now = DateTime::<Utc>::from_timestamp_micros(aligned_now_month)
        .ok_or(AlignError::TimestampOutOfRange(aligned_now_month))?;
    let dt_last = DateTime::<Utc>::from_timestamp_micros(aligned_last_month)
        .ok_or(AlignError::TimestampOutOfRange(aligned_last_month))?;
    let months_diff = (dt_now.year() - dt_last.year()) * 12
        + (i32::try_from(dt_now.month()).unwrap_or(0)
            - i32::try_from(dt_last.month()).unwrap_or(0));
    Ok(u64::try_from(months_diff.max(0)).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s)
            .unwrap_or_else(|e| panic!("bad rfc3339 {s}: {e}"))
            .with_timezone(&Utc)
            .timestamp_micros()
    }

    // --- align_floor: fixed intervals ---

    #[test]
    fn align_floor_second() {
        let now = ts("2026-05-11T12:34:56.789Z");
        let aligned = align_floor_micros(now, Interval::Second).unwrap();
        assert_eq!(aligned, ts("2026-05-11T12:34:56Z"));
    }

    #[test]
    fn align_floor_minute() {
        let now = ts("2026-05-11T12:34:56.789Z");
        let aligned = align_floor_micros(now, Interval::Minute).unwrap();
        assert_eq!(aligned, ts("2026-05-11T12:34:00Z"));
    }

    #[test]
    fn align_floor_hour() {
        let now = ts("2026-05-11T12:34:56.789Z");
        let aligned = align_floor_micros(now, Interval::Hour).unwrap();
        assert_eq!(aligned, ts("2026-05-11T12:00:00Z"));
    }

    #[test]
    fn align_floor_day() {
        let now = ts("2026-05-11T12:34:56.789Z");
        let aligned = align_floor_micros(now, Interval::Day).unwrap();
        assert_eq!(aligned, ts("2026-05-11T00:00:00Z"));
    }

    // --- align_floor: week ---

    #[test]
    fn align_floor_week_on_monday() {
        // 2026-05-11 was a Monday.
        let now = ts("2026-05-11T12:34:56Z");
        let aligned = align_floor_micros(now, Interval::Week).unwrap();
        assert_eq!(aligned, ts("2026-05-11T00:00:00Z"));
    }

    #[test]
    fn align_floor_week_mid_week() {
        // 2026-05-13 is a Wednesday → floor to Monday 2026-05-11.
        let now = ts("2026-05-13T08:00:00Z");
        let aligned = align_floor_micros(now, Interval::Week).unwrap();
        assert_eq!(aligned, ts("2026-05-11T00:00:00Z"));
    }

    #[test]
    fn align_floor_week_sunday() {
        // 2026-05-17 is a Sunday → floor to Monday 2026-05-11.
        let now = ts("2026-05-17T23:59:59Z");
        let aligned = align_floor_micros(now, Interval::Week).unwrap();
        assert_eq!(aligned, ts("2026-05-11T00:00:00Z"));
    }

    #[test]
    fn align_floor_week_crosses_year() {
        // 2026-01-01 is a Thursday → floor to Monday 2025-12-29.
        let now = ts("2026-01-01T03:14:15Z");
        let aligned = align_floor_micros(now, Interval::Week).unwrap();
        assert_eq!(aligned, ts("2025-12-29T00:00:00Z"));
    }

    // --- align_floor: month ---

    #[test]
    fn align_floor_month_mid_month() {
        let now = ts("2026-05-11T12:34:56Z");
        let aligned = align_floor_micros(now, Interval::Month).unwrap();
        assert_eq!(aligned, ts("2026-05-01T00:00:00Z"));
    }

    #[test]
    fn align_floor_month_at_first() {
        let now = ts("2026-05-01T00:00:00Z");
        let aligned = align_floor_micros(now, Interval::Month).unwrap();
        assert_eq!(aligned, now);
    }

    #[test]
    fn align_floor_month_at_end() {
        let now = ts("2026-05-31T23:59:59.999Z");
        let aligned = align_floor_micros(now, Interval::Month).unwrap();
        assert_eq!(aligned, ts("2026-05-01T00:00:00Z"));
    }

    // --- intervals_elapsed: fixed ---

    #[test]
    fn intervals_elapsed_minute_zero_within_window() {
        let last = ts("2026-05-11T12:34:00Z");
        let now = ts("2026-05-11T12:34:30Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Minute).unwrap(), 0);
    }

    #[test]
    fn intervals_elapsed_minute_one_after_boundary() {
        let last = ts("2026-05-11T12:34:00Z");
        let now = ts("2026-05-11T12:35:05Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Minute).unwrap(), 1);
    }

    #[test]
    fn intervals_elapsed_hour_seven() {
        let last = ts("2026-05-11T05:00:00Z");
        let now = ts("2026-05-11T12:30:00Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Hour).unwrap(), 7);
    }

    #[test]
    fn intervals_elapsed_clock_skew_returns_zero() {
        let last = ts("2026-05-11T13:00:00Z"); // future relative to now
        let now = ts("2026-05-11T12:30:00Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Hour).unwrap(), 0);
    }

    // --- intervals_elapsed: week ---

    #[test]
    fn intervals_elapsed_week_one() {
        let last = ts("2026-05-04T00:00:00Z"); // Monday
        let now = ts("2026-05-12T15:00:00Z"); // Tuesday next week
        assert_eq!(intervals_elapsed(last, now, Interval::Week).unwrap(), 1);
    }

    #[test]
    fn intervals_elapsed_week_two() {
        let last = ts("2026-04-27T00:00:00Z"); // Monday
        let now = ts("2026-05-13T12:00:00Z"); // Wednesday two weeks later
        assert_eq!(intervals_elapsed(last, now, Interval::Week).unwrap(), 2);
    }

    // --- intervals_elapsed: month ---

    #[test]
    fn intervals_elapsed_month_one() {
        let last = ts("2026-04-15T00:00:00Z");
        let now = ts("2026-05-10T00:00:00Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Month).unwrap(), 1);
    }

    #[test]
    fn intervals_elapsed_month_eleven_across_year() {
        let last = ts("2025-06-15T00:00:00Z");
        let now = ts("2026-05-31T00:00:00Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Month).unwrap(), 11);
    }

    #[test]
    fn intervals_elapsed_month_thirteen_across_year() {
        let last = ts("2025-04-30T00:00:00Z");
        let now = ts("2026-05-01T00:00:00Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Month).unwrap(), 13);
    }

    #[test]
    fn intervals_elapsed_month_within_same_month_is_zero() {
        let last = ts("2026-05-01T00:00:00Z");
        let now = ts("2026-05-31T23:00:00Z");
        assert_eq!(intervals_elapsed(last, now, Interval::Month).unwrap(), 0);
    }

    // --- retry_after_secs ---

    #[test]
    fn retry_after_within_minute() {
        let now = ts("2026-05-11T12:34:50Z");
        // Next minute boundary is 12:35:00 → 10 seconds.
        assert_eq!(retry_after_secs(now, Interval::Minute).unwrap(), 10);
    }

    #[test]
    fn retry_after_at_boundary_rolls_to_next() {
        // Exactly at 12:34:00 — next minute is 12:35:00, 60 seconds away.
        let now = ts("2026-05-11T12:34:00Z");
        assert_eq!(retry_after_secs(now, Interval::Minute).unwrap(), 60);
    }

    #[test]
    fn retry_after_at_boundary_minus_one_micro() {
        // 12:34:59.999999 → next is 12:35:00, just under 1 second away;
        // rounds up to 1.
        let now = ts("2026-05-11T12:34:59.999999Z");
        assert_eq!(retry_after_secs(now, Interval::Minute).unwrap(), 1);
    }

    #[test]
    fn retry_after_month_at_first() {
        // 2026-05-01 00:00:00 → next is 2026-06-01 00:00:00 → 30 days.
        let now = ts("2026-05-01T00:00:00Z");
        let secs = retry_after_secs(now, Interval::Month).unwrap();
        assert_eq!(secs, 31 * 86_400);
    }

    #[test]
    fn retry_after_month_february_leap() {
        // 2024-02-01 → next is 2024-03-01 → 29 days (leap year).
        let now = ts("2024-02-01T00:00:00Z");
        let secs = retry_after_secs(now, Interval::Month).unwrap();
        assert_eq!(secs, 29 * 86_400);
    }

    // --- next_aligned_boundary_micros ---

    #[test]
    fn next_boundary_month_december_rolls_year() {
        let now = ts("2026-12-15T00:00:00Z");
        let next = next_aligned_boundary_micros(now, Interval::Month).unwrap();
        assert_eq!(next, ts("2027-01-01T00:00:00Z"));
    }

    #[test]
    fn next_boundary_week_sunday_rolls_to_monday() {
        let now = ts("2026-05-17T12:00:00Z"); // Sunday
        let next = next_aligned_boundary_micros(now, Interval::Week).unwrap();
        assert_eq!(next, ts("2026-05-18T00:00:00Z"));
    }

    // --- window_index ---

    #[test]
    fn window_index_adjacent_seconds() {
        let a = ts("2026-05-11T12:34:56Z");
        let b = ts("2026-05-11T12:34:57.5Z");
        assert_eq!(
            window_index(b, Interval::Second).unwrap() - window_index(a, Interval::Second).unwrap(),
            1
        );
    }

    #[test]
    fn window_index_adjacent_weeks() {
        let a = ts("2026-05-11T00:00:00Z"); // Monday
        let b = ts("2026-05-18T00:00:00Z"); // next Monday
        assert_eq!(
            window_index(b, Interval::Week).unwrap() - window_index(a, Interval::Week).unwrap(),
            1
        );
    }

    #[test]
    fn window_index_week_first_monday_is_zero() {
        // 1970-01-05 was the first Monday after the Unix epoch.
        let first_monday = ts("1970-01-05T00:00:00Z");
        assert_eq!(window_index(first_monday, Interval::Week).unwrap(), 0);
        // Sunday 1970-01-04 falls into the *previous* week (negative index).
        assert_eq!(
            window_index(ts("1970-01-04T12:00:00Z"), Interval::Week).unwrap(),
            -1
        );
    }

    #[test]
    fn window_index_adjacent_months_within_year() {
        let a = ts("2026-04-15T00:00:00Z");
        let b = ts("2026-05-01T00:00:00Z");
        assert_eq!(
            window_index(b, Interval::Month).unwrap() - window_index(a, Interval::Month).unwrap(),
            1
        );
    }

    #[test]
    fn window_index_adjacent_months_across_year() {
        let a = ts("2025-12-15T00:00:00Z");
        let b = ts("2026-01-15T00:00:00Z");
        assert_eq!(
            window_index(b, Interval::Month).unwrap() - window_index(a, Interval::Month).unwrap(),
            1
        );
    }

    #[test]
    fn window_index_month_diff_thirteen_across_year() {
        let a = ts("2025-04-30T00:00:00Z");
        let b = ts("2026-05-01T00:00:00Z");
        assert_eq!(
            window_index(b, Interval::Month).unwrap() - window_index(a, Interval::Month).unwrap(),
            13
        );
    }
}

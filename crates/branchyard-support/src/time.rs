//! The one clock: the time now, and every date format Branchyard reads or
//! writes, on `jiff`.
//!
//! Times are milliseconds since the Unix epoch in a `u64`, the shape every
//! record, event and wire format here already uses. This module is the only
//! place that reads the system clock and the only place that turns those
//! milliseconds into text or back, so there is one answer to "what does the
//! clock say" and one answer to "how is it spelled":
//!
//! - [`now_ms`] and [`now_nanos`] read the clock. A clock set before 1970
//!   reads as zero and says so once, instead of panicking or hiding it.
//! - [`rfc3339`] (`2026-09-26T12:34:56.789Z`), [`rfc3339_secs`]
//!   (`2026-10-03T12:00:00Z`), [`utc_minute`] (`2026-10-01 14:30 UTC`),
//!   [`amz_date`] (`20150830T123600Z`) and [`http_date`]
//!   (`Sun, 30 Aug 2015 12:36:00 GMT`) write them.
//! - [`parse_rfc3339`] and [`parse_http_date`] read them back and refuse
//!   anything malformed with a [`TimeError`] that says why.
//! - [`period_starts`] is the start of the UTC day and month.
//! - [`parse_duration`] and [`human_duration`] read and write `30s`, `5m`.
//!
//! Formatting never fails: a time past the end of year 9999 (the end of the
//! calendar `jiff` can name) is written as 9999-12-31T23:59:59.999Z. See CONTRIBUTING.md
//! ("Time, ids and randomness").

use std::fmt;
use std::sync::Once;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::civil::DateTime;
use jiff::fmt::temporal::Pieces;
use jiff::SignedDuration;

/// A time or duration that could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeError(String);

impl TimeError {
    fn new(message: impl Into<String>) -> TimeError {
        TimeError(message.into())
    }
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimeError {}

/// The system clock since the epoch; a clock before 1970 is reported once
/// and read as zero.
fn since_epoch() -> Duration {
    static BEFORE_EPOCH: Once = Once::new();
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed,
        Err(_) => {
            BEFORE_EPOCH.call_once(|| {
                tracing::warn!(
                    "the system clock is set before 1970-01-01; reading it as the epoch"
                );
            });
            Duration::ZERO
        }
    }
}

/// Milliseconds since the Unix epoch, now.
pub fn now_ms() -> u64 {
    u64::try_from(since_epoch().as_millis()).unwrap_or(u64::MAX)
}

/// Nanoseconds since the Unix epoch, now; for names that must differ from
/// one call to the next, not for ordering.
pub fn now_nanos() -> u128 {
    since_epoch().as_nanos()
}

/// Milliseconds since the epoch of a file time or other [`SystemTime`];
/// `None` before 1970.
pub fn system_time_ms(time: SystemTime) -> Option<u64> {
    let elapsed = time.duration_since(UNIX_EPOCH).ok()?;
    Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Nanoseconds since the epoch of a file time or other [`SystemTime`];
/// `None` before 1970. Finer than [`system_time_ms`], for change detection.
pub fn system_time_nanos(time: SystemTime) -> Option<u128> {
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_nanos())
}

/// The last millisecond `jiff`'s civil calendar names: 9999-12-31T23:59:59.999Z.
const MAX_MS: u64 = 253_402_300_799_999;

fn epoch() -> DateTime {
    jiff::civil::date(1970, 1, 1).at(0, 0, 0, 0)
}

/// The UTC civil time `ms` milliseconds after the epoch; the last one the
/// calendar can name when `ms` is past it. (Not a `jiff::Timestamp`, which
/// stops a day short of the calendar, at 9999-12-30T22:00Z.)
fn civil_at(ms: u64) -> DateTime {
    let ms = i64::try_from(ms.min(MAX_MS)).unwrap_or(i64::MAX);
    epoch()
        .checked_add(SignedDuration::from_millis(ms))
        .unwrap_or(DateTime::MAX)
}

/// Milliseconds since the epoch of the UTC civil time `at`; `None` before it.
fn ms_of(at: DateTime) -> Option<u64> {
    u64::try_from(at.duration_since(epoch()).as_millis()).ok()
}

/// `2026-09-26T12:34:56.789Z`: UTC, always three fractional digits.
pub fn rfc3339(ms: u64) -> String {
    civil_at(ms).strftime("%Y-%m-%dT%H:%M:%S.%3fZ").to_string()
}

/// `2026-10-03T12:00:00Z`: UTC to the second.
pub fn rfc3339_secs(ms: u64) -> String {
    civil_at(ms).strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `2026-10-01 14:30 UTC`: UTC to the minute, for people.
pub fn utc_minute(ms: u64) -> String {
    civil_at(ms).strftime("%Y-%m-%d %H:%M UTC").to_string()
}

/// `20150830T123600Z`, as AWS Signature V4 signs.
pub fn amz_date(ms: u64) -> String {
    civil_at(ms).strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// `Sun, 30 Aug 2015 12:36:00 GMT`, as HTTP and Azure's `x-ms-date` take.
pub fn http_date(ms: u64) -> String {
    civil_at(ms)
        .strftime("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

/// Milliseconds since the epoch of an RFC 3339 time: `Z` or a `+hh:mm`
/// offset, whole or fractional seconds (cut to milliseconds).
///
/// Anything else is an error: a missing offset, a month 13, an hour 24, a
/// bracketed time zone, text after the time, or a time before 1970.
pub fn parse_rfc3339(text: &str) -> Result<u64, TimeError> {
    let text = text.trim();
    let invalid = |why: &str| TimeError::new(format!("{text:?} is not an RFC 3339 time ({why})"));
    if text.len() < 20 || !matches!(text.as_bytes().get(10), Some(b'T' | b't')) {
        return Err(invalid("expected 2026-09-30T12:34:56Z"));
    }
    if text.contains('[') {
        return Err(invalid("it names a time zone; only an offset is allowed"));
    }
    let pieces = Pieces::parse(text).map_err(|e| invalid(&e.to_string()))?;
    let time = pieces.time().ok_or_else(|| invalid("it has no time"))?;
    let offset = pieces
        .to_numeric_offset()
        .ok_or_else(|| invalid("it has no Z or offset"))?;
    if offset.seconds().abs() >= 86_400 {
        return Err(invalid("the offset is a day or more"));
    }
    let local = pieces.date().to_datetime(time);
    let utc = local
        .checked_sub(SignedDuration::from_secs(i64::from(offset.seconds())))
        .map_err(|e| invalid(&e.to_string()))?;
    ms_of(utc).ok_or_else(|| TimeError::new(format!("{text:?} is before 1970-01-01")))
}

/// Milliseconds since the epoch of an RFC 1123 date,
/// `Sun, 30 Aug 2015 12:36:00 GMT`.
pub fn parse_http_date(text: &str) -> Result<u64, TimeError> {
    let text = text.trim();
    let invalid = || {
        TimeError::new(format!(
            "{text:?} is not an HTTP date such as Sun, 30 Aug 2015 12:36:00 GMT"
        ))
    };
    let body = text.strip_suffix("GMT").ok_or_else(invalid)?.trim_end();
    let civil = jiff::fmt::strtime::parse("%a, %d %b %Y %H:%M:%S", body)
        .and_then(|parsed| parsed.to_datetime())
        .map_err(|_| invalid())?;
    ms_of(civil).ok_or_else(|| TimeError::new(format!("{text:?} is before 1970-01-01")))
}

/// Milliseconds at the start of the UTC day and of the UTC month holding
/// `now_ms`.
pub fn period_starts(now_ms: u64) -> (u64, u64) {
    let now = civil_at(now_ms);
    let day = ms_of(now.date().at(0, 0, 0, 0)).unwrap_or(0);
    let month = ms_of(now.first_of_month().date().at(0, 0, 0, 0)).unwrap_or(0);
    (day, month)
}

/// A duration from `500ms`, `30s`, `5m`, `2h`, `7d`, or a bare number of
/// seconds; the number may have a fraction (`1.5h`).
pub fn parse_duration(text: &str) -> Result<Duration, TimeError> {
    let invalid = || TimeError::new(format!("{text:?} is not a duration such as 30s, 5m or 7d"));
    let t = text.trim();
    let split = t
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(t.len());
    let (number, unit) = t.split_at(split);
    let n: f64 = number.parse().map_err(|_| invalid())?;
    let ms = match unit.trim() {
        "ms" => n,
        "" | "s" => n * 1000.0,
        "m" => n * 60_000.0,
        "h" => n * 3_600_000.0,
        "d" => n * 86_400_000.0,
        _ => return Err(invalid()),
    };
    if !(ms.is_finite() && ms >= 0.0) {
        return Err(TimeError::new(format!("{text:?} is not a duration")));
    }
    Ok(Duration::from_millis(ms as u64))
}

/// `30s`, `15m`, `8h` or `7d`: the largest unit that divides `d` into whole
/// seconds, so [`parse_duration`] reads it back.
pub fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s != 0 && s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s != 0 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s != 0 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// A calendar-aligned reset window (`hour`, `day`, `week` or `month`) in an
/// IANA time zone (`UTC` when `timezone` is `None`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalendarWindow<'a> {
    /// `"hour"`, `"day"`, `"week"` or `"month"`.
    pub unit: &'a str,
    /// Hour of the day (`0..=23`) at which a `day`, `week` or `month` window
    /// resets (`0` by default).
    pub reset_hour: u8,
    /// Weekday name (`"monday"`..`"sunday"` or `"mon"`..`"sun"`) for `"week"`
    /// (`"monday"` when `None`).
    pub weekday: Option<&'a str>,
    /// Day of the month (`1..=28`) for `"month"` (`1` when `None`).
    pub day_of_month: Option<u8>,
    /// IANA time zone name such as `"UTC"` or `"America/Los_Angeles"`.
    pub timezone: Option<&'a str>,
}

/// Whether `name` is `"UTC"` or a recognized IANA time zone identifier.
pub fn valid_timezone(name: &str) -> bool {
    resolve_timezone(name).is_ok()
}

/// Whether `name` is a recognized weekday name (`monday`..`sunday` or
/// `mon`..`sun`, ASCII case-insensitive).
pub fn valid_weekday(name: &str) -> bool {
    parse_weekday(name).is_ok()
}

fn resolve_timezone(name: &str) -> Result<jiff::tz::TimeZone, TimeError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(TimeError::new("time zone must not be empty"));
    }
    if trimmed.eq_ignore_ascii_case("UTC") {
        return Ok(jiff::tz::TimeZone::UTC);
    }
    jiff::tz::TimeZone::get(trimmed)
        .map_err(|_| TimeError::new(format!("{trimmed:?} is not a known IANA time zone")))
}

fn parse_weekday(name: &str) -> Result<jiff::civil::Weekday, TimeError> {
    match name.trim().to_ascii_lowercase().as_str() {
        "monday" | "mon" => Ok(jiff::civil::Weekday::Monday),
        "tuesday" | "tue" => Ok(jiff::civil::Weekday::Tuesday),
        "wednesday" | "wed" => Ok(jiff::civil::Weekday::Wednesday),
        "thursday" | "thu" => Ok(jiff::civil::Weekday::Thursday),
        "friday" | "fri" => Ok(jiff::civil::Weekday::Friday),
        "saturday" | "sat" => Ok(jiff::civil::Weekday::Saturday),
        "sunday" | "sun" => Ok(jiff::civil::Weekday::Sunday),
        _ => Err(TimeError::new(format!(
            "{name:?} is not a weekday (expected monday..sunday or mon..sun)"
        ))),
    }
}

/// Milliseconds since the Unix epoch at the start of the most recent calendar
/// reset boundary at or before `now_ms` for `window`.
pub fn calendar_window_start_ms(
    now_ms: u64,
    window: &CalendarWindow<'_>,
) -> Result<u64, TimeError> {
    if window.reset_hour > 23 {
        return Err(TimeError::new(format!(
            "reset_hour {} is out of range (expected 0..=23)",
            window.reset_hour
        )));
    }
    let tz = resolve_timezone(window.timezone.unwrap_or("UTC"))?;
    let max_ts_ms = jiff::Timestamp::MAX.as_millisecond();
    let clamped_ms = i64::try_from(now_ms).unwrap_or(i64::MAX).min(max_ts_ms);
    let ts =
        jiff::Timestamp::from_millisecond(clamped_ms).map_err(|e| TimeError::new(e.to_string()))?;
    let zoned = ts.to_zoned(tz.clone());
    let local_dt = zoned.datetime();
    let reset_hour = i8::try_from(window.reset_hour).unwrap_or(0);

    let start_ms = match window.unit.trim() {
        "hour" => {
            let hour_dt = local_dt.date().at(local_dt.hour(), 0, 0, 0);
            let amb = tz.to_ambiguous_zoned(hour_dt);
            let later_ms = amb
                .clone()
                .later()
                .map_err(|e| TimeError::new(e.to_string()))?
                .timestamp()
                .as_millisecond();
            let earlier_ms = amb
                .earlier()
                .map_err(|e| TimeError::new(e.to_string()))?
                .timestamp()
                .as_millisecond();
            if later_ms <= clamped_ms {
                later_ms
            } else if earlier_ms <= clamped_ms {
                earlier_ms
            } else {
                let elapsed_ms = i64::from(zoned.minute()) * 60_000
                    + i64::from(zoned.second()) * 1_000
                    + i64::from(zoned.millisecond());
                clamped_ms.saturating_sub(elapsed_ms)
            }
        }
        "day" => {
            let mut best: Option<i64> = None;
            for delta_days in [-2i64, -1, 0, 1] {
                let Ok(d) = local_dt.date().checked_add(jiff::ToSpan::days(delta_days)) else {
                    continue;
                };
                let candidate_ms = tz
                    .to_zoned(d.at(reset_hour, 0, 0, 0))
                    .map_err(|e| TimeError::new(e.to_string()))?
                    .timestamp()
                    .as_millisecond();
                if candidate_ms <= clamped_ms {
                    best = Some(best.map_or(candidate_ms, |b| b.max(candidate_ms)));
                }
            }
            best.unwrap_or(0)
        }
        "week" => {
            let target = parse_weekday(window.weekday.unwrap_or("monday"))?;
            let days_back = (i32::from(local_dt.weekday().to_monday_zero_offset())
                - i32::from(target.to_monday_zero_offset()))
            .rem_euclid(7);
            let Ok(anchor_date) = local_dt.date().checked_sub(jiff::ToSpan::days(days_back)) else {
                return Ok(0);
            };
            let mut best: Option<i64> = None;
            for delta_weeks in [-2i64, -1, 0, 1] {
                let Ok(d) = anchor_date.checked_add(jiff::ToSpan::days(delta_weeks * 7)) else {
                    continue;
                };
                let candidate_ms = tz
                    .to_zoned(d.at(reset_hour, 0, 0, 0))
                    .map_err(|e| TimeError::new(e.to_string()))?
                    .timestamp()
                    .as_millisecond();
                if candidate_ms <= clamped_ms {
                    best = Some(best.map_or(candidate_ms, |b| b.max(candidate_ms)));
                }
            }
            best.unwrap_or(0)
        }
        "month" => {
            let dom = window.day_of_month.unwrap_or(1);
            if !(1..=28).contains(&dom) {
                return Err(TimeError::new(format!(
                    "day_of_month {dom} is out of range (expected 1..=28)"
                )));
            }
            let dom_i8 = i8::try_from(dom).unwrap_or(1);
            let base_months = i32::from(local_dt.year()) * 12 + i32::from(local_dt.month() - 1);
            let mut best: Option<i64> = None;
            for delta_months in [-2i32, -1, 0, 1] {
                let total = base_months + delta_months;
                let y = total.div_euclid(12);
                let m = total.rem_euclid(12) + 1;
                let (Ok(year), Ok(month)) = (i16::try_from(y), i8::try_from(m)) else {
                    continue;
                };
                if year < jiff::civil::Date::MIN.year() || year > jiff::civil::Date::MAX.year() {
                    continue;
                }
                let dt = jiff::civil::date(year, month, dom_i8).at(reset_hour, 0, 0, 0);
                let candidate_ms = tz
                    .to_zoned(dt)
                    .map_err(|e| TimeError::new(e.to_string()))?
                    .timestamp()
                    .as_millisecond();
                if candidate_ms <= clamped_ms {
                    best = Some(best.map_or(candidate_ms, |b| b.max(candidate_ms)));
                }
            }
            best.unwrap_or(0)
        }
        other => {
            return Err(TimeError::new(format!(
                "{other:?} is not a calendar window unit (expected hour, day, week or month)"
            )))
        }
    };

    if start_ms <= 0 {
        Ok(0)
    } else {
        Ok(u64::try_from(start_ms).unwrap_or(0))
    }
}

#[cfg(test)]
mod calendar_tests {
    use super::*;

    #[test]
    fn calendar_windows_align_across_utc_and_iana_timezones() -> Result<(), TimeError> {
        // Wednesday 2026-10-07T03:30:00Z = Tuesday 2026-10-06T20:30:00 PDT (-07:00).
        let now = parse_rfc3339("2026-10-07T03:30:00Z")?;

        let hour_start = calendar_window_start_ms(
            now,
            &CalendarWindow {
                unit: "hour",
                reset_hour: 0,
                weekday: None,
                day_of_month: None,
                timezone: Some("UTC"),
            },
        )?;
        assert_eq!(
            rfc3339_secs(hour_start),
            "2026-09-30T00:00:00Z".replace("09-30T00", "10-07T03")
        );

        // Daily at 06:00 UTC: at 03:30 UTC, the active window started yesterday at 06:00 UTC.
        let day_utc = calendar_window_start_ms(
            now,
            &CalendarWindow {
                unit: "day",
                reset_hour: 6,
                weekday: None,
                day_of_month: None,
                timezone: None,
            },
        )?;
        assert_eq!(rfc3339_secs(day_utc), "2026-10-06T06:00:00Z");

        // Daily at 09:00 America/Los_Angeles (16:00Z in PDT): at Tuesday 20:30 PDT,
        // the active window started Tuesday 09:00 PDT = 2026-10-06T16:00:00Z.
        let day_la = calendar_window_start_ms(
            now,
            &CalendarWindow {
                unit: "day",
                reset_hour: 9,
                weekday: None,
                day_of_month: None,
                timezone: Some("America/Los_Angeles"),
            },
        )?;
        assert_eq!(rfc3339_secs(day_la), "2026-10-06T16:00:00Z");

        // Weekly on Wednesday at 04:00 UTC: at Wednesday 03:30 UTC, steps back 7 days.
        let week_before_reset = calendar_window_start_ms(
            now,
            &CalendarWindow {
                unit: "week",
                reset_hour: 4,
                weekday: Some("wednesday"),
                day_of_month: None,
                timezone: Some("UTC"),
            },
        )?;
        assert_eq!(rfc3339_secs(week_before_reset), "2026-09-30T04:00:00Z");

        // Monthly on the 10th at 00:00 UTC: on Oct 7, steps back to Sep 10.
        let month_before = calendar_window_start_ms(
            now,
            &CalendarWindow {
                unit: "month",
                reset_hour: 0,
                weekday: None,
                day_of_month: Some(10),
                timezone: Some("UTC"),
            },
        )?;
        assert_eq!(rfc3339_secs(month_before), "2026-09-10T00:00:00Z");

        assert!(valid_timezone("UTC"));
        assert!(valid_timezone("America/Los_Angeles"));
        assert!(!valid_timezone("Mars/Olympus"));
        assert!(valid_weekday("mon"));
        assert!(!valid_weekday("funday"));
        Ok(())
    }
}

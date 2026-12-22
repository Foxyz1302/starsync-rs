//! ISO-8601 wire-timestamp parsing to epoch milliseconds/microseconds
//! (the strings Dart stamps with `DateTime.toIso8601String()` on
//! `state.serverTime`, feed `at`, `members[].since`/`goneSince` and
//! `state.advance.at`; Dart reads them with `DateTime.tryParse` in
//! `protocol.dart` — numbers cited below are Dart `tryParse` behaviour
//! verified against a local Dart SDK, not from a doc page).
//!
//! Hand-rolled civil-date arithmetic (days-from-civil by Howard
//! Hinnant's algorithm); no wall clock, no timezone database, no
//! dependencies. Deterministic in, deterministic out.
//!
//! Accepted forms (the ones Dart's parser accepts and the wire can
//! carry):
//!
//! - `YYYY-MM-DD` (date only, midnight) — Dart accepts this and
//!   `DateTime.tryParse` is documented to accept it. The year is four
//!   or more digits, optionally signed (`-0001-…`, `10000-…` are parsed
//!   by Dart too).
//! - Date and time joined by `T` or a single space (Dart 3 accepts a
//!   space; verified), `HH:MM` with optional `:SS` (Dart accepts
//!   `HH:MM`).
//! - Optional fractional seconds after `.` or `,` (Dart accepts
//!   both), any number of digits; digits past the sixth are truncated
//!   (Dart stores microseconds: `.933985123` reads as `.933985`).
//! - Optional zone: uppercase `Z` (Dart rejects a lowercase `z`), or
//!   an offset `±HH`, `±HHMM` or `±HH:MM` (all three verified in Dart).
//!
//! Deliberate divergences from Dart (documented, per the port brief):
//!
//! 1. **No zone means UTC here, local time in Dart.** A zoneless
//!    `DateTime.tryParse` result is local time; this module has no
//!    timezone source by design, and every wire producer stamps UTC
//!    (`…Z` / `+00:00`). Zoneless input is read as UTC.
//! 2. **Strict field ranges; Dart rolls out-of-range fields over.**
//!    Dart's parser normalises: `2026-13-01…` parses as 2027-01-01,
//!    `2026-02-29` (non-leap) as 2026-03-01, hour `25` adds a day,
//!    second `60` adds a minute. Here, month 1..=12, day valid for the
//!    month (proleptic Gregorian leap years), hour 0..=23, minute and
//!    second 0..=59, offset minute 0..=59 — anything else is `None`. A
//!    wire timestamp Dart's server emits via `toIso8601String` is
//!    always in range, so nothing on the wire changes.
//! 3. **Garbage is `None`, never "now".** Dart's call sites default a
//!    failed parse to `DateTime.now().toUtc()` (`protocol.dart:1377`
//!    for `serverTime`, `:1469` for feed `at`) or to `null`
//!    (`QueueAdvance.fromJson`, `:1248`). This module never invents a
//!    time; callers that need Dart's default must apply it themselves.
//! 4. **No surrounding whitespace** (Dart rejects it too).
//!
//! Epoch milliseconds are Euclidean: `ms = us.div_euclid(1000)`, so a
//! pre-epoch `-500µs` reads as `-1ms`, matching Dart's
//! `millisecondsSinceEpoch` (verified).

/// Parses an ISO-8601 timestamp (see module docs) to epoch
/// microseconds. `None` for anything malformed or out of range.
pub fn parse_iso8601_utc_us(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;

    // Year: optional sign, then digits up to the first '-'. At least
    // four digits (Dart also accepts wider years that way).
    let mut year_negative = false;
    if matches!(bytes.first(), Some(b'+') | Some(b'-')) {
        year_negative = bytes[0] == b'-';
        pos += 1;
    }
    let year_start = pos;
    let mut year: i64 = 0;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        year = year
            .checked_mul(10)?
            .checked_add((bytes[pos] - b'0') as i64)?;
        pos += 1;
    }
    if pos - year_start < 4 {
        return None;
    }
    if year_negative {
        year = -year;
    }

    let month = parse_fixed(bytes, &mut pos, b'-', 2)?;
    let day = parse_fixed(bytes, &mut pos, b'-', 2)?;

    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }

    let (mut hour, mut minute, mut second) = (0i64, 0i64, 0i64);
    let mut microsecond: i64 = 0;
    if pos < bytes.len() {
        // Date/time separator: 'T' or a single space (Dart accepts both).
        if bytes[pos] != b'T' && bytes[pos] != b' ' {
            return None;
        }
        pos += 1;
        hour = parse_digits(bytes, &mut pos, 2)?;
        expect(bytes, &mut pos, b':')?;
        minute = parse_digits(bytes, &mut pos, 2)?;
        if bytes.get(pos) == Some(&b':') {
            pos += 1;
            second = parse_digits(bytes, &mut pos, 2)?;
        }
        if matches!(bytes.get(pos), Some(b'.') | Some(b',')) {
            pos += 1;
            let frac_start = pos;
            // Keep the first six digits (microseconds); later digits
            // are truncated, exactly as Dart truncates past µs.
            let mut place: i64 = 100_000;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                if place > 0 {
                    microsecond += (bytes[pos] - b'0') as i64 * place;
                    place /= 10;
                }
                pos += 1;
            }
            if pos == frac_start {
                return None;
            }
        }
        if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
            return None;
        }
    }

    // Zone: absent (read as UTC — module divergence 1), 'Z', or a
    // ±HH / ±HHMM / ±HH:MM offset.
    let mut offset_secs: i64 = 0;
    if pos < bytes.len() {
        match bytes[pos] {
            b'Z' => pos += 1,
            b'+' | b'-' => {
                let sign: i64 = if bytes[pos] == b'-' { -1 } else { 1 };
                pos += 1;
                let off_hour = parse_digits(bytes, &mut pos, 2)?;
                let off_minute = if pos == bytes.len() {
                    0
                } else if bytes[pos] == b':' {
                    pos += 1;
                    parse_digits(bytes, &mut pos, 2)?
                } else {
                    parse_digits(bytes, &mut pos, 2)?
                };
                if off_hour > 23 || off_minute > 59 {
                    return None;
                }
                offset_secs = sign * (off_hour * 3600 + off_minute * 60);
            }
            _ => return None,
        }
    }
    if pos != bytes.len() {
        return None;
    }

    let days = days_from_civil(year, month, day);
    // i128 intermediate: a signed/wide year near i64::MAX digits is
    // possible in shape, so range-check on conversion instead of
    // wrapping.
    let secs = days * 86_400 + (hour * 3600 + minute * 60 + second - offset_secs) as i128;
    let us = secs * 1_000_000 + microsecond as i128;
    i64::try_from(us).ok()
}

/// Parses an ISO-8601 timestamp (see module docs) to epoch
/// milliseconds (Euclidean: `-500µs` is `-1ms`, as in Dart).
pub fn parse_iso8601_utc_ms(text: &str) -> Option<i64> {
    parse_iso8601_utc_us(text).map(|us| us.div_euclid(1_000))
}

/// Formats epoch milliseconds as a UTC ISO-8601 stamp
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`, Dart's `toIso8601String` shape for a
/// UTC DateTime). The inverse of [`parse_iso8601_utc_ms`] at ms
/// precision (civil-from-days, Hinnant's algorithm).
pub fn format_iso8601_utc_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (hour, rem) = (rem.div_euclid(3_600_000), rem.rem_euclid(3_600_000));
    let (minute, rem) = (rem.div_euclid(60_000), rem.rem_euclid(60_000));
    let (second, millis) = (rem.div_euclid(1_000), rem.rem_euclid(1_000));
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// "3:07", "1:02:03" (Dart `clockText`, library_link.dart:246-250):
/// [`seconds`] rounded to the nearest second.
pub fn clock_text(seconds: f64) -> String {
    let s = seconds.round().max(0.0) as i64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m}:{sec:02}")
    }
}

/// "today", "yesterday", "3 days ago", "last week", "5 weeks ago",
/// "3 months ago", "over a year ago" (Dart `agoText`,
/// library_link.dart:320-329). Both instants are epoch milliseconds.
pub fn ago_text(at_ms: i64, now_ms: i64) -> String {
    let d = (now_ms - at_ms).div_euclid(86_400_000);
    if d < 1 {
        "today".to_owned()
    } else if d < 2 {
        "yesterday".to_owned()
    } else if d < 7 {
        format!("{d} days ago")
    } else if d < 14 {
        "last week".to_owned()
    } else if d < 60 {
        format!("{} weeks ago", d / 7)
    } else if d < 365 {
        format!("{} months ago", d / 30)
    } else {
        "over a year ago".to_owned()
    }
}

/// Reads exactly `count` ASCII digits at `*pos`.
fn parse_digits(bytes: &[u8], pos: &mut usize, count: usize) -> Option<i64> {
    if *pos + count > bytes.len() {
        return None;
    }
    let mut value: i64 = 0;
    for i in 0..count {
        let byte = bytes[*pos + i];
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + (byte - b'0') as i64;
    }
    *pos += count;
    Some(value)
}

/// Expects `sep` at `*pos`, then `count` digits (the `-MM`/`-DD` parts).
fn parse_fixed(bytes: &[u8], pos: &mut usize, sep: u8, count: usize) -> Option<i64> {
    expect(bytes, pos, sep)?;
    parse_digits(bytes, pos, count)
}

fn expect(bytes: &[u8], pos: &mut usize, wanted: u8) -> Option<()> {
    if bytes.get(*pos) == Some(&wanted) {
        *pos += 1;
        Some(())
    } else {
        None
    }
}

fn is_leap_year(year: i64) -> bool {
    year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date
/// (Hinnant's `days_from_civil`).
fn days_from_civil(year_in: i64, month: i64, day: i64) -> i128 {
    let (year_in, month, day) = (i128::from(year_in), i128::from(month), i128::from(day));
    let year = if month <= 2 { year_in - 1 } else { year_in };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400; // [0, 399]
    let month_prime = (month + 9).rem_euclid(12); // Mar = 0 .. Feb = 11
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expectations cross-checked with Python `datetime` (a one-liner
    // computing (dt - epoch) in µs) and, where marked, by running
    // Dart's own `DateTime.tryParse` — both agree with the values
    // below. E.g. 2026-12-16T19:30:44.933985Z:
    //   python: (datetime(2026,12,16,19,30,44,933985,
    //            tzinfo=utc) - epoch) -> 1797449444933985 µs
    //   dart:   DateTime.tryParse(...).microsecondsSinceEpoch
    //           == 1797449444933985
    #[test]
    fn format_round_trips_parse() {
        // Dart toIso8601String shape at ms precision.
        assert_eq!(format_iso8601_utc_ms(1_797_449_444_933), "2026-12-16T19:30:44.933Z");
        assert_eq!(format_iso8601_utc_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso8601_utc_ms(-1), "1969-12-31T23:59:59.999Z");
        for ms in [0, 1, 86_399_999, 86_400_000, 1_797_449_444_933, -86_400_001, 4_102_444_800_000] {
            assert_eq!(parse_iso8601_utc_ms(&format_iso8601_utc_ms(ms)), Some(ms), "{ms}");
        }
    }

    #[test]
    fn wire_fixture_timestamp_from_state_json() {
        // fixtures/wire/state.json (and welcome.json): the captured
        // Dart-server `serverTime`.
        const WIRE: &str = "2026-12-16T19:30:44.933985Z";
        assert_eq!(parse_iso8601_utc_us(WIRE), Some(1_797_449_444_933_985));
        assert_eq!(parse_iso8601_utc_ms(WIRE), Some(1_797_449_444_933));
    }

    #[test]
    fn no_fraction_and_zero_offset_forms() {
        // Dart accepts both (verified) and they mean the same instant.
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44Z"), Some(1_797_449_444_000));
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44+00:00"), Some(1_797_449_444_000));
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44+0000"), Some(1_797_449_444_000));
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44+00"), Some(1_797_449_444_000));
        // A non-zero offset shifts back (Dart-verified value).
        assert_eq!(
            parse_iso8601_utc_us("2026-12-16T19:30:44.933+05:30"),
            Some(1_797_429_644_933_000)
        );
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44.933-05:00"), Some(1_797_467_444_933));
    }

    #[test]
    fn fraction_pads_truncates_and_accepts_comma() {
        // .9 == 900 ms; digits past µs are truncated (Dart-verified).
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44.9Z"), Some(1_797_449_444_900));
        assert_eq!(parse_iso8601_utc_us("2026-12-16T19:30:44.933985123Z"), Some(1_797_449_444_933_985));
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30:44,933Z"), Some(1_797_449_444_933));
    }

    #[test]
    fn date_only_hh_mm_and_space_separator_forms() {
        // Dart accepts all three (verified); zoneless reads as UTC here
        // (documented divergence: Dart reads local time).
        assert_eq!(parse_iso8601_utc_ms("2026-12-16"), Some(1_797_379_200_000));
        assert_eq!(parse_iso8601_utc_ms("2026-12-16T19:30Z"), Some(1_797_449_400_000));
        assert_eq!(parse_iso8601_utc_ms("2026-12-16 19:30:44Z"), Some(1_797_449_444_000));
    }

    #[test]
    fn epoch_and_pre_epoch_are_signed() {
        assert_eq!(parse_iso8601_utc_us("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_utc_ms("1969-12-31T23:59:59Z"), Some(-1_000));
        // -500 µs floors to -1 ms (Dart's millisecondsSinceEpoch).
        assert_eq!(parse_iso8601_utc_us("1969-12-31T23:59:59.999500Z"), Some(-500));
        assert_eq!(parse_iso8601_utc_ms("1969-12-31T23:59:59.999500Z"), Some(-1));
        assert_eq!(parse_iso8601_utc_ms("0001-01-01T00:00:00Z"), Some(-62_135_596_800_000));
    }

    #[test]
    fn leap_years_follow_the_gregorian_rule() {
        // 2024 is a leap year, 2026 is not (Dart would roll 2026-02-29
        // over to Mar 1; here it is rejected — divergence 2).
        assert_eq!(parse_iso8601_utc_ms("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
        assert_eq!(parse_iso8601_utc_ms("2026-02-29T00:00:00Z"), None);
        // Century rule: 2000 leaps, 1900 does not.
        assert!(parse_iso8601_utc_ms("2000-02-29T00:00:00Z").is_some());
        assert_eq!(parse_iso8601_utc_ms("1900-02-29T00:00:00Z"), None);
    }

    #[test]
    fn clock_and_ago_text_match_dart() {
        assert_eq!(clock_text(187.0), "3:07");
        assert_eq!(clock_text(3723.0), "1:02:03");
        assert_eq!(clock_text(0.0), "0:00");
        assert_eq!(clock_text(59.6), "1:00");
        let day = 86_400_000;
        let now = 100 * day;
        assert_eq!(ago_text(now, now), "today");
        assert_eq!(ago_text(now - day, now), "yesterday");
        assert_eq!(ago_text(now - 3 * day, now), "3 days ago");
        assert_eq!(ago_text(now - 10 * day, now), "last week");
        assert_eq!(ago_text(now - 35 * day, now), "5 weeks ago");
        assert_eq!(ago_text(now - 90 * day, now), "3 months ago");
        assert_eq!(ago_text(now - 400 * day, now), "over a year ago");
    }

    #[test]
    fn garbage_and_out_of_range_are_none_never_now() {
        for year in [i64::MAX, -i64::MAX] {
            assert_eq!(parse_iso8601_utc_us(&format!("{year}-01-01T00:00:00Z")), None);
        }
        for bad in [
            "",
            "garbage",
            "2026-12-16T19:30:44Zjunk",
            "2026-12-16T19:30:44Z ",
            " 2026-12-16T19:30:44Z",
            "2026-12-16t19:30:44z", // Dart rejects lowercase t/z
            "2026-1-16T19:30:44Z",  // single-digit fields
            "2026-13-01T00:00:00Z", // Dart rolls this to 2027; we reject
            "2026-12-32T00:00:00Z",
            "2026-12-16T25:00:00Z", // Dart rolls; we reject
            "2026-12-16T19:60:00Z",
            "2026-12-16T19:30:60Z", // no leap-second smearing here
            "2026-12-16T19:30:44+05:60",
            "2026-12-16T19:30:44.",
            "2026-12-16X19:30:44Z",
            "2026/12/16T19:30:44Z",
            "null",
        ] {
            assert_eq!(parse_iso8601_utc_ms(bad), None, "input {bad:?}");
            assert_eq!(parse_iso8601_utc_us(bad), None, "input {bad:?}");
        }
    }
}

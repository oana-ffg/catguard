//! The two timestamp formats the issue service speaks. Everything is UTC.

use std::time::{Duration, SystemTime};

const SECONDS_PER_DAY: i64 = 86_400;

fn unix_from_civil(year: i64, month: i64, day: i64, seconds_of_day: i64) -> Option<i64> {
    let days_in_month = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }
    let shifted_year = year - i64::from(month <= 2);
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some((era * 146_097 + day_of_era - 719_468) * SECONDS_PER_DAY + seconds_of_day)
}

fn system_time(unix: i64, fraction: Duration) -> Option<SystemTime> {
    let base = if unix >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(unix as u64))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(unix.unsigned_abs()))
    };
    base?.checked_add(fraction)
}

fn digits(text: &str, width: usize) -> Option<i64> {
    (text.len() == width && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// Parses `HH:MM:SS` into seconds of the day.
fn clock_time(text: &str) -> Option<i64> {
    let mut parts = text.split(':');
    let (hour, minute, second) = (
        digits(parts.next()?, 2)?,
        digits(parts.next()?, 2)?,
        digits(parts.next()?, 2)?,
    );
    (parts.next().is_none() && hour < 24 && minute < 60 && second < 60)
        .then_some(hour * 3_600 + minute * 60 + second)
}

/// Parses the HTTP `Date` form, such as `Thu, 01 Jan 1970 00:00:37 GMT`.
pub fn parse_http_date(text: &str) -> Option<SystemTime> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (_weekday, rest) = text.trim().split_once(", ")?;
    let mut parts = rest.split(' ');
    let day = digits(parts.next()?, 2)?;
    let month_name = parts.next()?;
    let month = MONTHS.iter().position(|name| *name == month_name)? as i64 + 1;
    let year = digits(parts.next()?, 4)?;
    let time = clock_time(parts.next()?)?;
    if parts.next() != Some("GMT") || parts.next().is_some() {
        return None;
    }
    system_time(unix_from_civil(year, month, day, time)?, Duration::ZERO)
}

/// Parses an RFC 3339 timestamp with optional fractional seconds.
pub fn parse_rfc3339(text: &str) -> Option<SystemTime> {
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.split('-');
    let year = digits(date_parts.next()?, 4)?;
    let month = digits(date_parts.next()?, 2)?;
    let day = digits(date_parts.next()?, 2)?;
    if date_parts.next().is_some() {
        return None;
    }

    let zone_start = time.find(['Z', '+', '-'])?;
    let (clock, zone) = time.split_at(zone_start);
    let offset = match zone.as_bytes()[0] {
        b'Z' if zone.len() == 1 => 0,
        b'Z' => return None,
        sign => {
            let (hours, minutes) = zone[1..].split_once(':')?;
            let offset = digits(hours, 2)? * 3_600 + digits(minutes, 2)? * 60;
            if sign == b'-' { -offset } else { offset }
        }
    };
    let (clock, fraction) = match clock.split_once('.') {
        Some((clock, fraction)) => {
            let value = digits(fraction, fraction.len())?;
            let scale = 10_i64.checked_pow(u32::try_from(fraction.len()).ok()?)?;
            (clock, Duration::from_secs_f64(value as f64 / scale as f64))
        }
        None => (clock, Duration::ZERO),
    };
    let unix = unix_from_civil(year, month, day, clock_time(clock)?)? - offset;
    system_time(unix, fraction)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::SECONDS_PER_DAY;
    use crate::session::LocalDateTime;

    /// Proleptic Gregorian date and time for a Unix timestamp.
    pub fn civil_from_unix(unix: i64) -> LocalDateTime {
        let days = unix.div_euclid(SECONDS_PER_DAY);
        let seconds = unix.rem_euclid(SECONDS_PER_DAY);
        // Howard Hinnant's civil_from_days, counting years from 0000-03-01.
        let shifted = days + 719_468;
        let era = shifted.div_euclid(146_097);
        let day_of_era = shifted.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let month_index = (5 * day_of_year + 2) / 153;
        let month = if month_index < 10 {
            month_index + 3
        } else {
            month_index - 9
        };
        LocalDateTime {
            year: (year_of_era + era * 400 + i64::from(month <= 2)) as u16,
            month: month as u8,
            day: (day_of_year - (153 * month_index + 2) / 5 + 1) as u8,
            hour: (seconds / 3_600) as u8,
            minute: (seconds / 60 % 60) as u8,
            second: (seconds % 60) as u8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::civil_from_unix;
    use super::*;

    fn at(unix: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(unix)
    }

    #[test]
    fn civil_dates_round_trip() {
        for unix in [0, 951_782_400, 1_709_164_799, 1_798_142_400, 4_102_444_800] {
            let c = civil_from_unix(unix);
            let seconds =
                i64::from(c.hour) * 3_600 + i64::from(c.minute) * 60 + i64::from(c.second);
            assert_eq!(
                unix_from_civil(c.year.into(), c.month.into(), c.day.into(), seconds),
                Some(unix)
            );
        }
        assert_eq!(
            civil_from_unix(1_798_142_400).to_string(),
            "2026-12-24 20:00:00"
        );
    }

    #[test]
    fn parses_http_dates() {
        assert_eq!(
            parse_http_date("Thu, 01 Jan 1970 00:00:37 GMT"),
            Some(at(37))
        );
        assert_eq!(
            parse_http_date(" Thu, 24 Dec 2026 20:00:00 GMT "),
            Some(at(1_798_142_400))
        );
        for invalid in [
            "",
            "30",
            "Thu, 32 Jan 1970 00:00:37 GMT",
            "Thu, 01 Jan 1970 00:00:37 CET",
        ] {
            assert_eq!(parse_http_date(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn parses_rfc3339_with_fractions_and_offsets() {
        assert_eq!(
            parse_rfc3339("2026-12-24T20:00:00Z"),
            Some(at(1_798_142_400))
        );
        assert_eq!(
            parse_rfc3339("2026-12-24T21:00:00.250+01:00"),
            Some(at(1_798_142_400) + Duration::from_millis(250))
        );
        for invalid in [
            "2026-12-24",
            "2026-02-29T00:00:00Z",
            "2026-12-24T25:00:00Z",
            "2026-12-24T20:00:00",
            "2026-12-24T20:00:00Zjunk",
            "2026-12-24T20:00:00.Z",
        ] {
            assert_eq!(parse_rfc3339(invalid), None, "{invalid}");
        }
    }
}

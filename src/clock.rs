//! The time as text.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::sys;

/// The time as 2026-12-23T01:02:03Z.
pub fn utc(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let (days, seconds) = (since.as_secs() / 86_400, since.as_secs() % 86_400);
    // From days to a date, with years that start in March: then the odd day of a
    // leap year is the last one.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    let mut out = String::new();
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let _ = write!(
        out,
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    );
    out
}

/// A time such as 2026-12-23T01:02:03.5Z or with +01:00, as the clock of the user shows it, to
/// the minute. `None` if it is something else.
pub fn local(time: &str) -> Option<String> {
    let number = |from: usize, to: usize| {
        let digits = time.get(from..to)?;
        let is_number = digits.bytes().all(|b| b.is_ascii_digit());
        is_number.then(|| digits.parse::<i64>().ok())?
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let is_real = (1970..=9998).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second < 61;
    let zone = time.get(19..)?;
    let zone = zone.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let ahead = match zone {
        "Z" | "z" => 0,
        _ => {
            let (hours, minutes) = zone.get(1..)?.split_once(':')?;
            let ahead = hours.parse::<u8>().ok()?;
            let ahead = i64::from(ahead) * 3600 + i64::from(minutes.parse::<u8>().ok()?) * 60;
            match zone.get(..1)? {
                "+" => ahead,
                "-" => -ahead,
                _ => return None,
            }
        }
    };
    // The other way round than in `utc`.
    let (year, month) = match month {
        1 | 2 => (year - 1, month + 9),
        _ => (year, month - 3),
    };
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let days = year * 365 + year / 4 - year / 100 + year / 400 + day_of_year - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - ahead;
    let seconds = u64::try_from(seconds + sys::utc_offset(seconds)).ok()?;
    let mut text = utc(UNIX_EPOCH + Duration::from_secs(seconds)).replace('T', " ");
    text.truncate(16);
    is_real.then_some(text)
}

/// The day as the user has it, as 2026-12-23.
pub fn today() -> String {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    let seconds = since.unwrap_or(Duration::ZERO).as_secs();
    let offset = sys::utc_offset(seconds.cast_signed());
    let local = seconds.saturating_add_signed(offset);
    let mut day = utc(UNIX_EPOCH + Duration::from_secs(local));
    day.truncate(day.find('T').unwrap_or(day.len()));
    day
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_day_of_the_user() {
        let date = std::process::Command::new("date").arg("+%Y-%m-%d").output();
        let expected = String::from_utf8(date.unwrap().stdout).unwrap();
        // Unless it is midnight right now.
        assert!([today(), today()].contains(&expected.trim().to_string()));
    }

    #[test]
    fn dates() {
        // Compared with `date -u -r`.
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_399, "2000-02-28T23:59:59Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (951_868_800, "2000-03-01T00:00:00Z"),
            (1_797_986_912, "2026-12-23T00:48:32Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(utc(UNIX_EPOCH + Duration::from_secs(seconds)), expected);
            let now = seconds.saturating_add_signed(sys::utc_offset(seconds.cast_signed()));
            let now = utc(UNIX_EPOCH + Duration::from_secs(now)).replace('T', " ");
            if seconds > 0 {
                assert_eq!(local(expected).as_deref(), now.get(..16));
            }
        }
        let same = local("2026-03-01T00:30:00Z").unwrap();
        assert_eq!(local("2026-03-01T02:00:00.123+01:30").unwrap(), same);
        assert_eq!(local("2026-02-28T22:30:59-02:00").unwrap(), same);
        for text in [
            "",
            "yesterday",
            "2026-13-01T00:00:00Z",
            "2026-03-01T00:30:00",
            "2026-03-01T00:30:00 +",
        ] {
            assert_eq!(local(text), None, "{text}");
        }
    }
}

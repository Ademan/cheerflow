//! The page's clock (`cheerflow-spa.md` §3.5): the viewer's clock corrected
//! by its offset from the page host's HTTP `Date` header, since relays
//! reject ephemeral events dated more than about a minute off.

use nostr::types::Timestamp;

/// The viewer's clock, corrected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    /// Seconds to add to the viewer's clock.
    pub offset: i64,
}

impl Clock {
    /// The offset between `date`, a `Date` header received at local time
    /// `local` (seconds), and the local clock. An unreadable header gives
    /// no correction.
    pub fn from_date_header(date: &str, local: u64) -> Clock {
        let offset = parse_http_date(date).map_or(0, |server| server as i64 - local as i64);
        Clock { offset }
    }

    /// The corrected time, given the local time in seconds.
    pub fn now(self, local: u64) -> Timestamp {
        Timestamp::from_secs(local.saturating_add_signed(self.offset))
    }

    /// The corrected time now. In the browser, the page supplies
    /// rust-nostr's clock.
    pub fn current(self) -> Timestamp {
        self.now(Timestamp::now().as_secs())
    }
}

/// Seconds since the epoch of an HTTP date in its preferred format
/// (RFC 9110 IMF-fixdate), e.g. `Sun, 06 Nov 1994 08:49:37 GMT`. Servers
/// must send that format, so the obsolete ones aren't read.
pub fn parse_http_date(text: &str) -> Option<u64> {
    let (_weekday, rest) = text.trim().split_once(", ")?;
    let mut parts = rest.split(' ');
    let day: u64 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: u64 = parts.next()?.parse().ok()?;
    let mut time = parts.next()?.split(':').map(|n| n.parse::<u64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    if parts.next()? != "GMT" || parts.next().is_some() || time.next().is_some() {
        return None;
    }
    if !(1970..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Days from 1970-01-01 to a date in the proleptic Gregorian calendar
/// (Howard Hinnant's `days_from_civil`), for years from 1970.
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_imf_fixdates() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Wed, 11 Nov 2026 12:00:00 GMT"),
            Some(1_794_398_400)
        );
        assert_eq!(
            parse_http_date("Thu, 29 Feb 2024 23:59:59 GMT"),
            Some(1_709_251_199)
        );
    }

    #[test]
    fn refuses_other_formats() {
        for text in [
            "",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "Sun, 06 Nov 1994 08:49 GMT",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:00:00 GMT",
        ] {
            assert_eq!(parse_http_date(text), None, "{text}");
        }
    }

    #[test]
    fn corrects_the_local_clock() {
        let clock = Clock::from_date_header("Thu, 01 Jan 1970 00:01:40 GMT", 160);
        assert_eq!(clock.offset, -60);
        assert_eq!(clock.now(1_000), Timestamp::from_secs(940));
        assert_eq!(Clock::from_date_header("garbage", 160).offset, 0);
    }
}

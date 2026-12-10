//! The hub's clock, in one place.
//!
//! Two kinds of time meet here and they are not interchangeable. A *stamp* --
//! `last_seen`, a session's expiry, the second a probe answered -- is an instant,
//! and every one of them is stored as whole seconds since the epoch. A *date* --
//! a traffic boundary, the day a plan expires, the day a digest went out -- is a
//! calendar date in the operator's own time zone, because that is the day a
//! person typed into the panel and the day the panel shows back. `jiff` names the
//! first a [`Timestamp`] and the second a [`Date`]; the hub's own clock, which is
//! both at once, is a [`ZonedDateTime`].
//!
//! The time zone is the system's, so `TZ` and `/etc/localtime` decide, exactly as
//! they did under chrono. Nothing here bundles a database (see `Cargo.toml`): a
//! hub in a container that ships none reads UTC, the fallback jiff's own
//! documentation names for callers that would rather not carry `Etc/Unknown`
//! -- see [zone].
//!
//! Every `now` in the hub goes through this module. That is not tidiness: a
//! date is only answerable against the hub's clock, and a page or a test asking
//! the question twice through two layers would answer twice.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

/// Seconds since the epoch: the form every stamp is stored and sent in.
pub fn stamp() -> i64 {
    Timestamp::now().as_second()
}

/// Milliseconds since the epoch: the snapshot cache's age, and the probe results
/// that share a second.
pub fn millis() -> i64 {
    Timestamp::now().as_millisecond()
}

/// The operator's time zone, or UTC where the system names none.
///
/// `ZonedDateTime::now()` answers `Etc/Unknown` in that case. That zone is still
/// a clock -- every civil field it yields is UTC's, so the hour a digest is due
/// at, today's date and the traffic boundaries all arrive -- but its name is a
/// marker for "nobody set one" rather than a zone an operator would recognise,
/// and jiff's own documentation recommends `try_system().unwrap_or(TimeZone::UTC)`
/// for a caller that would rather not spread it around. chrono fell back to UTC
/// here as well, and a container without tzdata is exactly the deployment that
/// hits this, so UTC is what this keeps.
///
/// Read per call rather than cached, so a `TZ` changed under a running hub is
/// picked up the way it was before. Where `/etc/localtime` is a symlink into the
/// time zone database that costs a cached lookup; where it is a copy, as some
/// container images ship it, jiff rereads the file every time -- the price of
/// that freshness, and small against the work one report does.
pub(crate) fn zone() -> TimeZone {
    TimeZone::try_system().unwrap_or(TimeZone::UTC)
}

/// The hub's own clock, in the operator's time zone.
pub fn now() -> ZonedDateTime {
    Timestamp::now().to_zoned_datetime(zone())
}

/// That clock's calendar date: what "today" means to a person reading the panel.
pub fn today() -> Date {
    now().date()
}

/// The instant `ts` names, on the hub's clock. `None` for a stamp that is not a
/// real second count, which is how a corrupt row is drawn as nothing rather than
/// as 1970.
pub fn at(ts: i64) -> Option<ZonedDateTime> {
    Timestamp::from_second(ts).ok().map(|t| t.to_zoned_datetime(zone()))
}

/// Whole days from `from` to `to`: negative when `to` is already past. Calendar
/// days, not elapsed hours -- both sides are dates, and a plan expiring tomorrow
/// is one day away whatever the hour.
pub fn days_between(from: Date, to: Date) -> i64 {
    from.duration_until(to).as_hours() / 24
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_reads_back_as_the_instant_it_was() {
        let ts = stamp();
        let at = at(ts).expect("a second count from the system clock is a real instant");
        assert_eq!(at.timestamp().as_second(), ts);
    }

    #[test]
    fn days_between_counts_calendar_days_both_ways() {
        let jan = Date::new(2026, 1, 31).unwrap();
        let feb = Date::new(2026, 2, 1).unwrap();
        assert_eq!(days_between(jan, feb), 1);
        assert_eq!(days_between(feb, jan), -1);
        assert_eq!(days_between(jan, jan), 0);
        // Across a leap day, and across a year: 2026 is not one, 2024 was.
        assert_eq!(days_between(Date::new(2024, 2, 28).unwrap(), Date::new(2024, 3, 1).unwrap()), 2);
        assert_eq!(days_between(Date::new(2025, 12, 31).unwrap(), Date::new(2026, 1, 1).unwrap()), 1);
    }

    #[test]
    fn a_stamp_that_is_not_a_second_is_not_drawn() {
        assert!(at(i64::MIN).is_none());
    }

    #[test]
    fn the_clock_renders_the_offset_with_its_colon() {
        // `%:z` is an extension to strftime rather than plain POSIX, and jiff's
        // formatter stops quietly at a directive it does not know -- it does not
        // fail -- so the shape of the line is what proves it was understood. This
        // is the line every notification carries.
        let line = at(1_700_000_000).unwrap().strftime("%m-%d %H:%M %:z").to_string();
        assert_eq!(line.len(), 18, "{line}");
        assert!(matches!(line.as_bytes()[12], b'+' | b'-'), "{line}");
        assert_eq!(line.as_bytes()[15], b':', "{line} is not an offset with a colon");
    }
}

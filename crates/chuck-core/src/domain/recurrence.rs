//! Repeating reminders: the next time one is due, in the user's own time zone.
//!
//! "Daily at 8am" means 8am on the wall clock, so it stays at 8am across a daylight-saving change. The page used to work
//! this out in the browser; the server needs the same rule to advance a reminder when nobody has the page open. The zone
//! is a name like "Europe/London", which the page reports when the user turns alerts on.

use chrono::{DateTime, Datelike, Duration, LocalResult, Months, NaiveDateTime, TimeZone, Weekday};
use chrono_tz::Tz;

pub use chrono_tz::UTC;

/// Parses an IANA zone name. None for anything else (callers fall back to UTC).
pub fn zone(name: &str) -> Option<Tz> {
    name.parse().ok()
}

fn at_wall_time(tz: Tz, local: NaiveDateTime) -> Option<DateTime<Tz>> {
    match tz.from_local_datetime(&local) {
        LocalResult::Single(t) => Some(t),
        LocalResult::Ambiguous(first, _) => Some(first), // the clocks went back: take the first occurrence
        // The clocks went forward over this time: use the same wall time an hour later, which exists.
        LocalResult::None => tz.from_local_datetime(&(local + Duration::hours(1))).earliest(),
    }
}

fn step(local: NaiveDateTime, repeat: &str) -> Option<NaiveDateTime> {
    match repeat {
        "daily" => Some(local + Duration::days(1)),
        "weekdays" => {
            let mut d = local + Duration::days(1);
            while matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
                d += Duration::days(1);
            }
            Some(d)
        }
        "weekly" => Some(local + Duration::days(7)),
        // A day that does not exist next month (the 31st) becomes that month's last day.
        "monthly" => local.checked_add_months(Months::new(1)),
        _ => None,
    }
}

/// The first occurrence of a repeating reminder that is after `now`, starting from `at` (all unix seconds). A reminder
/// that does not repeat, or has an unknown repeat, comes back unchanged.
pub fn next_occurrence(at: i64, repeat: &str, now: i64, tz: Tz) -> i64 {
    let Some(start) = DateTime::from_timestamp(at, 0).map(|t| t.with_timezone(&tz)) else { return at };
    let mut local = start.naive_local();
    let mut cur = at;
    // 4000 steps is more than ten years of daily reminders; a reminder that far behind is moved to the first
    // occurrence after now by the loop in the common case and never reaches the cap.
    for _ in 0..4000 {
        if cur > now {
            break;
        }
        let Some(n) = step(local, repeat) else { return at };
        local = n;
        match at_wall_time(tz, local) {
            Some(t) => cur = t.timestamp(),
            None => return at,
        }
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn ts(tz: Tz, y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        tz.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap().timestamp()
    }

    #[test]
    fn already_in_the_future_is_unchanged() {
        let t = ts(chrono_tz::UTC, 2030, 1, 1, 8, 0);
        assert_eq!(next_occurrence(t, "daily", t - 10, chrono_tz::UTC), t);
    }

    #[test]
    fn unknown_or_empty_repeat_is_unchanged() {
        assert_eq!(next_occurrence(100, "", 1_000_000, chrono_tz::UTC), 100);
        assert_eq!(next_occurrence(100, "hourly", 1_000_000, chrono_tz::UTC), 100);
    }

    #[test]
    fn daily_skips_to_the_first_future_time_of_day() {
        let tz = chrono_tz::UTC;
        let at = ts(tz, 2026, 3, 1, 8, 0);
        let now = ts(tz, 2026, 3, 5, 9, 0);
        assert_eq!(next_occurrence(at, "daily", now, tz), ts(tz, 2026, 3, 6, 8, 0));
        // due exactly now counts as passed
        assert_eq!(next_occurrence(at, "daily", ts(tz, 2026, 3, 5, 8, 0), tz), ts(tz, 2026, 3, 6, 8, 0));
    }

    #[test]
    fn weekdays_skip_the_weekend() {
        let tz = chrono_tz::UTC;
        let friday = ts(tz, 2026, 3, 6, 8, 0);
        assert_eq!(Utc.timestamp_opt(friday, 0).unwrap().weekday(), Weekday::Fri);
        assert_eq!(next_occurrence(friday, "weekdays", friday, tz), ts(tz, 2026, 3, 9, 8, 0));
    }

    #[test]
    fn weekly_and_monthly() {
        let tz = chrono_tz::UTC;
        let at = ts(tz, 2026, 1, 31, 8, 0);
        assert_eq!(next_occurrence(at, "weekly", at, tz), ts(tz, 2026, 2, 7, 8, 0));
        assert_eq!(next_occurrence(at, "monthly", at, tz), ts(tz, 2026, 2, 28, 8, 0), "the 31st becomes the last day of February");
    }

    #[test]
    fn wall_clock_time_holds_across_daylight_saving() {
        let tz: Tz = "Europe/London".parse().unwrap();
        // 8am on the Saturday before the clocks go forward (29 March 2026) is 08:00 UTC; the next day's 8am is 07:00 UTC
        let before = ts(tz, 2026, 3, 28, 8, 0);
        let next = next_occurrence(before, "daily", before, tz);
        assert_eq!(next, ts(tz, 2026, 3, 29, 8, 0));
        assert_eq!(next - before, 23 * 3600);
    }

    #[test]
    fn a_time_inside_the_spring_gap_moves_to_a_real_time() {
        let tz: Tz = "America/New_York".parse().unwrap();
        // 2:30am does not exist on 8 March 2026
        let at = ts(tz, 2026, 3, 7, 2, 30);
        let n = next_occurrence(at, "daily", at, tz);
        assert!(n > at && n - at <= 25 * 3600 && n - at >= 23 * 3600, "{}", n - at);
    }

    #[test]
    fn zone_names() {
        assert!(zone("Europe/London").is_some());
        assert!(zone("Mars/Olympus").is_none());
        assert!(zone("").is_none());
    }
}

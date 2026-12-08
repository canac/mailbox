use jiff::Timestamp;
use std::cmp::max;

const MINUTE: i64 = 60;
const HOUR: i64 = MINUTE * 60;
const DAY: i64 = HOUR * 24;
const WEEK: i64 = DAY * 7;
const MONTH: i64 = DAY * 30;
const YEAR: i64 = DAY * 365;

/// Describe `time` relative to `now` in rough English, like "5 minutes ago" or "in a day".
pub fn humanize_relative(time: Timestamp, now: Timestamp) -> String {
    let seconds = time.as_second() - now.as_second();
    let text = match seconds.abs() {
        n if n > 547 * DAY => format!("{} years", max(n / YEAR, 2)),
        n if n > 345 * DAY => "a year".into(),
        n if n > 45 * DAY => format!("{} months", max(n / MONTH, 2)),
        n if n > 29 * DAY => "a month".into(),
        n if n > 10 * DAY + 12 * HOUR => format!("{} weeks", max(n / WEEK, 2)),
        n if n > 6 * DAY + 12 * HOUR => "a week".into(),
        n if n > 36 * HOUR => format!("{} days", max(n / DAY, 2)),
        n if n > 22 * HOUR => "a day".into(),
        n if n > 90 * MINUTE => format!("{} hours", max(n / HOUR, 2)),
        n if n > 45 * MINUTE => "an hour".into(),
        n if n > 90 => format!("{} minutes", max(n / MINUTE, 2)),
        n if n > 45 => "a minute".into(),
        n if n > 10 => format!("{n} seconds"),
        _ => return "now".into(),
    };
    if seconds > 0 {
        format!("in {text}")
    } else {
        format!("{text} ago")
    }
}

/// Describe `time` relative to the current time.
pub fn humanize(time: Timestamp) -> String {
    humanize_relative(time, Timestamp::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(offset: i64) -> String {
        let now = Timestamp::from_second(1_640_995_200).unwrap();
        humanize_relative(
            Timestamp::from_second(now.as_second() + offset).unwrap(),
            now,
        )
    }

    #[test]
    fn test_now() {
        assert_eq!(at(0), "now");
        assert_eq!(at(-10), "now");
        assert_eq!(at(10), "now");
    }

    #[test]
    fn test_past() {
        assert_eq!(at(-30), "30 seconds ago");
        assert_eq!(at(-60), "a minute ago");
        assert_eq!(at(-5 * MINUTE), "5 minutes ago");
        assert_eq!(at(-HOUR), "an hour ago");
        assert_eq!(at(-3 * HOUR), "3 hours ago");
        assert_eq!(at(-DAY), "a day ago");
        assert_eq!(at(-3 * DAY), "3 days ago");
        assert_eq!(at(-WEEK), "a week ago");
        assert_eq!(at(-3 * WEEK), "3 weeks ago");
        assert_eq!(at(-MONTH), "a month ago");
        assert_eq!(at(-3 * MONTH), "3 months ago");
        assert_eq!(at(-YEAR), "a year ago");
        assert_eq!(at(-3 * YEAR), "3 years ago");
    }

    #[test]
    fn test_future() {
        assert_eq!(at(5 * MINUTE), "in 5 minutes");
        assert_eq!(at(DAY), "in a day");
    }
}

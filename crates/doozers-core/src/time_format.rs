//! How a user wants dates and times of day shown: the formats a user picks on the Account page,
//! and an admin on the user's page. Each is an enum with a stable stored name, which is what
//! `users.date_format` and `users.time_format` hold. A user with none set, or with a name this
//! version doesn't know, gets the default.
//!
//! [`TimeStyle`] writes a time the way one user wants it. Design:
//! `Docs/technical/web-channel.md#times`.

use std::fmt;

use doozers_types::Timestamp;
use jiff::tz::TimeZone;

/// How a date is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DateFormat {
    /// `yyyy-mm-dd`: 2026-11-24.
    Iso,
    /// `d mmm yy`: 24 Nov 26. The default.
    #[default]
    DayMonthName,
    /// `mm/dd/yyyy`: 11/24/2026.
    MonthFirst,
    /// `dd/mm/yyyy`: 24/11/2026.
    DayFirst,
}

impl DateFormat {
    /// Every format, in the order the forms list them.
    pub const ALL: [Self; 4] = [
        Self::Iso,
        Self::DayMonthName,
        Self::MonthFirst,
        Self::DayFirst,
    ];

    /// The stored name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Iso => "yyyy-mm-dd",
            Self::DayMonthName => "d mmm yy",
            Self::MonthFirst => "mm/dd/yyyy",
            Self::DayFirst => "dd/mm/yyyy",
        }
    }

    /// The format a stored name stands for, or `None` if it isn't one.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.as_str() == name)
    }

    /// The format of a stored value: the default for `None` and for a name that isn't known.
    pub fn from_stored(name: Option<&str>) -> Self {
        name.and_then(Self::parse).unwrap_or_default()
    }

    /// The same date, 24 November 2026, written in this format, for the form's option text.
    pub const fn example(self) -> &'static str {
        match self {
            Self::Iso => "2026-11-24",
            Self::DayMonthName => "24 Nov 26",
            Self::MonthFirst => "11/24/2026",
            Self::DayFirst => "24/11/2026",
        }
    }
}

impl fmt::Display for DateFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How a time of day is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeFormat {
    /// `HH:mm`: 24-hour, 21:05.
    TwentyFourHour,
    /// `h:mm aa`: 12-hour with no leading zero and am or pm, 9:05 pm. The default.
    #[default]
    TwelveHour,
}

impl TimeFormat {
    /// Every format, in the order the forms list them.
    pub const ALL: [Self; 2] = [Self::TwentyFourHour, Self::TwelveHour];

    /// The stored name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TwentyFourHour => "HH:mm",
            Self::TwelveHour => "h:mm aa",
        }
    }

    /// The format a stored name stands for, or `None` if it isn't one.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.as_str() == name)
    }

    /// The format of a stored value: the default for `None` and for a name that isn't known.
    pub fn from_stored(name: Option<&str>) -> Self {
        name.and_then(Self::parse).unwrap_or_default()
    }

    /// The same time, 9:05 in the evening, written in this format, for the form's option text.
    pub const fn example(self) -> &'static str {
        match self {
            Self::TwentyFourHour => "21:05",
            Self::TwelveHour => "9:05 pm",
        }
    }
}

impl fmt::Display for TimeFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The three-letter English names of the months, for [`DateFormat::DayMonthName`].
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

const MINUTE_MS: i64 = 60 * 1000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// A time this close to now, before or after, is shown relative to it.
const RELATIVE_WINDOW_MS: i64 = 24 * HOUR_MS;

/// The names of the zones that are UTC itself, which [`TimeStyle::tooltip`] writes as `UTC`
/// instead of `+00:00`.
const UTC_NAMES: [&str; 8] = [
    "UTC",
    "Etc/UTC",
    "Etc/UCT",
    "UCT",
    "Zulu",
    "Etc/Zulu",
    "Universal",
    "Etc/Universal",
];

/// How times are written for one user: their time zone and their date and time formats. Seconds
/// never show except in [`tooltip`](Self::tooltip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeStyle {
    zone: TimeZone,
    date: DateFormat,
    time: TimeFormat,
}

impl TimeStyle {
    /// A style that writes times in `zone` with the given formats.
    pub fn new(zone: TimeZone, date: DateFormat, time: TimeFormat) -> Self {
        Self { zone, date, time }
    }

    /// `at` as a date and a time of day in the style's zone and formats: `24 Nov 26 9:05 pm`.
    pub fn absolute(&self, at: Timestamp) -> String {
        let zoned = at.to_zoned(self.zone.clone());
        let (year, month, day) = (zoned.year(), zoned.month(), zoned.day());
        let date = match self.date {
            DateFormat::Iso => format!("{year:04}-{month:02}-{day:02}"),
            DateFormat::DayMonthName => format!(
                "{day} {} {:02}",
                MONTHS[usize::from(month.unsigned_abs()) - 1],
                year.rem_euclid(100)
            ),
            DateFormat::MonthFirst => format!("{month:02}/{day:02}/{year:04}"),
            DateFormat::DayFirst => format!("{day:02}/{month:02}/{year:04}"),
        };
        let (hour, minute) = (zoned.hour(), zoned.minute());
        let time = match self.time {
            TimeFormat::TwentyFourHour => format!("{hour:02}:{minute:02}"),
            TimeFormat::TwelveHour => format!(
                "{}:{minute:02} {}",
                match hour % 12 {
                    0 => 12,
                    h => h,
                },
                if hour < 12 { "am" } else { "pm" }
            ),
        };
        format!("{date} {time}")
    }

    /// How `at` reads relative to `now` while it is less than 24 hours away, before or after:
    /// `just now`, `5 minutes ago`, `1 hour ago`, `in 2 hours`. `None` for a time further away,
    /// which reads as [`absolute`](Self::absolute). Whole minutes and hours count, rounded down.
    /// `assets/relative-time.js` does the same sum and must say the same words.
    pub fn relative(at: Timestamp, now: Timestamp) -> Option<String> {
        let delta = at.as_millisecond() - now.as_millisecond();
        let span = delta.abs();
        if span >= RELATIVE_WINDOW_MS {
            return None;
        }
        let ahead = delta > 0;
        if span < MINUTE_MS {
            return Some(if ahead {
                "in less than a minute".to_owned()
            } else {
                "just now".to_owned()
            });
        }
        let (count, unit) = if span < HOUR_MS {
            (span / MINUTE_MS, "minute")
        } else {
            (span / HOUR_MS, "hour")
        };
        let plural = if count == 1 { "" } else { "s" };
        Some(if ahead {
            format!("in {count} {unit}{plural}")
        } else {
            format!("{count} {unit}{plural} ago")
        })
    }

    /// What the page shows for `at` at `now`: [`relative`](Self::relative) if it is recent,
    /// otherwise [`absolute`](Self::absolute).
    pub fn label(&self, at: Timestamp, now: Timestamp) -> String {
        Self::relative(at, now).unwrap_or_else(|| self.absolute(at))
    }

    /// The exact time for the tooltip: `2026-11-24 05:05:09 -07:00`, always 24-hour with seconds
    /// and the zone's offset at that time, or `UTC` for a zone that is UTC itself.
    pub fn tooltip(&self, at: Timestamp) -> String {
        let zoned = at.to_zoned(self.zone.clone());
        let zone = if self
            .zone
            .iana_name()
            .is_some_and(|name| UTC_NAMES.contains(&name))
        {
            "UTC".to_owned()
        } else {
            let seconds = zoned.offset().seconds();
            let sign = if seconds < 0 { '-' } else { '+' };
            let minutes = seconds.abs() / 60;
            format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
        };
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {zone}",
            zoned.year(),
            zoned.month(),
            zoned.day(),
            zoned.hour(),
            zoned.minute(),
            zoned.second()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_names_are_stable_and_round_trip() {
        let dates: Vec<_> = DateFormat::ALL.iter().map(|f| f.as_str()).collect();
        assert_eq!(
            dates,
            ["yyyy-mm-dd", "d mmm yy", "mm/dd/yyyy", "dd/mm/yyyy"]
        );
        let times: Vec<_> = TimeFormat::ALL.iter().map(|f| f.as_str()).collect();
        assert_eq!(times, ["HH:mm", "h:mm aa"]);
        for format in DateFormat::ALL {
            assert_eq!(DateFormat::parse(format.as_str()), Some(format));
        }
        for format in TimeFormat::ALL {
            assert_eq!(TimeFormat::parse(format.as_str()), Some(format));
        }
    }

    #[test]
    fn nothing_stored_and_unknown_names_are_the_defaults() {
        assert_eq!(DateFormat::default(), DateFormat::DayMonthName);
        assert_eq!(TimeFormat::default(), TimeFormat::TwelveHour);
        for stored in [None, Some("DD.MM.YYYY"), Some(""), Some("HH:mm")] {
            assert_eq!(DateFormat::from_stored(stored), DateFormat::DayMonthName);
        }
        for stored in [None, Some("H:mm"), Some(""), Some("yyyy-mm-dd")] {
            assert_eq!(TimeFormat::from_stored(stored), TimeFormat::TwelveHour);
        }
        assert_eq!(
            DateFormat::from_stored(Some("dd/mm/yyyy")),
            DateFormat::DayFirst
        );
        assert_eq!(
            TimeFormat::from_stored(Some("HH:mm")),
            TimeFormat::TwentyFourHour
        );
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn style(zone: &str, date: DateFormat, time: TimeFormat) -> TimeStyle {
        TimeStyle::new(TimeZone::get(zone).unwrap(), date, time)
    }

    #[test]
    fn every_date_format_writes_the_same_day_as_its_example() {
        // 2026-11-24 21:05:09 UTC.
        let when = at("2026-11-24T21:05:09Z");
        for format in DateFormat::ALL {
            let style = style("UTC", format, TimeFormat::TwentyFourHour);
            assert_eq!(
                style.absolute(when),
                format!("{} 21:05", format.example()),
                "{format}"
            );
        }
    }

    #[test]
    fn every_time_format_writes_the_same_time_as_its_example() {
        let when = at("2026-11-24T21:05:09Z");
        for format in TimeFormat::ALL {
            let style = style("UTC", DateFormat::Iso, format);
            assert_eq!(
                style.absolute(when),
                format!("2026-11-24 {}", format.example()),
                "{format}"
            );
        }
    }

    #[test]
    fn a_date_pads_the_parts_that_the_format_pads_and_no_others() {
        let when = at("2026-01-05T08:07:00Z");
        let words = |date| style("UTC", date, TimeFormat::TwentyFourHour).absolute(when);
        assert_eq!(words(DateFormat::Iso), "2026-01-05 08:07");
        assert_eq!(words(DateFormat::DayMonthName), "5 Jan 26 08:07");
        assert_eq!(words(DateFormat::MonthFirst), "01/05/2026 08:07");
        assert_eq!(words(DateFormat::DayFirst), "05/01/2026 08:07");
        // The year of the 2000s keeps its leading zero in two digits.
        let early = at("2005-12-31T23:59:00Z");
        assert_eq!(
            style("UTC", DateFormat::DayMonthName, TimeFormat::TwentyFourHour).absolute(early),
            "31 Dec 05 23:59"
        );
    }

    #[test]
    fn the_twelve_hour_clock_has_no_hour_zero_and_flips_at_noon() {
        let twelve =
            |text: &str| style("UTC", DateFormat::Iso, TimeFormat::TwelveHour).absolute(at(text));
        assert_eq!(twelve("2026-11-24T00:00:00Z"), "2026-11-24 12:00 am");
        assert_eq!(twelve("2026-11-24T00:59:00Z"), "2026-11-24 12:59 am");
        assert_eq!(twelve("2026-11-24T01:05:00Z"), "2026-11-24 1:05 am");
        assert_eq!(twelve("2026-11-24T09:05:00Z"), "2026-11-24 9:05 am");
        assert_eq!(twelve("2026-11-24T11:59:00Z"), "2026-11-24 11:59 am");
        assert_eq!(twelve("2026-11-24T12:00:00Z"), "2026-11-24 12:00 pm");
        assert_eq!(twelve("2026-11-24T12:30:00Z"), "2026-11-24 12:30 pm");
        assert_eq!(twelve("2026-11-24T13:00:00Z"), "2026-11-24 1:00 pm");
        assert_eq!(twelve("2026-11-24T23:59:00Z"), "2026-11-24 11:59 pm");
        let twenty_four = style("UTC", DateFormat::Iso, TimeFormat::TwentyFourHour);
        assert_eq!(
            twenty_four.absolute(at("2026-11-24T00:00:00Z")),
            "2026-11-24 00:00"
        );
        assert_eq!(
            twenty_four.absolute(at("2026-11-24T12:00:00Z")),
            "2026-11-24 12:00"
        );
    }

    #[test]
    fn seconds_never_show_in_the_label() {
        let style = style("UTC", DateFormat::Iso, TimeFormat::TwentyFourHour);
        assert_eq!(
            style.absolute(at("2026-11-24T21:05:59.999Z")),
            "2026-11-24 21:05"
        );
    }

    #[test]
    fn the_absolute_time_is_in_the_users_zone_and_follows_daylight_saving() {
        let la = style(
            "America/Los_Angeles",
            DateFormat::Iso,
            TimeFormat::TwentyFourHour,
        );
        // Standard time (UTC-8) and daylight time (UTC-7), either side of the spring change.
        assert_eq!(la.absolute(at("2026-03-08T09:59:00Z")), "2026-03-08 01:59");
        assert_eq!(la.absolute(at("2026-03-08T10:00:00Z")), "2026-03-08 03:00");
        // The date changes with the zone: 02:30 UTC is still the day before in Los Angeles.
        assert_eq!(la.absolute(at("2026-11-24T02:30:00Z")), "2026-11-23 18:30");
        let tokyo = style("Asia/Tokyo", DateFormat::Iso, TimeFormat::TwelveHour);
        assert_eq!(
            tokyo.absolute(at("2026-11-24T20:30:00Z")),
            "2026-11-25 5:30 am"
        );
    }

    #[test]
    fn a_relative_time_counts_whole_minutes_and_hours_inside_24_hours() {
        let now = at("2026-11-24T12:00:00Z");
        let before = |seconds: i64| {
            TimeStyle::relative(
                Timestamp::from_second(now.as_second() - seconds).unwrap(),
                now,
            )
        };
        let after = |seconds: i64| {
            TimeStyle::relative(
                Timestamp::from_second(now.as_second() + seconds).unwrap(),
                now,
            )
        };
        assert_eq!(before(0).as_deref(), Some("just now"));
        assert_eq!(before(59).as_deref(), Some("just now"));
        assert_eq!(before(60).as_deref(), Some("1 minute ago"));
        assert_eq!(before(119).as_deref(), Some("1 minute ago"));
        assert_eq!(before(120).as_deref(), Some("2 minutes ago"));
        assert_eq!(before(59 * 60 + 59).as_deref(), Some("59 minutes ago"));
        assert_eq!(before(60 * 60).as_deref(), Some("1 hour ago"));
        assert_eq!(before(2 * 60 * 60 - 1).as_deref(), Some("1 hour ago"));
        assert_eq!(before(2 * 60 * 60).as_deref(), Some("2 hours ago"));
        assert_eq!(
            before(23 * 60 * 60 + 59 * 60).as_deref(),
            Some("23 hours ago")
        );
        assert_eq!(before(24 * 60 * 60 - 1).as_deref(), Some("23 hours ago"));
        assert_eq!(before(24 * 60 * 60), None);
        assert_eq!(before(3 * 24 * 60 * 60), None);

        assert_eq!(after(1).as_deref(), Some("in less than a minute"));
        assert_eq!(after(59).as_deref(), Some("in less than a minute"));
        assert_eq!(after(60).as_deref(), Some("in 1 minute"));
        assert_eq!(after(5 * 60).as_deref(), Some("in 5 minutes"));
        assert_eq!(after(60 * 60).as_deref(), Some("in 1 hour"));
        assert_eq!(after(3 * 60 * 60 + 5 * 60).as_deref(), Some("in 3 hours"));
        assert_eq!(after(24 * 60 * 60 - 1).as_deref(), Some("in 23 hours"));
        assert_eq!(after(24 * 60 * 60), None);
    }

    #[test]
    fn the_label_is_relative_when_recent_and_absolute_otherwise() {
        let style = style(
            "America/Los_Angeles",
            DateFormat::DayMonthName,
            TimeFormat::TwelveHour,
        );
        let now = at("2026-11-25T05:05:09Z");
        assert_eq!(
            style.label(at("2026-11-25T05:00:09Z"), now),
            "5 minutes ago"
        );
        assert_eq!(style.label(at("2026-11-25T08:05:09Z"), now), "in 3 hours");
        assert_eq!(
            style.label(at("2026-11-24T05:05:09Z"), now),
            "23 Nov 26 9:05 pm"
        );
        assert_eq!(
            style.label(at("2026-11-26T05:05:09Z"), now),
            "25 Nov 26 9:05 pm"
        );
    }

    #[test]
    fn the_tooltip_has_seconds_and_the_offset_or_utc() {
        let when = at("2026-11-24T05:05:09Z");
        let tip = |zone: &str| {
            style(zone, DateFormat::DayMonthName, TimeFormat::TwelveHour).tooltip(when)
        };
        // Not affected by the formats: always yyyy-mm-dd HH:mm:ss.
        assert_eq!(tip("UTC"), "2026-11-24 05:05:09 UTC");
        assert_eq!(tip("Etc/UTC"), "2026-11-24 05:05:09 UTC");
        assert_eq!(tip("America/Los_Angeles"), "2026-11-23 21:05:09 -08:00");
        assert_eq!(tip("Asia/Tokyo"), "2026-11-24 14:05:09 +09:00");
        assert_eq!(tip("Asia/Kolkata"), "2026-11-24 10:35:09 +05:30");
        // London is UTC only in winter, and isn't UTC itself.
        assert_eq!(tip("Europe/London"), "2026-11-24 05:05:09 +00:00");
        // The offset is the one in force at that time.
        let summer = at("2026-07-04T19:00:00Z");
        assert_eq!(
            style(
                "America/Los_Angeles",
                DateFormat::Iso,
                TimeFormat::TwentyFourHour
            )
            .tooltip(summer),
            "2026-07-04 12:00:00 -07:00"
        );
    }
}

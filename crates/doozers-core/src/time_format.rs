//! How a user wants dates and times of day shown: the formats a user picks on the Account page,
//! and an admin on the user's page. Each is an enum with a stable stored name, which is what
//! `users.date_format` and `users.time_format` hold. A user with none set, or with a name this
//! version doesn't know, gets the default.
//!
//! Design: `Docs/technical/web-channel.md#account-page`.

use std::fmt;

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
}

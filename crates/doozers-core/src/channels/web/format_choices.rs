//! The date format and time format `<select>`s of the Account page and a user's page. The default
//! is the first-class "empty" choice, as in the agent form's selects: it stores nothing, so a user
//! who never chose follows the default. The text of each option is an example, so nobody has to
//! read `dd/mm/yyyy` to know what it does.

use crate::time_format::{DateFormat, TimeFormat};

/// One `<option>`.
pub(super) struct FormatChoice {
    pub(super) value: &'static str,
    pub(super) label: String,
    pub(super) selected: bool,
}

/// The form value of the date format `format`: empty for the default.
pub(super) fn date_value(format: DateFormat) -> &'static str {
    if format == DateFormat::default() {
        ""
    } else {
        format.as_str()
    }
}

/// The form value of the time format `format`: empty for the default.
pub(super) fn time_value(format: TimeFormat) -> &'static str {
    if format == TimeFormat::default() {
        ""
    } else {
        format.as_str()
    }
}

/// The date format a form value is: the default for empty.
fn date_of(value: &str) -> Option<DateFormat> {
    if value.is_empty() {
        Some(DateFormat::default())
    } else {
        DateFormat::parse(value)
    }
}

/// The time format a form value is: the default for empty.
fn time_of(value: &str) -> Option<TimeFormat> {
    if value.is_empty() {
        Some(TimeFormat::default())
    } else {
        TimeFormat::parse(value)
    }
}

/// The options of the date format select, with the one `value` names selected. A value that names
/// none, from a refused form, selects none.
pub(super) fn date_choices(value: &str) -> Vec<FormatChoice> {
    let chosen = date_of(value);
    DateFormat::ALL
        .into_iter()
        .map(|format| FormatChoice {
            value: date_value(format),
            label: if format == DateFormat::default() {
                format!("{} (default)", format.example())
            } else {
                format.example().to_owned()
            },
            selected: chosen == Some(format),
        })
        .collect()
}

/// The options of the time format select, with the one `value` names selected. A value that names
/// none, from a refused form, selects none.
pub(super) fn time_choices(value: &str) -> Vec<FormatChoice> {
    let chosen = time_of(value);
    TimeFormat::ALL
        .into_iter()
        .map(|format| FormatChoice {
            value: time_value(format),
            label: if format == TimeFormat::default() {
                format!("{} (default)", format.example())
            } else {
                format.example().to_owned()
            },
            selected: chosen == Some(format),
        })
        .collect()
}

/// A form field of a format: `None` (the default) when empty, else the trimmed text.
pub(super) fn field(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

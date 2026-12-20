//! Instance settings: the fields a plugin or a built-in component says an instance of it has, and
//! the check of an instance's settings against them (PLAN section 8.2).
//!
//! A plugin declares its [`InstanceField`]s in `Describe`; a built-in component and a stdio
//! toolset declare the same list in Rust and in `doozers.toml`. A form for creating an instance
//! is built from the list, and the core checks the settings against it with [`validate_settings`]
//! before the plugin's own validation in `Configure` sees them.
//!
//! The settings are a JSON object. A field's key is a name in that object, or a dotted path to a
//! name inside nested objects: the fields `imap.host` and `imap.port` describe
//! `{ "imap": { "host": "...", "port": 993 } }`. That lets a plugin keep a config table that
//! groups related settings.
//!
//! A blank value, `null` or a string with nothing but whitespace, means the setting is unset: it
//! fails `required`, isn't type-checked, and [`without_blank`] leaves it out of what the plugin
//! gets, so the plugin applies its default as it does for a key that isn't there.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::units::{parse_duration, parse_size};

/// What a field's value is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FieldType {
    /// A string.
    String,
    /// A whole number that fits 64 signed bits.
    Integer,
    /// `true` or `false`.
    Boolean,
    /// A string that is one of `choices`, which a form lists in this order.
    Enum {
        /// The accepted values.
        choices: Vec<String>,
    },
    /// A list of strings.
    StringList,
    /// A number of bytes: a non-negative whole number, or a string [`parse_size`] reads, such as
    /// `"50 MiB"`.
    ByteSize,
    /// A length of time: a string [`parse_duration`] reads, such as `"30s"` or `"1h30m"`.
    Duration,
    /// A table of strings to strings, such as HTTP headers. Its keys aren't known in advance.
    StringMap,
    /// A type this version doesn't know, from a newer plugin. It isn't type-checked, but its
    /// field can still be required, and its key isn't unknown.
    Unknown,
}

impl FieldType {
    /// The type as the wire and the docs name it: `string`, `integer`, `boolean`, `enum`,
    /// `string_list`, `byte_size`, `duration`, `string_map`, or `unknown`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Enum { .. } => "enum",
            Self::StringList => "string_list",
            Self::ByteSize => "byte_size",
            Self::Duration => "duration",
            Self::StringMap => "string_map",
            Self::Unknown => "unknown",
        }
    }

    /// What is wrong with `value` as a value of this type, if anything. Never quotes the value.
    fn problem(&self, value: &Value) -> Option<SettingProblem> {
        let fits = match self {
            Self::String => value.is_string(),
            Self::Integer => value.as_i64().is_some(),
            Self::Boolean => value.is_boolean(),
            Self::Enum { choices } => value
                .as_str()
                .is_some_and(|text| choices.iter().any(|choice| choice == text)),
            Self::StringList => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
            Self::ByteSize => {
                value.as_u64().is_some()
                    || value.as_str().is_some_and(|text| parse_size(text).is_ok())
            }
            Self::Duration => value
                .as_str()
                .is_some_and(|text| parse_duration(text).is_ok()),
            Self::StringMap => value
                .as_object()
                .is_some_and(|map| map.values().all(Value::is_string)),
            Self::Unknown => true,
        };
        (!fits).then(|| SettingProblem::WrongType(self.clone()))
    }
}

/// One setting of an instance.
///
/// Build one with [`InstanceField::new`] (or a shortcut such as [`InstanceField::string`]) and the
/// chained setters, and check a list of them with [`check_fields`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct InstanceField {
    /// The name in the instance's settings, or a dotted path to a name in nested objects.
    pub key: String,
    /// A short name for a form, e.g. `Server password`.
    pub label: String,
    /// One or two sentences saying what the setting does and what to enter. May be empty.
    #[serde(default)]
    pub help: String,
    /// What the value is.
    #[serde(flatten)]
    pub ty: FieldType,
    /// Whether an instance must set it. A required field has no default.
    #[serde(default)]
    pub required: bool,
    /// What the plugin uses when the instance doesn't set the field: a JSON value of the field's
    /// type. `None` for no default; a secret has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// Whether the value is a credential: kept out of logs, and never shown again once set. Only a
    /// string or a table of strings can be one.
    #[serde(default)]
    pub secret: bool,
    /// Whether a string value can span lines, such as a PEM certificate, so a form offers a text
    /// area. Only a string can.
    #[serde(default)]
    pub multiline: bool,
    /// What a form shows for each choice of an enum field, in the order of the choices, for a
    /// choice whose value isn't what a person would read. Empty: the form shows the values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choice_labels: Vec<String>,
}

impl InstanceField {
    /// An optional field `key` of type `ty`, with no label, help, or default.
    pub fn new(key: impl Into<String>, ty: FieldType) -> Self {
        Self {
            key: key.into(),
            label: String::new(),
            help: String::new(),
            ty,
            required: false,
            default: None,
            secret: false,
            multiline: false,
            choice_labels: Vec::new(),
        }
    }

    /// A string field.
    pub fn string(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::String)
    }

    /// An integer field.
    pub fn integer(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::Integer)
    }

    /// A boolean field.
    pub fn boolean(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::Boolean)
    }

    /// An enum field with these `choices`.
    pub fn choice<S: Into<String>>(
        key: impl Into<String>,
        choices: impl IntoIterator<Item = S>,
    ) -> Self {
        Self::new(
            key,
            FieldType::Enum {
                choices: choices.into_iter().map(Into::into).collect(),
            },
        )
    }

    /// A list-of-strings field.
    pub fn string_list(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::StringList)
    }

    /// A byte-size field.
    pub fn byte_size(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::ByteSize)
    }

    /// A duration field.
    pub fn duration(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::Duration)
    }

    /// A table-of-strings field.
    pub fn string_map(key: impl Into<String>) -> Self {
        Self::new(key, FieldType::StringMap)
    }

    /// Sets the label.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Sets the help text.
    #[must_use]
    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help = help.into();
        self
    }

    /// Makes the field required.
    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Sets the default, a JSON value of the field's type.
    #[must_use]
    pub fn default_value(mut self, value: impl Into<Value>) -> Self {
        self.default = Some(value.into());
        self
    }

    /// Makes the field a secret.
    #[must_use]
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    /// Says the value can span lines.
    #[must_use]
    pub fn multiline(mut self) -> Self {
        self.multiline = true;
        self
    }

    /// Sets what a form shows for each choice of an enum field, in the order of the choices.
    #[must_use]
    pub fn choice_labels<S: Into<String>>(mut self, labels: impl IntoIterator<Item = S>) -> Self {
        self.choice_labels = labels.into_iter().map(Into::into).collect();
        self
    }
}

/// Checks a list of declarations, the way the core checks what a plugin reported in `Describe`.
///
/// Every key is a non-empty path of dot-separated names made of ASCII letters, digits, `_`, and
/// `-`, and no key repeats or is the leading part of another at a dot (a name can't be both a
/// setting and a group of settings). Every field has a label. An enum has choices, non-empty and
/// distinct. A default fits the field's type, and a required field has none. A secret is a string
/// or a table of strings, with no default. Only a string can be multiline.
///
/// # Errors
///
/// The first problem found, naming the key.
pub fn check_fields(fields: &[InstanceField]) -> Result<(), String> {
    for (i, field) in fields.iter().enumerate() {
        let key = field.key.as_str();
        let well_formed = !key.is_empty()
            && key.split('.').all(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            });
        if !well_formed {
            return Err(format!(
                "field {key:?} has no valid key: use names of ASCII letters, digits, `_`, and \
                 `-`, separated by dots"
            ));
        }
        for other in &fields[..i] {
            if other.key == key {
                return Err(format!("field {key:?} is declared twice"));
            }
            let (short, long) = if other.key.len() < key.len() {
                (other.key.as_str(), key)
            } else {
                (key, other.key.as_str())
            };
            if long
                .strip_prefix(short)
                .is_some_and(|rest| rest.starts_with('.'))
            {
                return Err(format!(
                    "field {long:?} is inside field {short:?}, which holds a value of its own"
                ));
            }
        }
        if field.label.trim().is_empty() {
            return Err(format!("field {key:?} has no label"));
        }
        if let FieldType::Enum { choices } = &field.ty {
            if choices.is_empty() {
                return Err(format!("enum field {key:?} has no choices"));
            }
            for (j, choice) in choices.iter().enumerate() {
                if choice.is_empty() || choices[..j].contains(choice) {
                    return Err(format!(
                        "enum field {key:?} has an empty or repeated choice"
                    ));
                }
            }
            if !field.choice_labels.is_empty() && field.choice_labels.len() != choices.len() {
                return Err(format!(
                    "enum field {key:?} has {} choice labels for {} choices",
                    field.choice_labels.len(),
                    choices.len()
                ));
            }
        } else if !field.choice_labels.is_empty() {
            return Err(format!("field {key:?} has choice labels but isn't an enum"));
        }
        if field.secret && !matches!(field.ty, FieldType::String | FieldType::StringMap) {
            return Err(format!(
                "secret field {key:?} must be a string or a table of strings"
            ));
        }
        if field.multiline && field.ty != FieldType::String {
            return Err(format!("multiline field {key:?} must be a string"));
        }
        if let Some(default) = &field.default {
            if field.secret {
                return Err(format!("secret field {key:?} can't have a default"));
            }
            if field.required {
                return Err(format!("required field {key:?} can't have a default"));
            }
            if field.ty.problem(default).is_some() {
                return Err(format!(
                    "the default of field {key:?} isn't {}",
                    describe_type(&field.ty)
                ));
            }
        }
    }
    Ok(())
}

/// Settings with a value for every field: its default if it has one, else a placeholder of its
/// type (`"example"`, `1`, `true`, the first choice, `["example"]`, `1` byte, `"1s"`, a table with
/// one entry). For a plugin's test that the fields it declares are keys its config parser accepts.
/// The values need not be valid for the plugin, which can limit them further than the type does.
///
/// # Panics
///
/// If two fields conflict (a key inside another): [`check_fields`] refuses such a list.
pub fn example_settings(fields: &[InstanceField]) -> Value {
    let mut settings = Value::Object(serde_json::Map::new());
    for field in fields {
        let value = field.default.clone().unwrap_or_else(|| match &field.ty {
            FieldType::String | FieldType::Unknown => Value::from("example"),
            FieldType::Integer | FieldType::ByteSize => Value::from(1),
            FieldType::Boolean => Value::from(true),
            FieldType::Enum { choices } => {
                Value::from(choices.first().cloned().unwrap_or_default())
            }
            FieldType::StringList => Value::from(vec!["example"]),
            FieldType::Duration => Value::from("1s"),
            FieldType::StringMap => serde_json::json!({ "example": "example" }),
        });
        let mut at = &mut settings;
        let mut names = field.key.split('.').peekable();
        while let Some(name) = names.next() {
            let object = at
                .as_object_mut()
                .expect("a key isn't inside another field");
            if names.peek().is_none() {
                object.insert(name.to_owned(), value);
                break;
            }
            at = object
                .entry(name)
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
        }
    }
    settings
}

/// What is wrong with one setting.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SettingProblem {
    /// A required field has no value.
    Required,
    /// The value isn't of the field's type.
    WrongType(FieldType),
    /// A key the plugin declares no field for.
    Unknown,
    /// A group of settings (`imap` for `imap.host`) that isn't an object.
    NotAGroup,
    /// The settings as a whole aren't an object.
    NotAnObject,
}

impl fmt::Display for SettingProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Required => f.write_str("is required"),
            Self::WrongType(ty) => write!(f, "must be {}", describe_type(ty)),
            Self::Unknown => f.write_str("is not a setting of this plugin"),
            Self::NotAGroup => f.write_str("must be a table of settings"),
            Self::NotAnObject => f.write_str("the settings must be a table"),
        }
    }
}

/// `a string`, `one of "a", "b"`, ...
fn describe_type(ty: &FieldType) -> String {
    match ty {
        FieldType::String => "a string".to_owned(),
        FieldType::Integer => "a whole number".to_owned(),
        FieldType::Boolean => "true or false".to_owned(),
        FieldType::Enum { choices } => format!(
            "one of {}",
            choices
                .iter()
                .map(|choice| format!("{choice:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        FieldType::StringList => "a list of strings".to_owned(),
        FieldType::ByteSize => {
            "a number of bytes or a size such as \"50 MiB\" (B, KiB, MiB, GiB)".to_owned()
        }
        FieldType::Duration => {
            "a duration such as \"30s\", \"10m\", or \"1h30m\" (ms, s, m, h, d)".to_owned()
        }
        FieldType::StringMap => "a table of strings".to_owned(),
        FieldType::Unknown => "a value of a type this version doesn't know".to_owned(),
    }
}

/// One setting that doesn't fit the fields. It names the key and says what is wrong, and never
/// contains a value: a secret can be in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingError {
    /// The key, dotted for a setting inside a group. Empty for [`SettingProblem::NotAnObject`].
    pub key: String,
    /// What is wrong.
    pub problem: SettingProblem,
}

impl fmt::Display for SettingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            write!(f, "{}", self.problem)
        } else {
            write!(f, "{}: {}", self.key, self.problem)
        }
    }
}

/// Where a dotted key is in the settings.
enum Lookup<'v> {
    /// Nothing there, or `null`, which counts as unset.
    Absent,
    /// A group on the way isn't an object. [`validate_settings`] reports the group itself.
    Blocked,
    Found(&'v Value),
}

fn lookup<'v>(settings: &'v Value, key: &str) -> Lookup<'v> {
    let mut at = settings;
    for name in key.split('.') {
        match at {
            Value::Object(object) => match object.get(name) {
                Some(next) => at = next,
                None => return Lookup::Absent,
            },
            Value::Null => return Lookup::Absent,
            _ => return Lookup::Blocked,
        }
    }
    if is_blank(at) {
        Lookup::Absent
    } else {
        Lookup::Found(at)
    }
}

/// Whether `value` is no value: `null`, or a string with nothing but whitespace.
fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// `settings` without its blank values (`null`, and strings of only whitespace), at any depth:
/// what the core gives a plugin that declares its fields, so the plugin sees a setting left blank
/// as one that isn't there and applies its default. [`validate_settings`] treats blank values the
/// same way.
pub fn without_blank(settings: &Value) -> Value {
    match settings {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(_, value)| !is_blank(value))
                .map(|(name, value)| (name.clone(), without_blank(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Checks an instance's `settings` against its `fields`, as the core does before `Configure`.
///
/// - A required field has a value. A blank value (`null`, or a string of only whitespace) counts
///   as no value, and isn't checked against the field's type.
/// - A value is of its field's type.
/// - Every key is a field, or a group that holds fields (`imap` for `imap.host`).
///
/// The fields must have passed [`check_fields`]. Secrets in `settings` are already resolved.
///
/// # Errors
///
/// Every problem found, fields first in the order declared, then unknown keys in key order. No
/// error holds a value from `settings`.
pub fn validate_settings(
    fields: &[InstanceField],
    settings: &Value,
) -> Result<(), Vec<SettingError>> {
    let Value::Object(object) = settings else {
        return Err(vec![SettingError {
            key: String::new(),
            problem: SettingProblem::NotAnObject,
        }]);
    };
    let mut errors = Vec::new();
    for field in fields {
        let problem = match lookup(settings, &field.key) {
            Lookup::Blocked => None,
            Lookup::Absent => field.required.then_some(SettingProblem::Required),
            Lookup::Found(value) => field.ty.problem(value),
        };
        if let Some(problem) = problem {
            errors.push(SettingError {
                key: field.key.clone(),
                problem,
            });
        }
    }
    // A JSON object may keep its keys in the order written, so sort what it contributes.
    let declared = errors.len();
    unknown_keys(fields, object, "", &mut errors);
    errors[declared..].sort_by(|a, b| a.key.cmp(&b.key));
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Reports the keys of `object`, at `prefix`, that are neither fields nor groups of fields.
fn unknown_keys(
    fields: &[InstanceField],
    object: &serde_json::Map<String, Value>,
    prefix: &str,
    errors: &mut Vec<SettingError>,
) {
    for (name, value) in object {
        let path = format!("{prefix}{name}");
        if fields.iter().any(|field| field.key == path) {
            continue;
        }
        let group = format!("{path}.");
        if fields.iter().any(|field| field.key.starts_with(&group)) {
            match value {
                Value::Object(inner) => unknown_keys(fields, inner, &group, errors),
                blank if is_blank(blank) => {}
                _ => errors.push(SettingError {
                    key: path,
                    problem: SettingProblem::NotAGroup,
                }),
            }
        } else {
            errors.push(SettingError {
                key: path,
                problem: SettingProblem::Unknown,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields() -> Vec<InstanceField> {
        vec![
            InstanceField::string("server")
                .label("Server")
                .help("The host.")
                .required(),
            InstanceField::integer("port").label("Port"),
            InstanceField::boolean("tls")
                .label("TLS")
                .default_value(true),
            InstanceField::choice("mode", ["plain", "external"]).label("Mode"),
            InstanceField::string_list("channels").label("Channels"),
            InstanceField::string("password").label("Password").secret(),
            InstanceField::string("imap.host").label("IMAP host"),
            InstanceField::integer("imap.port").label("IMAP port"),
            InstanceField::byte_size("max_blob").label("Largest attachment"),
            InstanceField::duration("window").label("Window"),
            InstanceField::string_map("headers").label("Headers"),
            InstanceField::string("cert")
                .label("Certificate")
                .multiline(),
        ]
    }

    fn errors(settings: Value) -> Vec<String> {
        validate_settings(&fields(), &settings)
            .err()
            .unwrap_or_default()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn declared_fields_are_checked() {
        check_fields(&fields()).unwrap();
    }

    #[test]
    fn settings_that_fit_pass() {
        let settings = json!({
            "server": "irc.example.com",
            "port": 6697,
            "tls": false,
            "mode": "external",
            "channels": ["#a", "#b"],
            "password": "hunter2",
            "imap": { "host": "imap.example.com", "port": 993 },
            "max_blob": "20 MiB",
            "window": "1h30m",
            "headers": { "X-Title": "Doozers" },
            "cert": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        });
        assert_eq!(errors(settings), Vec::<String>::new());
        assert_eq!(errors(json!({ "server": "s" })), Vec::<String>::new());
    }

    #[test]
    fn a_missing_required_field_is_an_error() {
        assert_eq!(errors(json!({})), ["server: is required"]);
        assert_eq!(errors(json!({ "server": null })), ["server: is required"]);
    }

    #[test]
    fn a_value_of_the_wrong_type_is_an_error() {
        assert_eq!(
            errors(json!({
                "server": 5,
                "port": "6697",
                "tls": "yes",
                "mode": "other",
                "channels": ["#a", 1],
                "imap": { "port": 99.5 },
            })),
            [
                "server: must be a string",
                "port: must be a whole number",
                "tls: must be true or false",
                "mode: must be one of \"plain\", \"external\"",
                "channels: must be a list of strings",
                "imap.port: must be a whole number",
            ]
        );
        assert_eq!(
            errors(json!({ "server": "s", "port": 1.0 })),
            ["port: must be a whole number"],
            "a float isn't an integer, even a whole one"
        );
    }

    #[test]
    fn sizes_and_durations_are_read_as_the_config_reads_them() {
        let ok = |extra: Value| {
            let mut settings = json!({ "server": "s" });
            settings
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            errors(settings)
        };
        // A size is a whole number of bytes, or text with a unit.
        for size in [json!(4096), json!("4096B"), json!("50 MiB"), json!("1GiB")] {
            assert_eq!(
                ok(json!({ "max_blob": size })),
                Vec::<String>::new(),
                "{size}"
            );
        }
        for size in [
            json!(-1),
            json!(1.5),
            json!("50"),
            json!("50MB"),
            json!(true),
        ] {
            let shown = size.to_string();
            let found = ok(json!({ "max_blob": size }));
            assert_eq!(found.len(), 1, "{shown}");
            assert!(
                found[0].starts_with("max_blob: must be a number of bytes"),
                "{found:?}"
            );
        }
        // A duration is text with units: a bare number isn't one, as in `doozers.toml`.
        for window in [json!("0s"), json!("500ms"), json!("1h30m"), json!("2d")] {
            assert_eq!(
                ok(json!({ "window": window })),
                Vec::<String>::new(),
                "{window}"
            );
        }
        for window in [json!(30), json!("30"), json!("1.5h"), json!("10min")] {
            let found = ok(json!({ "window": window }));
            assert_eq!(found.len(), 1, "{window}");
            assert!(
                found[0].starts_with("window: must be a duration"),
                "{found:?}"
            );
        }
    }

    #[test]
    fn a_table_of_strings_has_string_values_and_keys_we_dont_know() {
        let found = errors(json!({ "server": "s", "headers": { "A": "1", "B": 2 } }));
        assert_eq!(found, ["headers: must be a table of strings"]);
        // Its own keys are never unknown, whatever they are.
        assert_eq!(
            errors(json!({ "server": "s", "headers": { "Anything": "goes" } })),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_blank_value_is_no_value() {
        // It fails `required`, and isn't checked against the type.
        assert_eq!(errors(json!({ "server": "" })), ["server: is required"]);
        assert_eq!(
            errors(json!({ "server": "  \t\n" })),
            ["server: is required"]
        );
        assert_eq!(
            errors(
                json!({ "server": "s", "mode": "", "max_blob": " ", "window": "", "port": null })
            ),
            Vec::<String>::new()
        );
        // A blank group is no group.
        assert_eq!(
            errors(json!({ "server": "s", "imap": "" })),
            Vec::<String>::new()
        );
        // `without_blank` leaves it out of what the plugin gets, at any depth.
        let settings = json!({
            "server": "s",
            "mode": "",
            "port": null,
            "imap": { "host": " ", "port": 993 },
            "channels": ["", "#a"],
        });
        assert_eq!(
            without_blank(&settings),
            json!({ "server": "s", "imap": { "port": 993 }, "channels": ["", "#a"] })
        );
    }

    #[test]
    fn a_field_of_an_unknown_type_is_not_type_checked() {
        let mut unknown = InstanceField::string("new").label("New").required();
        unknown.ty = FieldType::Unknown;
        let fields = vec![unknown];
        check_fields(&fields).unwrap();
        assert_eq!(
            validate_settings(&fields, &json!({ "new": { "any": [1] } })),
            Ok(())
        );
        // It is still required, and its key isn't unknown.
        let missing = validate_settings(&fields, &json!({ "other": 1 })).unwrap_err();
        let missing: Vec<String> = missing.iter().map(ToString::to_string).collect();
        assert_eq!(
            missing,
            ["new: is required", "other: is not a setting of this plugin"]
        );
    }

    #[test]
    fn an_unknown_key_is_an_error() {
        assert_eq!(
            errors(json!({
                "server": "s",
                "typo": 1,
                "imap": { "host": "h", "colour": "red" },
            })),
            [
                "imap.colour: is not a setting of this plugin",
                "typo: is not a setting of this plugin",
            ]
        );
    }

    #[test]
    fn a_group_must_be_a_table() {
        assert_eq!(
            errors(json!({ "server": "s", "imap": "imap.example.com" })),
            ["imap: must be a table of settings"]
        );
        assert_eq!(
            errors(json!({ "server": "s", "imap": null })),
            Vec::<String>::new()
        );
    }

    #[test]
    fn settings_must_be_a_table() {
        assert_eq!(errors(json!([1])), ["the settings must be a table"]);
        assert_eq!(errors(json!("text")), ["the settings must be a table"]);
    }

    #[test]
    fn errors_never_hold_a_value() {
        let secret = "hunter2-the-secret";
        let all = errors(json!({
            "server": "s",
            "password": [secret],
            "mode": secret,
            "channels": [secret, 1],
        }));
        assert_eq!(
            all,
            [
                "mode: must be one of \"plain\", \"external\"",
                "channels: must be a list of strings",
                "password: must be a string",
            ]
        );
    }

    fn checked(fields: Vec<InstanceField>) -> String {
        check_fields(&fields).unwrap_err()
    }

    #[test]
    fn bad_declarations_are_refused() {
        let ok = || InstanceField::string("a").label("A");
        assert!(checked(vec![InstanceField::string("").label("A")]).contains("no valid key"));
        assert!(checked(vec![InstanceField::string("a b").label("A")]).contains("no valid key"));
        assert!(checked(vec![InstanceField::string("a..b").label("A")]).contains("no valid key"));
        assert!(checked(vec![ok(), ok()]).contains("declared twice"));
        assert!(
            checked(vec![ok(), InstanceField::string("a.b").label("B"),]).contains("inside field")
        );
        assert!(
            checked(vec![InstanceField::string("a.b").label("B"), ok(),]).contains("inside field")
        );
        assert!(checked(vec![InstanceField::string("a")]).contains("no label"));
        assert!(
            checked(vec![
                InstanceField::choice("a", Vec::<String>::new()).label("A")
            ])
            .contains("no choices")
        );
        assert!(
            checked(vec![InstanceField::choice("a", ["x", "x"]).label("A")])
                .contains("repeated choice")
        );
        assert!(checked(vec![ok().required().default_value("x")]).contains("required"));
        assert!(checked(vec![ok().secret().default_value("x")]).contains("secret"));
        assert!(
            checked(vec![InstanceField::integer("a").label("A").secret()])
                .contains("must be a string")
        );
        assert!(
            checked(vec![InstanceField::integer("a").label("A").multiline()]).contains("multiline")
        );
        // A table of strings can be a secret, as headers that carry credentials are.
        check_fields(&[InstanceField::string_map("h").label("H").secret()]).unwrap();
        assert!(
            checked(vec![
                InstanceField::integer("a").label("A").default_value("x")
            ])
            .contains("default")
        );
        assert!(
            checked(vec![
                InstanceField::choice("a", ["x"])
                    .label("A")
                    .default_value("y")
            ])
            .contains("default")
        );
    }

    #[test]
    fn fields_survive_json() {
        let all = fields();
        let json = serde_json::to_string(&all).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<InstanceField>>(&json).unwrap(),
            all
        );
        // The shape the Describe cache keeps.
        assert_eq!(
            serde_json::to_value(&all[3]).unwrap(),
            json!({
                "key": "mode",
                "label": "Mode",
                "help": "",
                "type": "enum",
                "choices": ["plain", "external"],
                "required": false,
                "secret": false,
                "multiline": false,
            })
        );
    }
}

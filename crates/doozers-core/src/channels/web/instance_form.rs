//! The form of an instance's settings, built from the plugin's [`InstanceField`]s (PLAN section
//! 8.2), and what the form posts back: the part of the instance pages that doesn't depend on the
//! kind of instance. The Model providers and Channels pages use it, and so will the toolset pages.
//!
//! Each field becomes one control named `f.<key>`, by its type:
//!
//! | Field                         | Control                                              |
//! | ----------------------------- | ---------------------------------------------------- |
//! | string, integer, duration, size | a text box                                          |
//! | multiline string, list, table | a text area: a list one entry per line, a table of strings `Name: value` per line |
//! | enum                          | a select, with a blank "default" choice              |
//! | boolean                       | a select of default, yes, and no (a tri-state: a check box can't say "unset") |
//! | secret                        | a write-only box, never filled in                    |
//!
//! A blank control is a setting that isn't set, so the plugin applies its default, which the
//! control shows as its placeholder. A secret control is never filled in: the page says whether a
//! value is stored, a blank box keeps it, and a "remove" box (for a field that isn't required)
//! deletes it. A value that can't be read as the field's type is an error that names the field,
//! and nothing is stored.
//!
//! [`render`] is the page that adds or edits an instance of any kind: a [`KindLabels`] says where
//! the kind's pages are and what they call it, and a kind with settings no field type holds adds a
//! section of its own ([`FormView::extra`]).

use std::collections::{BTreeSet, HashMap};

use askama::Template;
use axum::http::StatusCode;
use axum::response::Response;
use doozers_types::{FieldType, InstanceField};
use serde_json::{Map, Value};

use super::auth::WebUser;
use super::shell::{Nav, Shell};
use crate::http;
use crate::instances::InstanceView;
use crate::instances::settings::{get, set};

/// What differs between the kinds of instance on the add and edit pages: where the kind's pages
/// are and what they say. One constant per kind.
pub(super) struct KindLabels {
    pub(super) nav: Nav,
    /// The title of the list page, which is also the breadcrumb: `Model providers`.
    pub(super) plural: &'static str,
    /// The address of the list page, with each instance's pages below it: `/admin/providers`.
    pub(super) path: &'static str,
    /// What one instance is called in a sentence: `provider`.
    pub(super) noun: &'static str,
    /// The heading of the form that adds one: `New provider`.
    pub(super) new_title: &'static str,
    /// HTML under the name box of a new instance.
    pub(super) name_help_new: &'static str,
    /// HTML under the name of an existing instance, before the link that renames it. `{name}` is
    /// the instance's name.
    pub(super) name_help_edit: &'static str,
}

/// What the add and edit page shows.
pub(super) struct FormView {
    /// The instance's name: the typed one, or the stored one.
    pub(super) name: String,
    pub(super) plugin: String,
    /// The `updated_at` the form was filled from, to refuse an edit of an instance that changed.
    pub(super) updated_at: String,
    pub(super) fields: Vec<FieldView>,
    /// Sections of the kind's own between the fields and the buttons, as HTML.
    pub(super) extra: Option<String>,
    /// Why the form is shown again, and with what status.
    pub(super) problem: Option<(StatusCode, String)>,
    /// The instance changed since the form was loaded.
    pub(super) stale: bool,
    pub(super) notice: Option<String>,
}

#[derive(Template)]
#[template(path = "web/instance_form.html")]
struct FormPage<'a> {
    shell: Shell,
    csrf: &'a str,
    kind: &'a KindLabels,
    title: String,
    action: String,
    submit: &'a str,
    editing: bool,
    name_help_edit: String,
    view: FormView,
    error: Option<String>,
}

/// The page that adds an instance of `kind` (`editing` false) or edits one, with `view`. A form
/// shown again after a problem has the problem's status.
pub(super) fn render(
    user: &WebUser,
    kind: &KindLabels,
    editing: bool,
    mut view: FormView,
) -> Response {
    let (title, action, submit) = if editing {
        (
            format!("Edit {}", view.name),
            format!("{}/{}/edit", kind.path, view.name),
            "Save",
        )
    } else {
        (kind.new_title.to_owned(), kind.path.to_owned(), "Add")
    };
    let problem = view.problem.take();
    let status = problem.as_ref().map(|(status, _)| *status);
    let mut response = http::render(&FormPage {
        shell: Shell::new(user, kind.nav),
        csrf: &user.csrf,
        kind,
        title,
        action,
        submit,
        editing,
        name_help_edit: kind.name_help_edit.replace("{name}", &view.name),
        error: problem.map(|(_, message)| message),
        view,
    });
    if let Some(status) = status
        && response.status().is_success()
    {
        *response.status_mut() = status;
    }
    response
}

/// The prefix of the name of each field's control.
const FIELD: &str = "f.";

/// The prefix of the name of each "remove the stored value" box.
const CLEAR: &str = "clear.";

/// One choice of a select.
pub(super) struct Choice {
    pub(super) value: String,
    pub(super) label: String,
    pub(super) selected: bool,
}

/// One field of the form, as `instance_fields.html` renders it.
pub(super) struct FieldView {
    /// The element id, and the label's target.
    pub(super) id: String,
    /// The name of the control: `f.<key>`.
    pub(super) name: String,
    /// The name of the "remove the stored value" box.
    pub(super) clear_name: String,
    /// The setting's key.
    pub(super) key: String,
    /// `<select id>=<value>`: the field applies, and is shown, only while that select has that
    /// value (`choice-fields.js`). A kind sets it for the settings of one choice.
    pub(super) show_when: Option<String>,
    pub(super) label: String,
    pub(super) help: String,
    /// How the value is typed, for the line under the help: `One per line.`
    pub(super) hint: &'static str,
    /// `text`, `textarea`, `select`, `secret`, or `secret_textarea`.
    pub(super) kind: &'static str,
    /// What the control holds. Never a secret.
    pub(super) value: String,
    pub(super) required: bool,
    /// The default the plugin applies, shown in an empty box.
    pub(super) placeholder: String,
    /// A secret that has a value stored.
    pub(super) stored: bool,
    /// Whether the stored value can be removed: it is stored and the field isn't required.
    pub(super) clearable: bool,
    /// The "remove" box is ticked (the form is shown again after an error).
    pub(super) clear: bool,
    pub(super) choices: Vec<Choice>,
    pub(super) rows: usize,
    /// What is wrong with the value.
    pub(super) error: Option<String>,
}

/// One problem with a posted value: the field's key, and the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FieldError {
    pub(super) key: String,
    pub(super) reason: String,
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => map
            .iter()
            .filter_map(|(name, value)| Some(format!("{name}: {}", value.as_str()?)))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// How the field's value is typed, for its help.
fn hint(field: &InstanceField) -> &'static str {
    match &field.ty {
        FieldType::Integer => "A whole number.",
        FieldType::StringList => "One entry per line.",
        FieldType::StringMap if field.secret => {
            "One `Name: value` per line. The values are kept secret."
        }
        FieldType::StringMap => "One `Name: value` per line.",
        FieldType::ByteSize => "A number of bytes, or a size such as `50 MiB`.",
        FieldType::Duration => "A duration such as `30s`, `10m`, or `1h30m`.",
        _ => "",
    }
}

/// The text a default is shown as in an empty box.
fn placeholder(field: &InstanceField) -> String {
    field
        .default
        .as_ref()
        .map(|default| text_of(Some(default)))
        .unwrap_or_default()
}

fn choice(value: &str, label: &str, current: &str) -> Choice {
    Choice {
        value: value.to_owned(),
        label: label.to_owned(),
        selected: value == current,
    }
}

/// The views of `fields`, each holding what `value` returns for it. `stored` are the keys of the
/// secrets that have a value, `cleared` the "remove" boxes ticked, and `errors` what is wrong with
/// each posted value.
pub(super) fn views(
    fields: &[InstanceField],
    value: impl Fn(&InstanceField) -> String,
    stored: &BTreeSet<String>,
    cleared: &BTreeSet<String>,
    errors: &[FieldError],
) -> Vec<FieldView> {
    fields
        .iter()
        .map(|field| {
            let shown = if field.secret {
                String::new()
            } else {
                value(field)
            };
            let is_stored = field.secret && stored.contains(&field.key);
            let multi =
                field.multiline || matches!(field.ty, FieldType::StringList | FieldType::StringMap);
            let kind = match (&field.ty, field.secret) {
                (FieldType::Enum { .. } | FieldType::Boolean, _) => "select",
                (_, true) if multi => "secret_textarea",
                (_, true) => "secret",
                (_, false) if multi => "textarea",
                _ => "text",
            };
            let choices = match &field.ty {
                FieldType::Enum { choices } => {
                    let blank = if field.required {
                        Vec::new()
                    } else {
                        vec![choice("", "Default", &shown)]
                    };
                    blank
                        .into_iter()
                        .chain(choices.iter().enumerate().map(|(i, c)| {
                            let label = field.choice_labels.get(i).unwrap_or(c);
                            choice(c, label, &shown)
                        }))
                        .collect()
                }
                FieldType::Boolean => vec![
                    choice("", "Default", &shown),
                    choice("true", "Yes", &shown),
                    choice("false", "No", &shown),
                ],
                _ => Vec::new(),
            };
            FieldView {
                id: format!("field-{}", field.key.replace('.', "-")),
                name: format!("{FIELD}{}", field.key),
                clear_name: format!("{CLEAR}{}", field.key),
                label: field.label.clone(),
                help: field.help.clone(),
                hint: hint(field),
                kind,
                value: shown,
                required: field.required && !is_stored,
                key: field.key.clone(),
                show_when: None,
                placeholder: placeholder(field),
                stored: is_stored,
                clearable: is_stored && !field.required,
                clear: cleared.contains(&field.key),
                choices,
                rows: if field.multiline { 6 } else { 3 },
                error: errors
                    .iter()
                    .find(|error| error.key == field.key)
                    .map(|error| error.reason.clone()),
            }
        })
        .collect()
}

/// The form of a stored instance: its settings filled in, and which secrets have a value.
pub(super) fn from_settings(
    fields: &[InstanceField],
    settings: &Value,
    stored: &BTreeSet<String>,
) -> Vec<FieldView> {
    views(
        fields,
        |field| text_of(get(settings, &field.key)),
        stored,
        &BTreeSet::new(),
        &[],
    )
}

/// The form as it was posted, shown again with `errors`.
pub(super) fn from_posted(
    fields: &[InstanceField],
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
    errors: &[FieldError],
) -> Vec<FieldView> {
    let cleared = cleared(fields, posted);
    views(
        fields,
        |field| {
            posted
                .get(&format!("{FIELD}{}", field.key))
                .cloned()
                .unwrap_or_default()
        },
        stored,
        &cleared,
        errors,
    )
}

/// The keys of the secret fields whose "remove the stored value" box was ticked.
pub(super) fn cleared(
    fields: &[InstanceField],
    posted: &HashMap<String, String>,
) -> BTreeSet<String> {
    fields
        .iter()
        .filter(|field| field.secret && posted.contains_key(&format!("{CLEAR}{}", field.key)))
        .map(|field| field.key.clone())
        .collect()
}

/// A line `Name: value`, as the pair.
fn pair(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once(':')?;
    let name = name.trim();
    (!name.is_empty()).then_some((name, value.trim()))
}

/// The value the posted `raw` is for `field`, or the reason it isn't one. `None` for a blank
/// control, which is a setting that isn't set.
fn parse_field(field: &InstanceField, raw: &str) -> Result<Option<Value>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let value = match &field.ty {
        FieldType::Integer => Value::from(
            text.parse::<i64>()
                .map_err(|_| "must be a whole number".to_owned())?,
        ),
        FieldType::Boolean => match text {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => return Err("choose yes, no, or the default".to_owned()),
        },
        FieldType::StringList => Value::Array(
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(Value::from)
                .collect(),
        ),
        FieldType::ByteSize if text.bytes().all(|byte| byte.is_ascii_digit()) => {
            Value::from(text.parse::<u64>().map_err(|_| "is too large".to_owned())?)
        }
        FieldType::StringMap => {
            let mut map = Map::new();
            for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                let (name, value) =
                    pair(line).ok_or_else(|| "write each line as `Name: value`".to_owned())?;
                map.insert(name.to_owned(), Value::from(value));
            }
            Value::Object(map)
        }
        FieldType::Unknown => return Ok(None),
        _ => Value::String(text.to_owned()),
    };
    Ok(Some(value))
}

/// The settings the posted form describes, with a typed secret in place, and the problems with the
/// values that can't be read. A blank secret isn't in the settings: the manager keeps the stored
/// value.
///
/// # Errors
///
/// Every field whose posted text isn't a value of its type.
pub(super) fn parse(
    fields: &[InstanceField],
    posted: &HashMap<String, String>,
) -> Result<Value, Vec<FieldError>> {
    let mut settings = Value::Object(Map::new());
    let mut errors = Vec::new();
    for field in fields {
        let raw = posted
            .get(&format!("{FIELD}{}", field.key))
            .map_or("", String::as_str);
        match parse_field(field, raw) {
            Ok(Some(value)) => set(&mut settings, &field.key, value),
            Ok(None) => {}
            Err(reason) => errors.push(FieldError {
                key: field.key.clone(),
                reason,
            }),
        }
    }
    if errors.is_empty() {
        Ok(settings)
    } else {
        Err(errors)
    }
}

/// The error of the key the manager refused, for the field it names.
pub(super) fn error_of(key: &str, reason: &str) -> Vec<FieldError> {
    if key.is_empty() {
        Vec::new()
    } else {
        vec![FieldError {
            key: key.to_owned(),
            reason: reason.to_owned(),
        }]
    }
}

/// One row of an instance's settings on its page: a label and what it is set to.
pub(super) struct Setting {
    pub(super) label: String,
    pub(super) value: String,
}

/// What the settings of `view` are shown as on the instance's page: each value, and for a secret
/// only whether one is stored. An instance whose plugin isn't available has no fields to label the
/// values with, so its stored settings are shown by key, except the `kept` keys, which have a
/// section of their own on the kind's page.
pub(super) fn settings_of(view: &InstanceView, kept: &[&str]) -> Vec<Setting> {
    let mut out = Vec::new();
    for field in &view.fields {
        if field.secret {
            let value = if view.secrets_set.contains(&field.key) {
                "stored"
            } else {
                "not set"
            };
            out.push(Setting {
                label: field.label.clone(),
                value: value.to_owned(),
            });
        } else if let Some(value) = get(&view.settings, &field.key) {
            out.push(Setting {
                label: field.label.clone(),
                value: shown(value),
            });
        }
    }
    if view.fields.is_empty()
        && let Some(object) = view.settings.as_object()
    {
        for (key, value) in object
            .iter()
            .filter(|(key, _)| !kept.contains(&key.as_str()))
        {
            out.push(Setting {
                label: key.clone(),
                value: shown(value),
            });
        }
    }
    out
}

/// A setting's value as text: a string as it is, a list comma-separated.
fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// `errors` by key, for a test.
#[cfg(test)]
fn by_key(errors: &[FieldError]) -> std::collections::BTreeMap<&str, &str> {
    errors
        .iter()
        .map(|error| (error.key.as_str(), error.reason.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields() -> Vec<InstanceField> {
        vec![
            InstanceField::string("base_url")
                .label("Base URL")
                .default_value("https://api.example.com"),
            InstanceField::string("api_key").label("API key").secret(),
            InstanceField::integer("max_tokens").label("Output limit"),
            InstanceField::boolean("reasoning").label("Reasoning"),
            InstanceField::choice("dialect", ["openai", "generic"]).label("Dialect"),
            InstanceField::string_list("media_types").label("Media types"),
            InstanceField::string_map("headers")
                .label("Headers")
                .secret(),
            InstanceField::byte_size("limit").label("Limit"),
            InstanceField::duration("deadline").label("Deadline"),
            InstanceField::string("cert")
                .label("Certificate")
                .multiline(),
        ]
    }

    fn posted(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn each_type_has_its_control_and_a_secret_is_never_filled_in() {
        let settings = json!({
            "base_url": "http://x",
            "max_tokens": 5,
            "reasoning": true,
            "media_types": ["image/png", "image/jpeg"],
            "limit": "50 MiB",
        });
        let stored = BTreeSet::from(["api_key".to_owned()]);
        let views = from_settings(&fields(), &settings, &stored);
        let kinds: Vec<_> = views.iter().map(|v| v.kind).collect();
        assert_eq!(
            kinds,
            [
                "text",
                "secret",
                "text",
                "select",
                "select",
                "textarea",
                "secret_textarea",
                "text",
                "text",
                "textarea"
            ]
        );
        assert_eq!(views[0].value, "http://x");
        assert_eq!(views[0].placeholder, "https://api.example.com");
        assert_eq!(
            (views[1].value.as_str(), views[1].stored, views[1].clearable),
            ("", true, true)
        );
        assert_eq!(views[2].value, "5");
        // A tri-state: unset, yes, or no.
        let selected: Vec<_> = views[3]
            .choices
            .iter()
            .map(|c| (c.value.as_str(), c.selected))
            .collect();
        assert_eq!(selected, [("", false), ("true", true), ("false", false)]);
        assert_eq!(views[5].value, "image/png\nimage/jpeg");
        assert_eq!(views[7].value, "50 MiB");
        // An enum offers the default, since it isn't required.
        assert_eq!(views[4].choices.len(), 3);
        assert!(!views[6].stored && !views[6].clearable);
    }

    #[test]
    fn a_posted_form_becomes_settings_and_a_blank_control_is_unset() {
        let settings = parse(
            &fields(),
            &posted(&[
                ("f.base_url", "  http://localhost:11434/v1 "),
                ("f.api_key", "sk-1"),
                ("f.max_tokens", "4096"),
                ("f.reasoning", "false"),
                ("f.dialect", ""),
                ("f.media_types", "image/png\n\n image/jpeg \n"),
                (
                    "f.headers",
                    "X-Title: Doozers\nHTTP-Referer: https://x.example",
                ),
                ("f.limit", "1048576"),
                ("f.deadline", "30s"),
                ("f.cert", ""),
            ]),
        )
        .unwrap();
        assert_eq!(
            settings,
            json!({
                "base_url": "http://localhost:11434/v1",
                "api_key": "sk-1",
                "max_tokens": 4096,
                "reasoning": false,
                "media_types": ["image/png", "image/jpeg"],
                "headers": { "X-Title": "Doozers", "HTTP-Referer": "https://x.example" },
                "limit": 1_048_576,
                "deadline": "30s",
            })
        );
        assert_eq!(parse(&fields(), &posted(&[])).unwrap(), json!({}));
    }

    #[test]
    fn a_value_that_is_not_of_its_type_names_the_field() {
        let errors = parse(
            &fields(),
            &posted(&[
                ("f.max_tokens", "many"),
                ("f.reasoning", "maybe"),
                ("f.headers", "no colon here"),
            ]),
        )
        .unwrap_err();
        let by = by_key(&errors);
        assert_eq!(by["max_tokens"], "must be a whole number");
        assert_eq!(by["reasoning"], "choose yes, no, or the default");
        assert!(by["headers"].contains("Name: value"));
        // Shown again with what was typed, and the reason next to the field.
        let views = from_posted(
            &fields(),
            &posted(&[("f.max_tokens", "many")]),
            &BTreeSet::new(),
            &errors,
        );
        assert_eq!(views[2].value, "many");
        assert_eq!(views[2].error.as_deref(), Some("must be a whole number"));
    }

    #[test]
    fn a_secret_removal_is_read_only_for_secret_fields() {
        let cleared = cleared(
            &fields(),
            &posted(&[("clear.api_key", "on"), ("clear.base_url", "on")]),
        );
        assert_eq!(cleared, BTreeSet::from(["api_key".to_owned()]));
    }
}

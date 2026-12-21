//! An instance's settings and where its secrets live: the pure part of the instance manager.
//!
//! The settings are a JSON object that the plugin's [`InstanceField`]s describe. A field marked
//! `secret` isn't kept in the instance's row: its value is in the secret store at
//! `instances/<id>/<key>` (the key in lower case, since secret paths are), or, for an instance a
//! user owns, at `users/<user>/instances/<id>/<key>`, in the user's own space. The row's settings
//! have no key for it. A string is stored as its text, and a table of strings (HTTP headers) as
//! the JSON text of the table. These functions split typed values into the two, and put the
//! secrets back in place when the instance is built.

use std::collections::{BTreeMap, BTreeSet};

use doozers_store::InstanceId;
use doozers_types::{FieldType, InstanceField, UserId};
use serde_json::{Map, Value};

use crate::config::{KeyPath, Secret, Segment};
use crate::secrets::SecretPath;

/// The first segment of an instance's secrets.
const INSTANCES: &str = "instances";

/// Where the secrets of an instance are: `instances/<id>`, or `users/<user>/instances/<id>` for
/// an instance that `owner` owns.
fn secrets_base(owner: Option<&UserId>, id: InstanceId) -> String {
    match owner {
        None => format!("{INSTANCES}/{id}"),
        Some(owner) => format!("users/{owner}/{INSTANCES}/{id}"),
    }
}

/// Whether `owner` has a space of their own in the secret store: their name is one segment of a
/// path, so no other user's space can hold what they keep, and the removal of their space takes
/// it all.
fn has_space(owner: &UserId) -> bool {
    SecretPath::new(format!("users/{owner}/x"))
        .is_ok_and(|path| path.owner() == Some(owner.as_str()))
}

/// `instances/<id>/<key>` (`users/<user>/instances/<id>/<key>` for an owned instance), where the
/// instance's secret field `key` is kept.
///
/// # Errors
///
/// The reason, if the key can't be a path segment (it starts with `_` or `-`), or the owner can't
/// have a space of their own in the secret store.
pub(crate) fn secret_path(
    owner: Option<&UserId>,
    id: InstanceId,
    key: &str,
) -> Result<SecretPath, String> {
    if let Some(owner) = owner
        && !has_space(owner)
    {
        return Err(format!(
            "the user `{owner}` can't keep secrets: their name can't be part of a secret path"
        ));
    }
    let base = secrets_base(owner, id);
    SecretPath::new(format!("{base}/{}", key.to_ascii_lowercase())).map_err(|_| {
        format!("the setting `{key}` can't be kept as a secret: its name can't be a secret path")
    })
}

/// The path that holds every secret of the instance, or `None` if no secret can be kept for it
/// (the owner has no space in the secret store, so there are none to find).
pub(crate) fn secrets_root(owner: Option<&UserId>, id: InstanceId) -> Option<SecretPath> {
    if owner.is_some_and(|owner| !has_space(owner)) {
        return None;
    }
    SecretPath::new(secrets_base(owner, id)).ok()
}

/// The value at the dotted `key`, if every group on the way is an object.
pub(crate) fn get<'v>(settings: &'v Value, key: &str) -> Option<&'v Value> {
    key.split('.')
        .try_fold(settings, |at, name| at.as_object()?.get(name))
}

/// Sets the dotted `key`, making the groups on the way.
pub(crate) fn set(settings: &mut Value, key: &str, value: Value) {
    let mut at = settings;
    let mut names = key.split('.').peekable();
    while let Some(name) = names.next() {
        if !at.is_object() {
            *at = Value::Object(Map::new());
        }
        let object = at.as_object_mut().expect("just made an object");
        if names.peek().is_none() {
            object.insert(name.to_owned(), value);
            return;
        }
        at = object
            .entry(name.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
}

/// Removes the dotted `key` and returns its value. A group left empty goes too.
pub(crate) fn remove(settings: &mut Value, key: &str) -> Option<Value> {
    let (first, rest) = match key.split_once('.') {
        Some((first, rest)) => (first, Some(rest)),
        None => (key, None),
    };
    let object = settings.as_object_mut()?;
    let Some(rest) = rest else {
        return object.remove(first);
    };
    let group = object.get_mut(first)?;
    let removed = remove(group, rest);
    if group.as_object().is_some_and(Map::is_empty) {
        object.remove(first);
    }
    removed
}

/// Whether `value` is no value: `null`, or a string of only whitespace.
fn blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Takes the values of the secret fields out of `values`, and returns the rest (what the row
/// stores) and those values by field key. A blank secret isn't a value, so it isn't returned (and
/// an edit leaves the stored one alone).
pub(crate) fn split(fields: &[InstanceField], values: &Value) -> (Value, BTreeMap<String, Value>) {
    let mut settings = values.clone();
    let mut secrets = BTreeMap::new();
    for field in fields.iter().filter(|field| field.secret) {
        if let Some(value) = remove(&mut settings, &field.key)
            && !blank(&value)
        {
            secrets.insert(field.key.clone(), value);
        }
    }
    (settings, secrets)
}

/// The text a secret value is stored as: a string as it is, a table of strings as JSON.
pub(crate) fn secret_text(value: &Value) -> Secret {
    match value {
        Value::String(text) => Secret::new(text.clone()),
        other => Secret::new(other.to_string()),
    }
}

/// The value a stored secret text is, for the field it belongs to.
pub(crate) fn secret_value(field: &InstanceField, text: &str) -> Value {
    match field.ty {
        FieldType::StringMap => serde_json::from_str(text).unwrap_or(Value::Null),
        _ => Value::String(text.to_owned()),
    }
}

/// The settings with the secret values in place, and the paths of the values that are secret (a
/// table of secrets has a path for each of its entries), for what must show `<redacted>` there.
pub(crate) fn assemble(
    settings: &Value,
    secrets: &BTreeMap<String, Value>,
) -> (Value, BTreeSet<KeyPath>) {
    let mut whole = settings.clone();
    let mut paths = BTreeSet::new();
    for (key, value) in secrets {
        let at = key
            .split('.')
            .fold(KeyPath::root(), |path, name| path.key(name));
        match value {
            Value::Object(map) => {
                paths.extend(map.keys().map(|entry| at.key(entry.as_str())));
            }
            _ => {
                paths.insert(at);
            }
        }
        set(&mut whole, key, value.clone());
    }
    (whole, paths)
}

/// `settings` without its blank values and without the keys `except` names at the top level: what
/// `validate_settings` is given when the plugin keeps settings of its own beside its fields.
pub(crate) fn without_keys(settings: &Value, except: &[&str]) -> Value {
    let mut declared = settings.clone();
    if let Some(object) = declared.as_object_mut() {
        object.retain(|key, _| !except.contains(&key.as_str()));
    }
    declared
}

/// The dotted settings key of `path`, which stops before an array index, so a secret in an array
/// takes the whole array with it.
pub(crate) fn dotted_key(path: &KeyPath) -> String {
    path.segments()
        .iter()
        .map_while(|segment| match segment {
            Segment::Key(key) => Some(key.as_str()),
            Segment::Index(_) => None,
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Whether the settings key `key` is the field `field` or inside it.
pub(crate) fn covers(field: &str, key: &str) -> bool {
    key == field
        || key
            .strip_prefix(field)
            .is_some_and(|rest| rest.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields() -> Vec<InstanceField> {
        vec![
            InstanceField::string("base_url").label("Base URL"),
            InstanceField::string("api_key").label("API key").secret(),
            InstanceField::string_map("headers")
                .label("Headers")
                .secret(),
            InstanceField::string("imap.password")
                .label("IMAP password")
                .secret(),
        ]
    }

    #[test]
    fn secret_values_are_taken_out_and_blank_ones_are_not_values() {
        let values = json!({
            "base_url": "http://x",
            "api_key": "sk-1",
            "headers": { "X-Title": "Doozers" },
            "imap": { "password": "  ", "host": "h" },
        });
        let (settings, secrets) = split(&fields(), &values);
        assert_eq!(
            settings,
            json!({ "base_url": "http://x", "imap": { "host": "h" } })
        );
        assert_eq!(
            secrets,
            BTreeMap::from([
                ("api_key".to_owned(), json!("sk-1")),
                ("headers".to_owned(), json!({ "X-Title": "Doozers" })),
            ])
        );
    }

    #[test]
    fn a_group_that_only_held_a_secret_is_dropped() {
        let (settings, secrets) = split(&fields(), &json!({ "imap": { "password": "p" } }));
        assert_eq!(settings, json!({}));
        assert_eq!(secrets["imap.password"], json!("p"));
    }

    #[test]
    fn secrets_go_back_in_place_with_their_paths() {
        let secrets = BTreeMap::from([
            ("api_key".to_owned(), json!("sk-1")),
            ("headers".to_owned(), json!({ "X-Title": "D" })),
            ("imap.password".to_owned(), json!("p")),
        ]);
        let (whole, paths) = assemble(&json!({ "base_url": "u" }), &secrets);
        assert_eq!(
            whole,
            json!({
                "base_url": "u",
                "api_key": "sk-1",
                "headers": { "X-Title": "D" },
                "imap": { "password": "p" },
            })
        );
        let paths: Vec<String> = paths.iter().map(ToString::to_string).collect();
        assert_eq!(paths, ["api_key", "headers.X-Title", "imap.password"]);
    }

    #[test]
    fn a_secret_is_stored_as_text_and_read_back_by_its_field() {
        let fields = fields();
        let headers = json!({ "X-Title": "D" });
        let text = secret_text(&headers);
        assert_eq!(secret_value(&fields[2], text.expose()), headers);
        let key = secret_text(&json!("sk-1"));
        assert_eq!(key.expose(), "sk-1");
        assert_eq!(secret_value(&fields[1], key.expose()), json!("sk-1"));
    }

    #[test]
    fn secret_paths_are_per_instance_and_lower_case() {
        let id = InstanceId::new(7);
        assert_eq!(
            secret_path(None, id, "api_key").unwrap().as_str(),
            "instances/7/api_key"
        );
        assert_eq!(
            secret_path(None, id, "Imap.Password").unwrap().as_str(),
            "instances/7/imap.password"
        );
        assert!(secret_path(None, id, "_x").is_err());
        assert_eq!(secrets_root(None, id).unwrap().as_str(), "instances/7");
    }

    #[test]
    fn a_users_secrets_are_in_the_users_own_space() {
        let (id, alice) = (InstanceId::new(7), UserId::new("alice").unwrap());
        let path = secret_path(Some(&alice), id, "API_key").unwrap();
        assert_eq!(path.as_str(), "users/alice/instances/7/api_key");
        assert_eq!(path.owner(), Some("alice"));
        assert_eq!(
            secrets_root(Some(&alice), id).unwrap().as_str(),
            "users/alice/instances/7"
        );
        assert!(secret_path(Some(&alice), id, "_x").is_err());
        // A user whose name can't be a segment of a path has no space, and no secrets to find.
        for name in ["Alice Smith", "a/b"] {
            let odd = UserId::new(name).unwrap();
            let error = secret_path(Some(&odd), id, "api_key").unwrap_err();
            assert!(error.contains("can't keep secrets"), "{name}: {error}");
            assert_eq!(secrets_root(Some(&odd), id), None, "{name}");
        }
    }

    #[test]
    fn keys_the_plugin_keeps_itself_are_left_out_of_the_declared_settings() {
        let settings = json!({ "base_url": "u", "models": { "m": {} } });
        assert_eq!(
            without_keys(&settings, &["models"]),
            json!({ "base_url": "u" })
        );
    }
}

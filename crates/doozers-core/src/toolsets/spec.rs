//! An instance of the `mcp` plugin as a [`ToolsetSpec`] and back: the form `doozers toolset show`
//! and `doozers toolset set` use, which is the keys of a `[toolset.<name>]` table (PLAN section
//! 7.10).
//!
//! The settings of an instance are [`mcp_fields`](super::mcp_fields), which the web form fills in.
//! A spec says the same in the shape of a table: `auth = { bearer = ... }` for the settings
//! `auth_method = "bearer"` and `bearer_token`. A credential in a spec is the value itself, or a
//! reference to the secret that the instance already stores, `{ secret = "instances/<id>/<key>" }`,
//! so `show`, an edit, and `set` keep a credential nobody retyped. A spec shown never has a value.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{KeyPath, ToolsetError, ToolsetSpec};
use crate::instances::settings::{get, secret_path, set};
use crate::instances::{InstanceView, Settings};

/// A duration as the largest whole unit that holds it: `5m`, `90s`, `1500ms`.
pub(crate) fn duration_text(duration: Duration) -> String {
    let millis = duration.as_millis();
    for (unit, scale) in [
        ("d", 86_400_000),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1_000),
    ] {
        if millis >= scale && millis.is_multiple_of(scale) {
            return format!("{}{unit}", millis / scale);
        }
    }
    format!("{millis}ms")
}

/// The secret fields of an `mcp` instance, with where each sits in a spec's `auth`.
const CREDENTIALS: &[(&str, &[&str])] = &[
    ("bearer_token", &["bearer"]),
    ("basic.password", &["basic", "password"]),
    ("oauth.client_secret", &["oauth", "client_secret"]),
];

/// The spec of the `mcp` instance `view`, with each stored credential as a reference to its secret.
pub(crate) fn spec_of_view(view: &InstanceView) -> Result<ToolsetSpec, ToolsetError> {
    let text = |key: &str| get(&view.settings, key).and_then(Value::as_str);
    let reference = |key: &str| {
        view.secrets_set
            .contains(key)
            .then(|| secret_path(view.owner.as_ref(), view.id, key).ok())
            .flatten()
            .map(|path| json!({ "secret": path.as_str() }))
    };
    let mut spec = Map::new();
    if let Some(url) = text("url") {
        spec.insert("url".to_owned(), url.into());
    }
    match text("auth_method").unwrap_or("none") {
        "bearer" => {
            if let Some(token) = reference("bearer_token") {
                spec.insert("auth".to_owned(), json!({ "bearer": token }));
            }
        }
        "basic" => {
            let mut basic = Map::new();
            if let Some(username) = text("basic.username") {
                basic.insert("username".to_owned(), username.into());
            }
            if let Some(password) = reference("basic.password") {
                basic.insert("password".to_owned(), password);
            }
            spec.insert("auth".to_owned(), json!({ "basic": basic }));
        }
        "oauth" => {
            let mut oauth = Map::new();
            if let Some(id) = text("oauth.client_id") {
                oauth.insert("client_id".to_owned(), id.into());
            }
            if let Some(secret) = reference("oauth.client_secret") {
                oauth.insert("client_secret".to_owned(), secret);
            }
            if let Some(scopes) = get(&view.settings, "oauth.scopes") {
                oauth.insert("scopes".to_owned(), scopes.clone());
            }
            spec.insert("auth".to_owned(), json!({ "oauth": oauth }));
        }
        _ => {}
    }
    for key in ["insecure", "deadline", "parallel", "skills"] {
        if let Some(value) = get(&view.settings, key) {
            spec.insert(key.to_owned(), value.clone());
        }
    }
    ToolsetSpec::from_json(&Value::Object(spec).to_string())
}

/// The settings that make `spec`. `existing` is the `mcp` instance the spec replaces, if any: a
/// credential that refers to one of its own secrets is kept as it is, and every other secret
/// field the spec doesn't use is cleared.
///
/// # Errors
///
/// The key and the reason, for a spec that isn't a remote server's, or a credential that is
/// neither a string nor a reference to the instance's own secret.
pub(crate) fn settings_of_spec(
    spec: &ToolsetSpec,
    existing: Option<&InstanceView>,
) -> Result<Settings, ToolsetError> {
    let invalid = |key: KeyPath, reason: &str| ToolsetError {
        key,
        reason: reason.to_owned(),
    };
    for (key, present) in [
        ("command", spec.command.is_some()),
        ("args", spec.args.is_some()),
        ("env", spec.env.is_some()),
        ("fields", spec.fields.is_some()),
        ("idle_stop", spec.idle_stop.is_some()),
        ("sandbox", spec.sandbox.is_some()),
        ("unsandboxed", spec.unsandboxed.is_some()),
    ] {
        if present {
            return Err(invalid(
                KeyPath::root().key(key),
                "not allowed on a remote MCP server: a stdio server is a `[toolset.<name>]` \
                 table of doozers.toml, and its instances are made in the web UI",
            ));
        }
    }
    let mut values = Value::Object(Map::new());
    let mut kept = BTreeSet::new();
    let url = spec.url.as_deref().ok_or_else(|| {
        invalid(
            KeyPath::root().key("url"),
            "set `url`: the address of the MCP server",
        )
    })?;
    set(&mut values, "url", url.into());
    // A credential: the value, or the reference to the instance's own stored secret.
    let credential = |values: &mut Value,
                      kept: &mut BTreeSet<String>,
                      setting: &str,
                      key: KeyPath,
                      value: Option<&toml::Value>|
     -> Result<(), ToolsetError> {
        let Some(value) = value else { return Ok(()) };
        let own = existing.and_then(|view| secret_path(view.owner.as_ref(), view.id, setting).ok());
        match value {
            toml::Value::String(text) => set(values, setting, text.as_str().into()),
            other
                if own.is_some()
                    && other
                        .as_table()
                        .filter(|table| table.len() == 1)
                        .and_then(|table| table.get("secret")?.as_str())
                        == own.as_ref().map(|path| path.as_str()) =>
            {
                kept.insert(setting.to_owned());
            }
            _ => {
                let own = own.map_or_else(
                    || "the credential itself".to_owned(),
                    |path| {
                        format!(
                            "the credential itself, or {{ secret = \"{path}\" }} for the one stored"
                        )
                    },
                );
                return Err(ToolsetError {
                    key,
                    reason: format!("must be {own}"),
                });
            }
        }
        Ok(())
    };
    let auth = spec.auth.as_ref().and_then(toml::Value::as_table);
    let mut method = "none";
    if let Some(auth) = auth {
        let at = KeyPath::root().key("auth");
        if let Some(bearer) = auth.get("bearer") {
            method = "bearer";
            credential(
                &mut values,
                &mut kept,
                "bearer_token",
                at.key("bearer"),
                Some(bearer),
            )?;
        } else if let Some(basic) = auth.get("basic").and_then(toml::Value::as_table) {
            method = "basic";
            if let Some(username) = basic.get("username").and_then(toml::Value::as_str) {
                set(&mut values, "basic.username", username.into());
            }
            credential(
                &mut values,
                &mut kept,
                "basic.password",
                at.key("basic").key("password"),
                basic.get("password"),
            )?;
        } else if let Some(oauth) = auth.get("oauth").and_then(toml::Value::as_table) {
            method = "oauth";
            if let Some(id) = oauth.get("client_id").and_then(toml::Value::as_str) {
                set(&mut values, "oauth.client_id", id.into());
            }
            credential(
                &mut values,
                &mut kept,
                "oauth.client_secret",
                at.key("oauth").key("client_secret"),
                oauth.get("client_secret"),
            )?;
            if let Some(scopes) = oauth.get("scopes").and_then(toml::Value::as_array) {
                let scopes = scopes
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(Value::from)
                    .collect();
                set(&mut values, "oauth.scopes", Value::Array(scopes));
            }
        }
    }
    set(&mut values, "auth_method", method.into());
    if let Some(insecure) = spec.insecure {
        set(&mut values, "insecure", insecure.into());
    }
    if let Some(deadline) = spec.deadline {
        set(&mut values, "deadline", duration_text(deadline.0).into());
    }
    if let Some(parallel) = spec.parallel {
        set(&mut values, "parallel", parallel.into());
    }
    if let Some(skills) = &spec.skills {
        let skills = skills
            .iter()
            .map(|dir| Value::from(dir.to_string_lossy().into_owned()))
            .collect();
        set(&mut values, "skills", Value::Array(skills));
    }
    let clear = CREDENTIALS
        .iter()
        .map(|(setting, _)| (*setting).to_owned())
        .filter(|setting| !kept.contains(setting) && get(&values, setting).is_none())
        .collect();
    Ok(Settings { values, clear })
}

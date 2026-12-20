//! The one-time import of the toolsets as instances in the database (PLAN section 11.2,
//! `Docs/technical/toolsets.md`).
//!
//! On the first start that has this import:
//!
//! - Each stdio `[toolset.<name>]` table becomes the global instance `<name>` of the plugin
//!   `<name>`, so agents' tool names (`<name>__<tool>`) stay as they were. The table's `env`
//!   entries named by a `fields` entry become the instance's values for those fields. A value
//!   written as text goes in the instance's settings, and one written as a reference (to
//!   `secrets.toml` or the environment) goes in the secret store, if the field is a secret. A
//!   reference to a variable the table doesn't declare as a secret field isn't imported, because
//!   its value would be plain text in the settings: a warning says to declare the field. An
//!   `env` entry that is a reference to a secret and that no field declares stays with the plugin
//!   (every instance gets it), and a warning at every start says to declare a field for it.
//!   The instance's data directory moves from `data/toolset/<name>` to `data/toolset/<id>`.
//!
//! At every start, each remote MCP server stored in the `toolsets` table that isn't an instance
//! yet becomes an instance of the built-in `mcp` plugin with the same name. Its bearer token,
//! basic password, and OAuth client secret move from `toolsets/<name>/...` to
//! `instances/<id>/...`, and its users' OAuth tokens from `users/<user>/toolsets/<name>/oauth-token`
//! to `users/<user>/instances/<id>/oauth-token`. A stored server whose name an instance has (a
//! stdio table's, say), and one whose spec can't be read, aren't imported: they stay in the table,
//! are reported ([`NotImported`], and a warning at every start), and are imported by the start
//! after the name is free.
//!
//! The secrets are written before the rows. The marker of the stdio tables (`instances_imported`)
//! goes with their rows in one transaction, and a stored server's row is replaced by its instance
//! in another, so a start that stops in between redoes what wasn't done. What an import replaced is
//! deleted after it: the stored server's old secrets.

use std::collections::BTreeSet;

use doozers_store::{InstanceId, NewInstance, Store, StoredToolset};
use doozers_types::{Kind, Timestamp};
use serde_json::{Map, Value};
use tracing::{info, warn};

use super::credentials::{self, legacy};
use super::spec::duration_text;
use crate::config::{Config, LegacySecrets, ToolsetPlugin, ToolsetSpec};
use crate::instances::settings::{secret_path, secret_text, secrets_root, set};
use crate::paths::DataRoot;
use crate::secrets::{SecretError, SecretPath, SecretProvider};

/// The import failed. Nothing was recorded, so the next start tries again.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    /// The database failed.
    #[error("cannot import the toolsets: {0}")]
    Store(#[from] doozers_store::Error),
    /// The secret store failed.
    #[error("cannot keep the secrets of the toolsets: {0}")]
    Secrets(#[from] SecretError),
    /// A `{ secret }` or `{ env }` reference of a table that has to be imported can't be
    /// resolved. Its value would be lost, so nothing is imported until it is fixed.
    #[error(
        "cannot import the toolsets of doozers.toml: {0}; fix the reference or write the value \
         instead, then start again"
    )]
    Unresolved(String),
}

/// A stored MCP server that wasn't imported, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotImported {
    /// The server's name.
    pub name: String,
    /// Why it isn't an instance, and how to fix that.
    pub reason: String,
}

/// What [`import`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ToolsetImport {
    /// How many instances this start imported: on the first start, always a number; on a later
    /// one, `None` if no stored server was imported.
    pub imported: Option<usize>,
    /// What `doozers.toml` still says that the instances replaced, and the stored servers that
    /// aren't imported, one warning each, for `serve` to log. A stdio table's `env` entry that a
    /// field declares is ignored once the import has run, so those are listed only after it. The
    /// references of `env` are listed with the others ([`Config::legacy_references`]).
    pub warnings: Vec<String>,
    /// The stored MCP servers that aren't instances, for the MCP servers page.
    pub not_imported: Vec<NotImported>,
}

/// The warnings about the `env` of the stdio tables. `after` says the import ran on an earlier
/// start, so the entries that fields declare are ignored now. A reference is left to the warning
/// for references.
fn env_warnings(config: &Config, after: bool) -> Vec<String> {
    let mut warnings = Vec::new();
    if !after {
        return warnings;
    }
    for plugin in config.toolset_plugins.values() {
        let name = &plugin.name;
        warnings.extend(
            plugin
                .field_env
                .iter()
                .filter(|(_, entry)| !entry.reference)
                .map(|(key, _)| {
                    format!(
                        "`[toolset.{name}] env.{key}` in doozers.toml is ignored: the setting \
                         `{key}` is kept on each instance of the plugin `{name}` and changed on \
                         the MCP servers page. Remove it from `env`"
                    )
                }),
        );
    }
    warnings
}

/// Imports the stdio tables if that never happened (recorded in `store`, the secrets in `secrets`;
/// `config` is the loaded `doozers.toml` and `root` the data root) and the stored MCP servers that
/// aren't instances yet, and lists the warnings about what `doozers.toml` and the database still
/// say.
///
/// # Errors
///
/// [`ImportError`] if the database or the secret store fails.
pub async fn import(
    store: &Store,
    secrets: &dyn SecretProvider,
    config: &Config,
    root: &DataRoot,
) -> Result<ToolsetImport, ImportError> {
    let first = !store.instances_imported(Kind::Toolset).await?;
    let mut imported = None;
    if first {
        let mut rows = Vec::new();
        let mut moved_dirs = Vec::new();
        for plugin in config.toolset_plugins.values() {
            let name = plugin.name.as_str();
            let row = store.ensure_instance(Kind::Toolset, name).await?;
            if !row.plugin.is_empty() {
                continue;
            }
            let settings = import_stdio(secrets, plugin, row.id).await?;
            moved_dirs.push((name.to_owned(), row.id));
            rows.push(NewInstance {
                name: name.to_owned(),
                plugin: name.to_owned(),
                settings,
            });
        }
        // The directories move before the marker is stored: a stop in between redoes the import,
        // and the move skips a directory that already moved.
        move_data_dirs(root, &moved_dirs).await;
        imported = store
            .instances_import(Kind::Toolset, rows, Timestamp::now())
            .await?;
    }
    let (stored, not_imported) = import_stored(store, secrets, root).await?;
    delete_orphaned_legacy(store, secrets).await?;
    if stored > 0 || imported.is_some() {
        let total = imported.unwrap_or(0) + stored;
        info!(count = total, "imported the toolsets as instances");
        imported = Some(total);
    }
    let mut warnings = env_warnings(config, !first);
    warnings.extend(not_imported.iter().map(|left| {
        format!(
            "the MCP server `{}` isn't imported: {}",
            left.name, left.reason
        )
    }));
    Ok(ToolsetImport {
        imported,
        warnings,
        not_imported,
    })
}

/// Imports each stored MCP server that no instance has the name of. Returns how many it
/// imported, and the servers it left in the table with the reason.
async fn import_stored(
    store: &Store,
    secrets: &dyn SecretProvider,
    root: &DataRoot,
) -> Result<(usize, Vec<NotImported>), ImportError> {
    let file_secrets = LegacySecrets::new(root.secrets_file());
    let mut imported = 0;
    let mut left = Vec::new();
    for row in store.toolsets().await? {
        let taken = |name: &str| NotImported {
            name: name.to_owned(),
            reason: format!(
                "an instance is already called `{name}`, for example the one that a \
                 `[toolset.{name}]` table in doozers.toml made. Rename that instance on the MCP \
                 servers page (or remove it), then restart Doozers to import this server"
            ),
        };
        let spec = match ToolsetSpec::from_json(&row.spec) {
            Ok(spec) => spec,
            Err(error) => {
                left.push(NotImported {
                    name: row.name.clone(),
                    reason: format!(
                        "its stored spec can't be read ({error}). Add the server again on the MCP \
                         servers page if you still need it"
                    ),
                });
                continue;
            }
        };
        let instance = store.ensure_instance(Kind::Toolset, &row.name).await?;
        if !instance.plugin.is_empty() {
            left.push(taken(&row.name));
            continue;
        }
        let settings = import_remote(secrets, &file_secrets, &row, &spec, instance.id).await?;
        match store
            .toolset_import(&row.name, "mcp", &settings, Timestamp::now())
            .await
        {
            Ok(_) => imported += 1,
            Err(doozers_store::Error::InstanceExists) => {
                clear(secrets, instance.id).await?;
                left.push(taken(&row.name));
                continue;
            }
            Err(error) => return Err(error.into()),
        }
        // What the import replaced goes. A failure only leaves it behind: nothing reads it.
        match legacy::owned(secrets, &row.name).await {
            Ok(paths) => {
                for path in paths {
                    if let Err(error) = secrets.delete(&path).await {
                        warn!(%path, %error, "cannot delete an imported toolset's old secret");
                    }
                }
            }
            Err(error) => {
                warn!(toolset = %row.name, %error, "cannot list an imported toolset's old secrets");
            }
        }
    }
    Ok((imported, left))
}

/// Deletes the secrets that a stored toolset kept under its name (`toolsets/<name>/...` and its
/// users' tokens) when no row of that name is left in the `toolsets` table. An import deletes
/// them after it commits, so a stop in between leaves them behind, and nothing else would ever
/// delete them. A failure only leaves them for the next start.
async fn delete_orphaned_legacy(
    store: &Store,
    secrets: &dyn SecretProvider,
) -> Result<(), ImportError> {
    let kept: BTreeSet<String> = store
        .toolsets()
        .await?
        .into_iter()
        .map(|row| row.name.to_ascii_lowercase())
        .collect();
    let found = match legacy::all(secrets).await {
        Ok(found) => found,
        Err(error) => {
            warn!(%error, "cannot list the old secrets of imported toolsets");
            return Ok(());
        }
    };
    for (name, path) in found {
        if kept.contains(&name) {
            continue;
        }
        match secrets.delete(&path).await {
            Ok(_) => info!(%path, "deleted a secret an imported toolset left behind"),
            Err(error) => warn!(%path, %error, "cannot delete an imported toolset's old secret"),
        }
    }
    Ok(())
}

/// The settings of the instance `id` of the stdio plugin `plugin`, from the table's `env`: the
/// secrets are written to the secret store.
async fn import_stdio(
    secrets: &dyn SecretProvider,
    plugin: &ToolsetPlugin,
    id: InstanceId,
) -> Result<Value, ImportError> {
    clear(secrets, id).await?;
    let mut settings = Map::new();
    for field in &plugin.fields {
        let Some(entry) = plugin.field_env.get(&field.key) else {
            continue;
        };
        if entry.reference && !field.secret {
            // Its value would be plain text in the settings, so it isn't imported, resolved or
            // not.
            warn!(
                "`[toolset.{0}] env.{1}` is a reference, but the field `{1}` isn't a secret, so \
                 its value isn't imported: enter it on the MCP servers page, or declare the \
                 field with `secret = true`",
                plugin.name, field.key,
            );
            continue;
        }
        let value = match &entry.value {
            Ok(value) => value.expose(),
            Err(reason) => return Err(ImportError::Unresolved(reason.clone())),
        };
        if value.trim().is_empty() {
            continue;
        }
        if field.secret {
            put_secret(secrets, id, &field.key, &Value::String(value.to_owned())).await?;
        } else {
            settings.insert(field.key.clone(), Value::String(value.to_owned()));
        }
    }
    Ok(Value::Object(settings))
}

/// The settings of the instance `id` of the `mcp` plugin that the stored toolset `row` was, with
/// its credentials and its users' tokens written to the secret store.
async fn import_remote(
    secrets: &dyn SecretProvider,
    file_secrets: &LegacySecrets,
    row: &StoredToolset,
    spec: &ToolsetSpec,
    id: InstanceId,
) -> Result<Value, ImportError> {
    clear(secrets, id).await?;
    let mut settings = Value::Object(Map::new());
    let mut put = |key: &str, value: Value| set(&mut settings, key, value);
    if let Some(url) = &spec.url {
        put("url", Value::String(url.clone()));
    }
    if spec.insecure == Some(true) {
        put("insecure", Value::Bool(true));
    }
    if let Some(deadline) = spec.deadline {
        put("deadline", Value::String(duration_text(deadline.0)));
    }
    if spec.parallel == Some(true) {
        put("parallel", Value::Bool(true));
    }
    if let Some(skills) = &spec.skills {
        put(
            "skills",
            Value::Array(
                skills
                    .iter()
                    .map(|dir| Value::String(dir.to_string_lossy().into_owned()))
                    .collect(),
            ),
        );
    }
    let auth = spec.auth.as_ref().and_then(toml::Value::as_table);
    let credential = async |key: &str, value: Option<&toml::Value>| {
        let Some(value) = value else { return Ok(false) };
        match legacy_credential(secrets, file_secrets, &row.name, value).await? {
            Some(text) => {
                put_secret(secrets, id, key, &Value::String(text)).await?;
                Ok::<_, ImportError>(true)
            }
            None => {
                warn!(
                    toolset = %row.name,
                    "the credential for `{key}` can't be found, so it isn't imported: enter it on \
                     the MCP servers page",
                );
                Ok(false)
            }
        }
    };
    let mut method = None;
    if let Some(auth) = auth {
        if let Some(bearer) = auth.get("bearer") {
            credential("bearer_token", Some(bearer)).await?;
            method = Some("bearer");
        } else if let Some(basic) = auth.get("basic").and_then(toml::Value::as_table) {
            method = Some("basic");
            if let Some(username) = basic.get("username").and_then(toml::Value::as_str) {
                put("basic.username", Value::String(username.to_owned()));
            }
            credential("basic.password", basic.get("password")).await?;
        } else if let Some(oauth) = auth.get("oauth").and_then(toml::Value::as_table) {
            method = Some("oauth");
            if let Some(client_id) = oauth.get("client_id").and_then(toml::Value::as_str) {
                put("oauth.client_id", Value::String(client_id.to_owned()));
            }
            credential("oauth.client_secret", oauth.get("client_secret")).await?;
            if let Some(scopes) = oauth.get("scopes").and_then(toml::Value::as_array) {
                put(
                    "oauth.scopes",
                    Value::Array(
                        scopes
                            .iter()
                            .filter_map(toml::Value::as_str)
                            .map(|scope| Value::String(scope.to_owned()))
                            .collect(),
                    ),
                );
            }
        }
    }
    if let Some(method) = method {
        put("auth_method", Value::String(method.to_owned()));
    }
    // Each user's tokens move with the instance.
    for (user, from) in legacy::user_tokens(secrets, &row.name).await? {
        let Some(tokens) = secrets.get(&from).await? else {
            continue;
        };
        match credentials::user_token_path(&user, id) {
            Ok(to) => {
                secrets.put(&to, &tokens, Some(&user)).await?;
            }
            Err(reason) => warn!(toolset = %row.name, %reason, "a user's tokens aren't imported"),
        }
    }
    Ok(settings)
}

/// What a stored credential is: the text it was written as, the secret it referred to in the
/// secret store, or the value in `secrets.toml` it referred to. `None` if it is gone.
async fn legacy_credential(
    secrets: &dyn SecretProvider,
    file_secrets: &LegacySecrets,
    name: &str,
    value: &toml::Value,
) -> Result<Option<String>, ImportError> {
    let reference = match value {
        toml::Value::String(text) => return Ok(Some(text.clone())),
        other => other.get("secret").and_then(toml::Value::as_str),
    };
    let Some(reference) = reference else {
        return Ok(None);
    };
    if reference.starts_with("toolsets/") {
        if let Ok(path) = SecretPath::new(reference)
            && let Some(secret) = secrets.get(&path).await?
        {
            return Ok(Some(secret.expose().to_owned()));
        }
        return Ok(None);
    }
    // The way before the secret store: a name in `secrets.toml`.
    match file_secrets.get(reference) {
        Ok(secret) => Ok(Some(secret.expose().to_owned())),
        Err(reason) => {
            warn!(toolset = %name, %reason, "cannot import a credential from secrets.toml");
            Ok(None)
        }
    }
}

/// Deletes what an interrupted import left under the instance's secret paths: it isn't what the
/// table says now.
async fn clear(secrets: &dyn SecretProvider, id: InstanceId) -> Result<(), SecretError> {
    if let Some(root) = secrets_root(None, id) {
        for stale in secrets.list(Some(&root)).await? {
            secrets.delete(&stale.path).await?;
        }
    }
    Ok(())
}

/// Stores `value` as the secret field `key` of the instance `id`.
async fn put_secret(
    secrets: &dyn SecretProvider,
    id: InstanceId,
    key: &str,
    value: &Value,
) -> Result<(), SecretError> {
    let path =
        secret_path(None, id, key).map_err(|reason| SecretError::Unavailable(reason.into()))?;
    secrets.put(&path, &secret_text(value), None).await?;
    Ok(())
}

/// Moves each stdio instance's data directory from `data/toolset/<name>` to `data/toolset/<id>`.
/// A directory that isn't there has nothing to move, and one that can't be moved is logged: the
/// instance starts with an empty data directory.
async fn move_data_dirs(root: &DataRoot, moves: &[(String, InstanceId)]) {
    let paths: Vec<_> = moves
        .iter()
        .filter_map(|(name, id)| {
            Some((
                root.plugin_data_dir(Kind::Toolset, name).ok()?,
                root.plugin_data_dir(Kind::Toolset, &id.to_string()).ok()?,
                root.cache_dir()
                    .join("toolsets")
                    .join(format!("{name}.json")),
            ))
        })
        .collect();
    let done = tokio::task::spawn_blocking(move || {
        let mut seen = BTreeSet::new();
        for (from, to, cache) in paths {
            // The tool-list cache is rebuilt by the next start.
            let _ = std::fs::remove_file(cache);
            if !from.is_dir() || !seen.insert(from.clone()) {
                continue;
            }
            if to.exists() {
                warn!(from = %from.display(), to = %to.display(), "cannot move a toolset's data directory: the target exists");
                continue;
            }
            match std::fs::rename(&from, &to) {
                Ok(()) => info!(from = %from.display(), to = %to.display(), "moved a toolset's data directory"),
                Err(error) => {
                    warn!(from = %from.display(), to = %to.display(), %error, "cannot move a toolset's data directory");
                }
            }
        }
    })
    .await;
    if let Err(error) = done {
        warn!(%error, "cannot move the toolsets' data directories");
    }
}

#[cfg(test)]
mod tests;

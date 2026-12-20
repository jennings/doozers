//! Toolset instances (PLAN sections 7.10 and 11.2): [`ToolsetInstanceHost`], what the
//! [instance manager](crate::instances) needs to keep toolset instances. See
//! `Docs/technical/toolsets.md`.
//!
//! An instance is a row of `instances` of the kind `toolset`, of a plugin:
//!
//! - **`mcp`**, built in: a remote MCP server. Its settings are [`mcp_fields`]: the URL, how the
//!   core authenticates (nothing, a bearer token, basic authentication, or each user's own OAuth
//!   sign-in), and the limits the `[toolset.<name>]` table of a stdio server has too (`deadline`,
//!   `parallel`, `skills`).
//! - **a stdio `[toolset.<name>]` table** of `doozers.toml`: an MCP server the core launches in its
//!   sandbox. The table says what runs and how; its `fields` are the settings an instance fills in,
//!   each an environment variable the instance's own process gets.
//!
//! Running an instance means building its [`ToolsetInstance`], adding it to the running
//! configuration, and starting it in the [`ToolsetHost`], which supervises it: one process or
//! connection per instance, with its own backoff and tool-list cache. Everything on disk is keyed
//! by the instance's id: its data directory `data/toolset/<id>/`, its sandbox spec, its cache entry,
//! and each user's OAuth tokens. A rename moves nothing.
//!
//! The tool names stay `<name>__<tool>`: the name is the instance's name, so a global instance
//! keeps the names the agents already use.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use async_trait::async_trait;
use doozers_store::InstanceId;
use doozers_types::{InstanceField, Kind};
use serde_json::{Map, Value};
use tracing::{info, warn};

use super::credentials;
use super::host::ToolsetHost;
use crate::admin::{PluginControl, PluginRunState, PluginRuntime};
use crate::config::{
    ConfigHash, InstanceName, KeyPath, MCP_TOOLSET, PluginConfig, RemoteContext, Secrets,
    ToolsetError, ToolsetInstance, ToolsetPlugin, ToolsetSpec, instance_hash, remote_toolset,
};
use crate::instances::{
    Candidate, InstanceError, InstanceHost, InstanceManager, ReferenceChange, Rewrite, Settings,
};
use crate::paths::DataRoot;
use crate::registry::Registry;
use crate::rename::{ToolsetGlobs, rewrite_toolset_globs};
use crate::secrets::SecretProvider;

/// The settings of an instance of the built-in `mcp` plugin, a remote MCP server (PLAN section
/// 7.6).
pub fn mcp_fields() -> Vec<InstanceField> {
    vec![
        InstanceField::string("url")
            .label("URL")
            .help("The address of the MCP server's streamable HTTP endpoint.")
            .required(),
        InstanceField::choice("auth_method", ["none", "bearer", "basic", "oauth"])
            .label("Authentication")
            .choice_labels([
                "No authentication",
                "Bearer token",
                "Basic: user name and password",
                "OAuth: each user signs in",
            ])
            .help(
                "How Doozers authenticates to the server: not at all, with one bearer token or \
                 one user name and password for everyone, or with OAuth, where each user signs \
                 in to the server with their own account on the Connections page.",
            )
            .default_value("none"),
        InstanceField::string("bearer_token")
            .label("Bearer token")
            .help("Needed when Authentication is bearer.")
            .secret(),
        InstanceField::string("basic.username")
            .label("User name")
            .help("Needed when Authentication is basic. It can't contain a colon."),
        InstanceField::string("basic.password")
            .label("Password")
            .help("Needed when Authentication is basic.")
            .secret(),
        InstanceField::string("oauth.client_id")
            .label("OAuth client ID")
            .help(
                "For OAuth, the client registered with the server's authorization server. Leave \
                 it blank to register a client when a user first signs in, if the server allows \
                 it.",
            ),
        InstanceField::string("oauth.client_secret")
            .label("OAuth client secret")
            .help("For a confidential client. Needs the client ID.")
            .secret(),
        InstanceField::string_list("oauth.scopes")
            .label("OAuth scopes")
            .help("The scopes to ask for, one per line. Leave it blank for the server's choice."),
        InstanceField::boolean("insecure")
            .label("Allow insecure connections")
            .help("Allows a plain `http` URL to a host other than this machine."),
        InstanceField::duration("deadline")
            .label("Tool call deadline")
            .help("How long one tool call may run, such as `90s`. The default is 5 minutes."),
        InstanceField::boolean("parallel")
            .label("Parallel tools")
            .help("Says every tool of the server is safe to run alongside other tool calls."),
        InstanceField::string_list("skills")
            .label("Skill directories")
            .help("Absolute paths of directories of skills the server offers, one per line."),
    ]
}

/// What a plugin of the toolset kind is.
enum Definition {
    /// The built-in remote MCP server.
    Mcp,
    /// A stdio `[toolset.<name>]` table.
    Stdio(Box<ToolsetPlugin>),
}

/// An instance that doesn't run, and why.
struct Disabled {
    name: InstanceName,
    reason: String,
}

/// The toolset plugins of a core and the host that supervises their instances.
pub struct ToolsetInstanceHost {
    registry: Arc<Registry>,
    host: Arc<ToolsetHost>,
    root: DataRoot,
    secrets: Arc<dyn SecretProvider>,
    /// The instances that don't run, by id: for the admin service, which lists them as failed.
    disabled: Mutex<BTreeMap<InstanceId, Disabled>>,
    /// The manager, for the restart of a disabled instance that the admin service asks for.
    manager: OnceLock<Weak<InstanceManager<Self>>>,
}

impl std::fmt::Debug for ToolsetInstanceHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolsetInstanceHost")
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ToolsetInstanceHost {
    /// A host that runs instances in `host` and the running configuration of `registry`. `root`
    /// holds their data directories, and `secrets` their users' OAuth tokens.
    pub fn new(
        registry: Arc<Registry>,
        host: Arc<ToolsetHost>,
        root: DataRoot,
        secrets: Arc<dyn SecretProvider>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            host,
            root,
            secrets,
            disabled: Mutex::default(),
            manager: OnceLock::new(),
        })
    }

    /// Tells the host its manager, which restarts a disabled instance when the admin service
    /// asks. Called once, after [`InstanceManager::start`].
    pub fn bind(&self, manager: &Arc<InstanceManager<Self>>) {
        let _ = self.manager.set(Arc::downgrade(manager));
    }

    fn definition(&self, plugin: &str) -> Result<Definition, String> {
        // The built-in plugin comes first. A stdio table can't take its name.
        if plugin.eq_ignore_ascii_case(MCP_TOOLSET) {
            return Ok(Definition::Mcp);
        }
        let config = self.registry.config();
        if let Some(table) = config
            .toolset_plugins
            .values()
            .find(|table| table.name.as_str().eq_ignore_ascii_case(plugin))
        {
            return Ok(Definition::Stdio(Box::new(table.clone())));
        }
        Err(format!(
            "there is no toolset plugin `{plugin}`: it isn't built in and doozers.toml has no \
             `[toolset.{plugin}]` table"
        ))
    }

    /// The running instance `id` called `candidate.name`.
    fn build(&self, id: InstanceId, candidate: &Candidate) -> Result<ToolsetInstance, String> {
        // A global instance is one an admin made, so nothing limits the addresses it reaches. A
        // user's own instance gets `CoreConfig::addresses_for(owner)`.
        let addresses = self.registry.config().core.addresses_for(None);
        let redacted =
            PluginConfig::from_settings(candidate.settings.clone(), candidate.secret_paths.clone())
                .redacted();
        match self.definition(&candidate.plugin)? {
            Definition::Mcp => {
                let spec = mcp_spec(&candidate.settings)?;
                let hash = instance_hash(&ConfigHash::of(&toml::Table::new()), &redacted);
                let secrets = Secrets::default();
                remote_toolset(
                    &RemoteContext {
                        root: &self.root,
                        secrets: &secrets,
                        env: &|_| None,
                    },
                    id,
                    candidate.name.as_str(),
                    &spec,
                    addresses,
                    hash,
                )
                .map_err(|error| refusal(&error))
            }
            Definition::Stdio(plugin) => {
                let values: BTreeMap<String, String> = candidate
                    .settings
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                    .collect();
                let hash = instance_hash(&plugin.config_hash, &redacted);
                Ok(plugin.instance(id, candidate.name.clone(), &values, addresses, hash))
            }
        }
    }
}

/// The value at the dotted `key` of `settings`.
fn get<'v>(settings: &'v Value, key: &str) -> Option<&'v Value> {
    key.split('.')
        .try_fold(settings, |at, name| at.as_object()?.get(name))
}

/// The spec of the remote server `settings` describes: the settings of an `mcp` instance in the
/// shape of a `[toolset.<name>]` table, with the credentials as values. A refusal names the
/// setting it is about first, `<key>: <reason>`.
fn mcp_spec(settings: &Value) -> Result<ToolsetSpec, String> {
    let text = |key: &str| {
        get(settings, key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let mut spec = Map::new();
    let url = text("url").ok_or("url: enter the address of the MCP server")?;
    spec.insert("url".to_owned(), url.into());
    let method = text("auth_method").unwrap_or("none");
    match method {
        "none" => {}
        "bearer" => {
            let token = text("bearer_token")
                .ok_or("bearer_token: enter the token for bearer authentication")?;
            spec.insert("auth".to_owned(), serde_json::json!({ "bearer": token }));
        }
        "basic" => {
            let username = text("basic.username")
                .ok_or("basic.username: enter the user name for basic authentication")?;
            let password = get(settings, "basic.password")
                .and_then(Value::as_str)
                .filter(|password| !password.is_empty())
                .ok_or("basic.password: enter the password for basic authentication")?;
            spec.insert(
                "auth".to_owned(),
                serde_json::json!({ "basic": { "username": username, "password": password } }),
            );
        }
        "oauth" => {
            let mut oauth = Map::new();
            if let Some(id) = text("oauth.client_id") {
                oauth.insert("client_id".to_owned(), id.into());
            }
            if let Some(secret) = text("oauth.client_secret") {
                oauth.insert("client_secret".to_owned(), secret.into());
            }
            if let Some(scopes) = get(settings, "oauth.scopes").filter(|scopes| scopes.is_array()) {
                oauth.insert("scopes".to_owned(), scopes.clone());
            }
            spec.insert("auth".to_owned(), serde_json::json!({ "oauth": oauth }));
        }
        other => {
            return Err(format!(
                "auth_method: `{other}` isn't an authentication method"
            ));
        }
    }
    // The box only matters for a plain `http` URL, and counts for no other.
    let plain_http = url
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http:"));
    if plain_http && get(settings, "insecure").and_then(Value::as_bool) == Some(true) {
        spec.insert("insecure".to_owned(), true.into());
    }
    if let Some(deadline) = text("deadline") {
        spec.insert("deadline".to_owned(), deadline.into());
    }
    if get(settings, "parallel").and_then(Value::as_bool) == Some(true) {
        spec.insert("parallel".to_owned(), true.into());
    }
    if let Some(skills) = get(settings, "skills").filter(|skills| skills.is_array()) {
        spec.insert("skills".to_owned(), skills.clone());
    }
    ToolsetSpec::from_json(&Value::Object(spec).to_string()).map_err(|error| refusal_text(&error))
}

/// The key of the setting that the key of a spec names.
fn setting_key(key: &KeyPath) -> String {
    let key = key.to_string();
    match key.as_str() {
        "auth.bearer" => "bearer_token".to_owned(),
        "auth.basic" => "basic.username".to_owned(),
        "auth.basic.username" => "basic.username".to_owned(),
        "auth.basic.password" => "basic.password".to_owned(),
        "auth.oauth.client_id" => "oauth.client_id".to_owned(),
        "auth.oauth.client_secret" => "oauth.client_secret".to_owned(),
        other if other.starts_with("auth.oauth.scopes") => "oauth.scopes".to_owned(),
        other if other.starts_with("skills") => "skills".to_owned(),
        other if ["url", "insecure", "deadline", "parallel"].contains(&other) => other.to_owned(),
        _ => String::new(),
    }
}

/// `error` as the reason of a refusal, `<setting>: <reason>`.
fn refusal_text(error: &ToolsetError) -> String {
    match setting_key(&error.key).as_str() {
        "" => error.reason.clone(),
        key => format!("{key}: {}", error.reason),
    }
}

fn refusal(error: &ToolsetError) -> String {
    refusal_text(error)
}

#[async_trait]
impl InstanceHost for ToolsetInstanceHost {
    fn kind(&self) -> Kind {
        Kind::Toolset
    }

    fn plugins(&self) -> Vec<String> {
        self.registry
            .config()
            .plugins()
            .into_iter()
            .filter(|plugin| plugin.kind == Kind::Toolset)
            .map(|plugin| plugin.name.to_string())
            .collect()
    }

    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        Ok(match self.definition(plugin)? {
            Definition::Mcp => mcp_fields(),
            Definition::Stdio(table) => table.fields,
        })
    }

    fn check(&self, candidate: &Candidate) -> Result<(), String> {
        // A stdio server is checked when it is launched. A remote one is built now, which checks
        // its address and credentials.
        self.build(InstanceId::new(0), candidate).map(drop)
    }

    fn refused_key(&self, plugin: &str, reason: &str) -> String {
        if !matches!(self.definition(plugin), Ok(Definition::Mcp)) {
            return String::new();
        }
        mcp_fields()
            .into_iter()
            .find(|field| reason.starts_with(&format!("{}: ", field.key)))
            .map(|field| field.key)
            .unwrap_or_default()
    }

    fn adjust(
        &self,
        plugin: &str,
        previous: Option<&Value>,
        input: &mut Settings,
    ) -> Result<(), InstanceError> {
        match self.definition(plugin) {
            Ok(Definition::Mcp) => auth::adjust(previous, input),
            _ => Ok(()),
        }
    }

    async fn changed(&self, id: InstanceId, plugin: &str, previous: &Value, current: &Value) {
        if matches!(self.definition(plugin), Ok(Definition::Mcp))
            && auth::drops_tokens(previous, current)
            && let Err(error) = credentials::delete_tokens(self.secrets.as_ref(), id).await
        {
            warn!(instance = %id, %error, "cannot delete the users' tokens of a changed toolset");
        }
    }

    async fn start(&self, id: InstanceId, candidate: &Candidate) -> Result<(), String> {
        let instance = self.build(id, candidate)?;
        let name = instance.name.clone();
        let live = self.registry.live_config();
        match self.registry.config().toolsets.get(&name).map(|t| t.id) {
            Some(other) if other != id => {
                return Err(format!(
                    "another instance of the toolset kind already runs as `{name}`"
                ));
            }
            Some(_) => live
                .replace_toolset(instance.clone())
                .map(drop)
                .map_err(|error| error.to_string())?,
            None => live
                .add_toolset(instance.clone())
                .map(drop)
                .map_err(|error| error.to_string())?,
        }
        if let Err(error) = self.host.add(&instance).await {
            live.remove_toolset(&name);
            return Err(error.to_string());
        }
        lock(&self.disabled).remove(&id);
        Ok(())
    }

    async fn stop(&self, id: InstanceId, name: &InstanceName) {
        self.host.remove(name).await;
        self.registry.live_config().remove_toolset(name);
        lock(&self.disabled).remove(&id);
    }

    async fn disabled(&self, id: InstanceId, name: &InstanceName, reason: &str) {
        self.host.remove(name).await;
        self.registry.live_config().remove_toolset(name);
        lock(&self.disabled).insert(
            id,
            Disabled {
                name: name.clone(),
                reason: reason.to_owned(),
            },
        );
    }

    async fn removed(&self, id: InstanceId) {
        self.host.forget(id);
        if let Err(error) = credentials::delete_tokens(self.secrets.as_ref(), id).await {
            warn!(instance = %id, %error, "cannot delete the users' tokens of a removed toolset");
        }
        let key = id.to_string();
        let paths = self
            .root
            .plugin_data_dir(Kind::Toolset, &key)
            .into_iter()
            .chain(self.root.sandbox_spec_file(Kind::Toolset, &key));
        for path in paths {
            let removed = tokio::task::spawn_blocking({
                let path = path.clone();
                move || {
                    if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    }
                }
            })
            .await;
            match removed {
                Ok(Ok(())) => info!(path = %path.display(), "deleted a removed toolset's files"),
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(Err(error)) => {
                    warn!(path = %path.display(), %error, "cannot delete a removed toolset's files");
                }
                Err(error) => warn!(%error, "cannot delete a removed toolset's files"),
            }
        }
    }

    fn rewrite_references(
        &self,
        agent_toml: &str,
        old: &str,
        new: &str,
    ) -> Result<Rewrite, String> {
        match rewrite_toolset_globs(agent_toml, old, new).map_err(|error| error.to_string())? {
            ToolsetGlobs::Unchanged => Ok(Rewrite::Unchanged),
            ToolsetGlobs::Ambiguous(globs) => Err(format!(
                "these globs match `{old}__` tools without starting with `{old}__`, so they would \
                 stop matching after the rename to {new:?}: {}; rewrite them by hand (for example \
                 to `{old}__*`), then rename the toolset again",
                globs.join(", ")
            )),
            ToolsetGlobs::Rewritten { text, changes } => Ok(Rewrite::Rewritten {
                text,
                changes: changes.len(),
                details: changes
                    .into_iter()
                    .map(|change| ReferenceChange {
                        key: change.key.to_owned(),
                        from: change.from,
                        to: change.to,
                    })
                    .collect(),
            }),
        }
    }
}

/// What the admin service sees of the toolset instances that don't run: each one, `Failed` with
/// the reason. The running ones are the toolset host's.
impl PluginControl for ToolsetInstanceHost {
    fn plugins(&self) -> Vec<PluginRuntime> {
        lock(&self.disabled)
            .values()
            .map(|disabled| PluginRuntime {
                kind: Kind::Toolset,
                instance: disabled.name.clone(),
                binary: None,
                state: PluginRunState::Failed,
                restarts: 0,
                last_error: Some(disabled.reason.clone()),
                version: None,
                requested_grants: None,
                tool_count: None,
            })
            .collect()
    }

    /// Starts the disabled instance `instance` again, in the background: it is validated as at
    /// startup, and stays disabled with a new reason if it can't run.
    fn restart(&self, kind: Kind, instance: &str) -> bool {
        if kind != Kind::Toolset {
            return false;
        }
        let known = lock(&self.disabled)
            .values()
            .any(|disabled| disabled.name.as_str() == instance);
        let Some(manager) = self.manager.get().and_then(Weak::upgrade) else {
            return false;
        };
        if !known {
            return false;
        }
        let name = instance.to_owned();
        tokio::spawn(async move {
            if let Err(error) = manager.restart(&name).await {
                warn!(toolset = %name, %error, "cannot restart a disabled toolset");
            }
        });
        true
    }
}

mod auth;

#[cfg(test)]
mod tests;

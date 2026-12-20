//! Configuration: `doozers.toml` and `agents/<agent>/agent.toml` (PLAN sections 7.7 and 11.2).
//!
//! [`Config::load`] reads and validates everything once, at startup; changes need a restart (PLAN
//! section 1.1), except agents created, edited, or removed in the web UI, which change the running
//! configuration through [`LiveConfig`]. Every problem is a [`ConfigError`] naming the file, the
//! key path, and the reason.
//! Unknown keys in `doozers.toml` and `agent.toml` are ignored and reported
//! ([`Config::unknown_keys`]), except inside an instance's free-form `config` table, which belongs
//! to the component; a recognized key with a value of the wrong type is an error. A
//! `[toolset.<name>]` table with `url` is ignored whatever else it holds, and reported separately
//! ([`Config::ignored_toolset_tables`]): remote toolsets are stored in the database. Credentials
//! aren't in the configuration: they are in the secret store. The `{ secret }` and `{ env }`
//! references and `secrets.toml` of earlier versions are read only to import their values the
//! first time ([`legacy`]), and ignored otherwise ([`Config::legacy_references`]).

mod agent;
mod discovery;
mod doozers;
mod error;
mod hash;
mod instances;
mod legacy;
mod live;
mod model;
mod names;
mod plugin_config;
mod plugins;
mod sandbox;
mod secrets;
#[cfg(test)]
pub(crate) mod test_toolsets;
mod toolset;
mod toolset_fields;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use doozers_types::{AgentId, UserId};
use serde::de::DeserializeOwned;

use crate::paths::DataRoot;

pub use agent::{
    ActiveHours, AgentConfig, AskTo, BusyMode, DEFAULT_APPROVAL_TIMEOUT,
    DEFAULT_MAX_ITERATIONS_JOBS, DEFAULT_MEMORY_CAP, Job, JobPrompt, JobSession, parse_cron,
};
pub use discovery::{discover_plugin, find_program};
pub use doozers::{CoreConfig, DEFAULT_HTTP_LISTEN, Identity, resolve_secret_key_file};
pub(crate) use doozers::{parse_timezone, timezone_options_html};
pub use doozers_types::Kind;
pub use error::{ConfigError, IgnoredToolsetTable, KeyPath, Position, Segment, UnknownKey};
pub use hash::ConfigHash;
pub(crate) use instances::parse_remote_url;
pub use instances::{
    Auth, ChannelInstance, ChannelInstanceRecord, ChannelRuntime, DEFAULT_COMPLETE_CONCURRENCY,
    DEFAULT_COMPLETE_DEADLINE, DEFAULT_DELETE_AFTER, DEFAULT_MAX_BLOB, DEFAULT_SEND_CONCURRENCY,
    DEFAULT_SEND_DEADLINE, DEFAULT_STOP_AFTER, DEFAULT_TOOL_DEADLINE, EnvironmentInstance,
    EnvironmentRuntime, Launch, LegacyAuth, OAuthClientCredentials, ProviderInstance,
    ProviderRuntime, Remote, RemoteAddress, Sandbox, StdioServer, TOOL_USER_PREFIX, TableEnv,
    ToolsetInstance, ToolsetPlugin, ToolsetSpec, ToolsetTransport, UserOAuth, tool_prefix,
};
pub use legacy::{LegacyReference, LegacySecrets, Purpose, ReferenceName};
pub use live::{
    AgentExists, InstanceExists, LiveConfig, NoSuchAgent, NoSuchToolset, RenameToolsetError,
};
pub use model::{ModelRef, USER_PREFIX};
pub use names::{Builtins, Component, InstanceName, MCP_TOOLSET, is_valid_name, plugin_binary};
pub use plugin_config::{PluginConfig, UnresolvedReference};
pub use plugins::{Plugin, PluginLocation, PluginSource};
pub use sandbox::{Grants, NetworkGrant, SandboxSpec, check_grant};
pub use secrets::{MIN_SCRUB_LEN, REDACTED, Secret, scrub};
pub(crate) use toolset::instance_hash;
pub use toolset::{RemoteContext, ToolsetError, remote_toolset};

/// What [`Config::load_with`] needs besides the data root.
#[derive(Clone)]
pub struct LoadOptions<'a> {
    /// The components compiled into this core.
    pub builtins: Builtins,
    /// Looks up an environment variable: the `{ env = "NAME" }` references that the first start
    /// imports, and the `PATH` that plugin binaries and toolset commands are found on.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// The running `doozers` binary, whose directory no grant may write to. `None` skips that
    /// check.
    pub doozers_exe: Option<PathBuf>,
}

impl Default for LoadOptions<'static> {
    /// The v1 built-ins ([`Builtins::V1`]), the process environment, and
    /// [`std::env::current_exe`].
    fn default() -> Self {
        Self {
            builtins: Builtins::V1,
            env: &process_env,
            doozers_exe: std::env::current_exe().ok(),
        }
    }
}

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// The whole validated configuration.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// `[core]`.
    pub core: CoreConfig,
    /// `[provider.<instance>]`, by instance name.
    pub providers: BTreeMap<InstanceName, ProviderInstance>,
    /// `[channel.<instance>]`, by instance name.
    pub channels: BTreeMap<InstanceName, ChannelInstance>,
    /// The channel instances, by name. As loaded, one instance per `[channel.<name>]` table, of
    /// the plugin `<name>`: what the first start imports. After that the channel host replaces
    /// them with the instances stored in the database, and keeps them current as an admin adds,
    /// renames, and removes them, through [`LiveConfig`].
    pub channel_instances: BTreeMap<InstanceName, ChannelInstanceRecord>,
    /// `[environment.<instance>]`, by instance name.
    pub environments: BTreeMap<InstanceName, EnvironmentInstance>,
    /// The toolsets that run: the instances of the toolset kind stored in the database, which the
    /// toolset manager adds through [`LiveConfig`] as it starts them, by instance name. Loading
    /// `doozers.toml` leaves it empty.
    pub toolsets: BTreeMap<InstanceName, ToolsetInstance>,
    /// The toolsets that users own, by owner and instance name: running instances of the toolset
    /// kind whose row has an owner. Only the owner's agents use them. Loading `doozers.toml`
    /// leaves it empty.
    pub user_toolsets: BTreeMap<(UserId, InstanceName), ToolsetInstance>,
    /// The stdio `[toolset.<name>]` tables, which define the plugins that toolset instances are
    /// of, by plugin name.
    pub toolset_plugins: BTreeMap<InstanceName, ToolsetPlugin>,
    /// Every `[toolset.<name>]` table of `doozers.toml` with `url`, in file order.
    ignored_toolsets: Vec<IgnoredToolsetTable>,
    /// Every key of `doozers.toml` and the agents' `agent.toml` files that Doozers doesn't
    /// recognize. They are ignored; the daemon logs each once at startup.
    pub unknown_keys: Vec<UnknownKey>,
    /// `[[routes]]` as written, unvalidated. Routes are managed in the web UI and stored in the
    /// database; these are imported once by [`Routes::open`](crate::routes::Routes::open) and then
    /// only reported.
    pub legacy_routes: Vec<toml::Value>,
    /// `[owner]` as written, unvalidated. Users and their identities are stored in the database;
    /// this is imported once by [`Users::open`](crate::users::Users::open) and then only
    /// reported.
    pub legacy_owner: Option<toml::Value>,
    /// The `auth` of each remote channel and environment plugin's table, by kind and name:
    /// imported once into the web UI's credentials by [`Plugins::open`](crate::plugins::Plugins::open)
    /// and only reported after that. Tables without `auth` have no entry.
    pub legacy_plugin_auth: BTreeMap<(Kind, InstanceName), LegacyAuth>,
    /// Every `{ secret = "name" }` and `{ env = "NAME" }` reference that `doozers.toml` still has,
    /// in file order. The first start imports the value of those in tables that aren't imported
    /// yet, an environment's `config` resolves them at every start, and everything else ignores
    /// them: [`legacy_warnings`](Self::legacy_warnings) has a warning for each.
    pub legacy_references: Vec<LegacyReference>,
    /// The `secrets.toml` of the data root, if there is one. Nothing reads it but the imports of
    /// the tables, and the `config` of environments.
    pub legacy_secrets_file: Option<PathBuf>,
    /// Every `agents/<agent>/agent.toml`, by agent id.
    pub agents: BTreeMap<AgentId, AgentConfig>,
    /// The built-in components this core has, which [`plugins`](Self::plugins) lists.
    builtins: Builtins,
}

impl Config {
    /// Loads and validates the configuration under `root` with the default [`LoadOptions`]: the
    /// v1 built-in components and the process environment.
    ///
    /// # Errors
    ///
    /// The first problem found, as a [`ConfigError`].
    pub fn load(root: &DataRoot) -> Result<Self, ConfigError> {
        Self::load_with(root, &LoadOptions::default())
    }

    /// Loads and validates the configuration under `root`.
    ///
    /// # Errors
    ///
    /// The first problem found, as a [`ConfigError`].
    pub fn load_with(root: &DataRoot, options: &LoadOptions<'_>) -> Result<Self, ConfigError> {
        let file = root.config_file();
        let source = read_file(&file).map_err(|e| match &e.source {
            Some(io) if io.kind() == io::ErrorKind::NotFound => ConfigError::file(
                &file,
                "not found: create it (see the configuration reference in the user guide)",
            ),
            _ => e,
        })?;
        Self::from_source(root, options, &file, &source).map_err(|e| e.located(&file, &source))
    }

    /// Validates `source`, the contents of `file` (`doozers.toml`), and loads everything it refers
    /// to.
    fn from_source(
        root: &DataRoot,
        options: &LoadOptions<'_>,
        file: &Path,
        source: &str,
    ) -> Result<Self, ConfigError> {
        let (mut raw, mut unknown): (doozers::RawDoozers, Vec<KeyPath>) =
            parse_toml_lenient(file, source)?;
        // The same document as plain TOML, for hashing each instance's table as written.
        let document: toml::Table =
            toml::from_str(source).map_err(|e| ConfigError::syntax(file, source, &e))?;
        let hash = |kind: Kind, name: &str| {
            let table = document
                .get(kind.as_str())
                .and_then(|kind| kind.get(name))
                .and_then(toml::Value::as_table);
            ConfigHash::of(table.unwrap_or(&toml::Table::new()))
        };
        let core = raw.core(file, root)?;
        // A table with `url` is a remote toolset, which is stored in the database now: the table
        // is ignored whatever else it holds. The others are stdio servers.
        let mut ignored_toolsets = Vec::new();
        let mut toolset_specs = BTreeMap::new();
        for (name, table) in std::mem::take(&mut raw.toolset) {
            if doozers::is_remote_toolset(&table) {
                ignored_toolsets.push(IgnoredToolsetTable::new(file, source, name));
                continue;
            }
            let path = KeyPath::root()
                .key(Kind::Toolset.as_str())
                .key(name.as_str());
            // A toolset ran a plugin named by `component` before `command` was required.
            if let Some(component) = table.get("component") {
                let binary = format!("doozers-toolset-{}", component.as_str().unwrap_or(&name));
                return Err(ConfigError::at(
                    file,
                    path.key("component"),
                    format!(
                        "a toolset has no component: set `command` to the MCP server's program \
                         instead, e.g. {binary:?} on $PATH or its absolute path"
                    ),
                ));
            }
            let (spec, keys) = parse_value_lenient::<ToolsetSpec>(file, &path, table)?;
            unknown.extend(keys);
            toolset_specs.insert(name, spec);
        }
        ignored_toolsets.sort_by_key(IgnoredToolsetTable::order);
        let legacy_secrets = LegacySecrets::new(root.secrets_file());
        let resolver = legacy::Resolver::new(&legacy_secrets, options.env);

        // Compared case-insensitively within a kind: on a case-insensitive file system (the macOS
        // default), `Libera` and `libera` would share a data directory and pid file. A provider,
        // a channel, an environment, and a toolset may share a name, because each kind has its own
        // directories.
        let mut names: BTreeMap<(Kind, String), &str> = BTreeMap::new();
        let instances = raw
            .provider
            .keys()
            .map(|n| (n, Kind::Provider))
            .chain(raw.channel.keys().map(|n| (n, Kind::Channel)))
            .chain(raw.environment.keys().map(|n| (n, Kind::Environment)))
            .chain(toolset_specs.keys().map(|n| (n, Kind::Toolset)));
        for (name, kind) in instances {
            if let Some(other_name) = names.insert((kind, name.to_ascii_lowercase()), name) {
                return Err(ConfigError::at(
                    file,
                    KeyPath::root().key(kind.as_str()).key(name.as_str()),
                    toolset::name_clash(kind, other_name, name),
                ));
            }
        }

        let ctx = instances::Ctx {
            file,
            root,
            secret_key_file: &core.secret_key_file,
            builtins: &options.builtins,
            resolver: &resolver,
            purpose: Purpose::Import,
            unknown: RefCell::default(),
            legacy_auth: RefCell::default(),
        };
        let mut providers = BTreeMap::new();
        for (name, instance) in std::mem::take(&mut raw.provider) {
            let instance = ctx.provider(&name, instance, hash(Kind::Provider, &name))?;
            providers.insert(instance.name.clone(), instance);
        }
        let mut channels = BTreeMap::new();
        for (name, instance) in std::mem::take(&mut raw.channel) {
            let instance = ctx.channel(&name, instance, hash(Kind::Channel, &name))?;
            channels.insert(instance.name.clone(), instance);
        }
        let mut environments = BTreeMap::new();
        for (name, instance) in std::mem::take(&mut raw.environment) {
            let instance = ctx.environment(&name, instance, hash(Kind::Environment, &name))?;
            environments.insert(instance.name.clone(), instance);
        }
        let mut toolset_plugins = BTreeMap::new();
        for (name, spec) in toolset_specs {
            let plugin = ctx.toolset_plugin(&name, spec, hash(Kind::Toolset, &name))?;
            toolset_plugins.insert(plugin.name.clone(), plugin);
        }

        // Directories holding binaries Doozers runs may be read but not written by any plugin.
        let plugin_refs: Vec<&ToolsetPlugin> = toolset_plugins.values().collect();
        toolset::check_binary_dirs(
            file,
            root,
            options,
            channels.values(),
            environments.values(),
            &plugin_refs,
        )?;

        let environment_names: BTreeSet<&str> =
            environments.keys().map(InstanceName::as_str).collect();
        let (agents, agent_unknown) = load_agents(root, &environment_names)?;

        let legacy_plugin_auth = ctx.legacy_auth.into_inner();
        let legacy_references = resolver.references(file, source);
        // In file order, as they are logged: `doozers.toml`, then each agent's file.
        let mut unknown_keys: Vec<UnknownKey> = unknown
            .into_iter()
            .chain(ctx.unknown.into_inner())
            .map(|key| UnknownKey::new(file, source, key))
            .collect();
        unknown_keys.sort_by_key(UnknownKey::order);
        unknown_keys.extend(agent_unknown);

        // What the import of the tables makes: an instance named like each table, of its plugin.
        let channel_instances = channels
            .values()
            .map(|table| {
                let record = ChannelInstanceRecord::new(
                    table.name.clone(),
                    table.name.clone(),
                    table.component.clone(),
                );
                (table.name.clone(), record)
            })
            .collect();
        Ok(Self {
            core,
            providers,
            channels,
            channel_instances,
            environments,
            toolsets: BTreeMap::new(),
            user_toolsets: BTreeMap::new(),
            toolset_plugins,
            ignored_toolsets,
            unknown_keys,
            legacy_routes: std::mem::take(&mut raw.routes),
            legacy_owner: raw.owner.take(),
            legacy_plugin_auth,
            legacy_references,
            legacy_secrets_file: fs::symlink_metadata(root.secrets_file())
                .is_ok()
                .then(|| root.secrets_file()),
            agents,
            builtins: options.builtins,
        })
    }

    /// The warnings about what `doozers.toml` and `secrets.toml` still have of the old credential
    /// sources, in the order to log them: one for each reference, then one for the file.
    /// `awaiting_import` are the channels whose tables still await the import of their settings
    /// (`Channels::awaiting_import`): their references stay in use, and the warnings don't advise
    /// removing them or `secrets.toml` while any is. Known once the channels have started, which
    /// is when `doozers serve` logs them.
    pub fn legacy_warnings(&self, awaiting_import: &[InstanceName]) -> Vec<String> {
        let mut warnings: Vec<String> = self
            .legacy_references
            .iter()
            .map(|reference| reference.warning(awaiting_import))
            .collect();
        if let Some(file) = &self.legacy_secrets_file {
            warnings.push(legacy::secrets_file_warning(
                file,
                &self.legacy_references,
                awaiting_import,
            ));
        }
        warnings
    }

    /// The running toolset instance `name` that `owner` owns (`None`: the global one).
    pub fn toolset_of(&self, owner: Option<&UserId>, name: &str) -> Option<&ToolsetInstance> {
        match owner {
            None => self.toolsets.get(name),
            Some(owner) => self
                .user_toolsets
                .iter()
                .find(|((user, instance), _)| user == owner && instance.as_str() == name)
                .map(|(_, toolset)| toolset),
        }
    }

    /// The `[toolset.<name>]` tables of `doozers.toml` with `url`, in file order. Loading ignores
    /// them (remote toolsets are stored in the database); `doozers serve` logs each at startup.
    pub fn ignored_toolset_tables(&self) -> &[IgnoredToolsetTable] {
        &self.ignored_toolsets
    }

    /// Validates `source` as the `agent.toml` of an agent `id` that would live in
    /// `agents/<id>/` under `root`, exactly as [`load`](Self::load) validates each agent at
    /// startup: the id as a directory name, every key, the environments against its environment
    /// instances, and job prompt files in the agent's directory. A model's provider isn't
    /// checked: providers change while Doozers runs, and an agent whose model names none loads.
    /// Keys Doozers doesn't recognize are ignored, as at startup.
    /// Reads nothing else and writes nothing; the web UI checks an agent it creates with this
    /// before writing it.
    ///
    /// # Errors
    ///
    /// The first problem found, as a [`ConfigError`] in `agents/<id>/agent.toml` (in
    /// `agents/` for an invalid id).
    pub fn validate_agent(
        &self,
        root: &DataRoot,
        id: &str,
        source: &str,
    ) -> Result<AgentConfig, ConfigError> {
        if !is_valid_name(id) {
            return Err(ConfigError::file(
                &root.agents_dir(),
                names::invalid_name_reason("agent", id),
            ));
        }
        let environments = self.environments.keys().map(InstanceName::as_str).collect();
        agent::parse(id, &root.agents_dir().join(id), source, &environments).map(|(agent, _)| agent)
    }
}

/// Loads every agent: each directory in `agents/` whose name doesn't start with `.`. Files there
/// are ignored. Also returns the keys of their `agent.toml` files that Doozers doesn't recognize,
/// by agent id, then in file order.
fn load_agents(
    root: &DataRoot,
    environments: &BTreeSet<&str>,
) -> Result<(BTreeMap<AgentId, AgentConfig>, Vec<UnknownKey>), ConfigError> {
    let dir = root.agents_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(ConfigError::io(&dir, "list", e)),
    };
    let mut agents = BTreeMap::new();
    let mut unknown = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| ConfigError::io(&dir, "list", e))?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let meta = fs::metadata(&path).map_err(|e| ConfigError::io(&path, "inspect", e))?;
        if !meta.is_dir() {
            continue;
        }
        if !is_valid_name(&name) {
            return Err(ConfigError::file(
                &path,
                names::invalid_name_reason("agent", &name),
            ));
        }
        if !path.join("agent.toml").is_file() {
            return Err(ConfigError::file(
                &path,
                "an agent directory needs an agent.toml",
            ));
        }
        let (agent, keys) = agent::load(&name, &path, environments)?;
        unknown.insert(agent.id.clone(), keys);
        agents.insert(agent.id.clone(), agent);
    }
    Ok((agents, unknown.into_values().flatten().collect()))
}

/// Reads a configuration file as UTF-8.
fn read_file(path: &Path) -> Result<String, ConfigError> {
    let bytes = fs::read(path).map_err(|e| ConfigError::io(path, "read", e))?;
    String::from_utf8(bytes).map_err(|e| {
        let offset = e.utf8_error().valid_up_to();
        let valid = String::from_utf8_lossy(&e.as_bytes()[..offset]);
        ConfigError {
            position: Some(Position::of_offset(&valid, offset)),
            ..ConfigError::file(path, "not valid UTF-8")
        }
    })
}

/// Parses `source` (the contents of `file`) as `T`, tracking the key path of any error. Keys `T`
/// doesn't have are not errors: they are returned, in the order the parser meets them. A key `T`
/// has with a value it can't take is still an error, found whether or not unknown keys come
/// before it. Only the outermost unknown key is returned (not the keys inside an unknown table).
fn parse_toml_lenient<T: DeserializeOwned>(
    file: &Path,
    source: &str,
) -> Result<(T, Vec<KeyPath>), ConfigError> {
    let deserializer =
        toml::Deserializer::parse(source).map_err(|e| ConfigError::syntax(file, source, &e))?;
    let mut unknown = Vec::new();
    let mut record = |path: serde_ignored::Path<'_>| unknown.push(KeyPath::from(&path));
    let value = serde_path_to_error::deserialize(serde_ignored::Deserializer::new(
        deserializer,
        &mut record,
    ))
    .map_err(|e| ConfigError::deserialize(file, source, &e))?;
    Ok((value, unknown))
}

/// Like [`parse_toml_lenient`], for `value`, the value at `path` of `file`: errors and unknown
/// keys are at their full path. An error has no position yet; loading fills it in from the path.
fn parse_value_lenient<T: DeserializeOwned>(
    file: &Path,
    path: &KeyPath,
    value: toml::Value,
) -> Result<(T, Vec<KeyPath>), ConfigError> {
    let mut unknown = Vec::new();
    let mut record = |key: serde_ignored::Path<'_>| unknown.push(path.join(&KeyPath::from(&key)));
    let value =
        serde_path_to_error::deserialize(serde_ignored::Deserializer::new(value, &mut record))
            .map_err(|e: serde_path_to_error::Error<toml::de::Error>| {
                ConfigError::at(
                    file,
                    path.join(&KeyPath::from(e.path())),
                    e.inner().message(),
                )
            })?;
    Ok((value, unknown))
}

#[cfg(test)]
mod tests;

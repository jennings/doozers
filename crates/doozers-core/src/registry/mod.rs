//! The registry (PLAN section 13.3): configured instance names to the trait objects that serve
//! them, the prefixed tool index, the per-agent skill index, and model resolution.
//!
//! [`Registry::from_config`] constructs the built-in channels (PLAN section 4.1) from the
//! configuration. Components built elsewhere (plugin channels and environments by the plugin
//! host, MCP toolsets by the toolset host, providers by the instance manager) are added later with
//! [`Registry::register_channel`], [`Registry::register_environment`],
//! [`Registry::register_toolset`], and [`Registry::register_provider_settings`]; until then a
//! configured instance is [pending](Registry::pending), and a provider is missing. Lookups clone an `Arc`, so callers never hold a lock across an
//! `await`.

mod skills;
pub mod tools;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use doozers_store::Access;
use doozers_types::{AgentId, Channel, Environment, EnvironmentInfo, Provider, Toolset, UserId};
use futures::future::join_all;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::{
    AgentConfig, ChannelInstance, ChannelRuntime, Config, ConfigError, EnvironmentRuntime,
    InstanceName, KeyPath, Kind, LiveConfig, ModelRef, USER_PREFIX, UnknownKey,
};
use crate::core_tools::CoreTool;
use crate::paths::{DataRoot, PathsError};
use crate::providers::ProviderSettings;
use crate::users::UserList;

pub use tools::{
    CORE_TOOLS, ENVIRONMENT_TOOLS, IndexedTool, MAX_TOOL_NAME_CHARS, PREFIX_SEPARATOR, ToolIndex,
    ToolNameError, ToolSnapshot, ToolTarget, is_core_tool, is_environment_tool, prefix_tools,
    prefix_tools_of, prefixed_name, prefixed_name_of,
};

/// A registry operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// The configuration asks for something this build can't provide: a built-in component
    /// that isn't compiled in or not implemented yet, a component config it rejects, or a model
    /// on a provider instance that isn't registered. Names the file and key.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A `register_*` call named an instance that isn't configured with that kind.
    #[error("there is no configured {kind} instance `{name}`")]
    NotConfigured {
        /// The kind registered.
        kind: Kind,
        /// The name given.
        name: InstanceName,
    },
    /// A model names a provider instance that doesn't exist.
    #[error(
        "there is no provider `{0}`: add it on the Model providers page, or change the model that \
         names it"
    )]
    UnknownProvider(InstanceName),
    /// A model names a provider instance that is registered as disabled: its plugin is missing,
    /// or its settings no longer validate.
    #[error("the provider `{name}` is disabled: {reason}")]
    ProviderDisabled {
        /// The provider instance.
        name: InstanceName,
        /// Why it isn't running.
        reason: String,
    },
    /// A model names `my:<name>`, a provider of the agent's owner, that doesn't exist.
    #[error(
        "there is no provider `my:{0}`: add it on the My model providers page, or change the model \
         that names it"
    )]
    UnknownUserProvider(InstanceName),
    /// A model names `my:<name>`, a provider of the agent's owner that is registered as disabled.
    #[error("the provider `my:{name}` is disabled: {reason}")]
    UserProviderDisabled {
        /// The provider instance.
        name: InstanceName,
        /// Why it isn't running.
        reason: String,
    },
    /// A global agent names `my:<name>`: a user's own provider is for that user's agents.
    #[error("a global agent may use only global providers, and `my:{0}` is a user's own provider")]
    UserProviderForGlobalAgent(InstanceName),
    /// A user's agent names a global provider that its owner may not use: an admin limited the
    /// provider to listed users, and the owner isn't one.
    #[error(
        "the owner of this agent may not use the provider `{0}`: an admin limited it to some users"
    )]
    ProviderNotAllowed(InstanceName),
    /// A model names `my:<name>`, but the agent's owner is disabled, and a disabled user's
    /// providers aren't used.
    #[error("the owner of this agent is disabled, so their provider `my:{0}` isn't used")]
    ProviderOwnerDisabled(InstanceName),
    /// The agent lists no models.
    #[error("agent `{0}` has no models")]
    NoModels(AgentId),
    /// An agent's skill directory path couldn't be built.
    #[error(transparent)]
    Paths(#[from] PathsError),
    /// Skill discovery's blocking task failed.
    #[error("skill discovery failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    /// A core tool's name isn't one of [`CORE_TOOLS`].
    #[error(transparent)]
    ToolName(#[from] ToolNameError),
}

impl From<ConfigError> for RegistryError {
    fn from(e: ConfigError) -> Self {
        Self::Config(Box::new(e))
    }
}

/// A model to call: the provider object and the model id it takes.
#[derive(Clone)]
pub struct ResolvedModel {
    /// The provider instance, as written before the `/`.
    pub instance: InstanceName,
    /// The user who owns the provider instance, or `None` for a global one.
    pub provider_owner: Option<UserId>,
    /// The provider registered for it.
    pub provider: Arc<dyn Provider>,
    /// The model id, passed to the provider unchanged.
    pub model: String,
    /// The settings the provider was built from, for the text that mentions them (a provider's
    /// error, scrubbed of its secrets) and the context window its configuration sets. `None` for
    /// a provider registered without them.
    pub settings: Option<Arc<ProviderSettings>>,
    /// Which registration of the instance this is. It changes whenever the instance is registered
    /// again, so what is cached about a model (its info) can tell a provider that was replaced.
    pub generation: u64,
}

impl ResolvedModel {
    /// `text` with the secrets of the provider instance's settings replaced by `<redacted>`.
    pub fn scrub(&self, text: &str) -> String {
        match &self.settings {
            Some(settings) => settings.config.scrub(text),
            None => text.to_owned(),
        }
    }

    /// The provider instance as a model reference writes it: `ollama`, or `my:ollama` for a
    /// user's own.
    pub fn label(&self) -> String {
        match self.provider_owner {
            None => self.instance.to_string(),
            Some(_) => format!("{USER_PREFIX}{}", self.instance),
        }
    }
}

impl fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedModel")
            .field("instance", &self.instance)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// A configured channel, environment, or toolset with no implementation registered yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// Its kind.
    pub kind: Kind,
    /// The instance.
    pub name: InstanceName,
    /// What will provide it.
    pub reason: &'static str,
}

/// A configured `[environment.<instance>]`, as the workspace code sees it: what the config says
/// and what the plugin host last registered. See [`Registry::environments`].
#[derive(Clone)]
#[non_exhaustive]
pub struct EnvironmentEntry {
    /// The instance.
    pub name: InstanceName,
    /// What the model is told about the environment; empty if the config sets none.
    pub description: String,
    /// Stop a workspace after this long without use.
    pub stop_after: Duration,
    /// Delete a workspace after this long without use.
    pub delete_after: Duration,
    /// The JSON Schema of the options a workspace takes ([`EnvironmentInfo::options_schema`]),
    /// as the plugin reported it after its last successful `Configure`. Kept while the plugin is
    /// down; `None` until the first connection.
    pub options_schema: Option<serde_json::Value>,
    /// What the plugin's `Describe` reported it can do, as of its last registration. Kept while
    /// the plugin is down, like the schema; [`Default`] (nothing) until the first connection.
    pub capabilities: EnvironmentCapabilities,
    /// How many times the plugin has connected since the core started: 0 before the first, and
    /// one more after each reconnection. A change means the plugin may have forgotten what
    /// happened while it was away, so whatever was learned from it earlier is worth checking.
    pub connections: u64,
    /// The plugin's client while it is connected; `None` while it is down, starting, or failed.
    pub client: Option<Arc<dyn Environment>>,
}

/// What an environment plugin reported in `Describe` that the core acts on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EnvironmentCapabilities {
    /// The plugin serves [`Environment::relay`]: the core opens a relay for each workspace it
    /// starts, and the workspace has an ssh-agent socket.
    pub ssh_relay: bool,
}

impl EnvironmentCapabilities {
    /// No capabilities beyond the basics, with the SSH relay if `ssh_relay`.
    pub fn new(ssh_relay: bool) -> Self {
        Self { ssh_relay }
    }
}

impl EnvironmentEntry {
    /// Whether the plugin is connected: calls to [`client`](Self::client) can succeed.
    pub fn reachable(&self) -> bool {
        self.client.is_some()
    }
}

impl fmt::Debug for EnvironmentEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvironmentEntry")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("stop_after", &self.stop_after)
            .field("delete_after", &self.delete_after)
            .field("capabilities", &self.capabilities)
            .field("reachable", &self.reachable())
            .field("connections", &self.connections)
            .finish_non_exhaustive()
    }
}

/// What the plugin host registered for one environment instance.
#[derive(Default)]
struct EnvironmentState {
    client: Option<Arc<dyn Environment>>,
    options_schema: Option<serde_json::Value>,
    capabilities: EnvironmentCapabilities,
    connections: u64,
}

type Map<T> = RwLock<BTreeMap<InstanceName, Arc<T>>>;

/// A registered provider and what it was built from.
#[derive(Clone)]
struct ProviderEntry {
    provider: Arc<dyn Provider>,
    /// `None` for a provider registered without settings (a test's fake).
    settings: Option<Arc<ProviderSettings>>,
    generation: u64,
}

/// What a provider instance's name has in the registry: a running provider, or why the instance
/// doesn't run. One map holds both, so a turn never sees the name in neither while one replaces
/// the other.
#[derive(Clone)]
enum ProviderSlot {
    Running(ProviderEntry),
    Disabled(String),
}

/// Every provider instance's slot: the global ones by name, and each user's own by owner and
/// name. A user's `ollama` and the global `ollama` are different providers. The same lock holds
/// who may use each global provider in their own agents, so a turn never sees a provider with
/// the access of the one before it.
#[derive(Default)]
struct Providers {
    global: BTreeMap<InstanceName, ProviderSlot>,
    users: BTreeMap<UserId, BTreeMap<InstanceName, ProviderSlot>>,
    /// The global providers that aren't open to every user, by name. A name that isn't here is
    /// open to everyone.
    access: BTreeMap<InstanceName, Access>,
}

impl Providers {
    fn get(&self, owner: Option<&UserId>, name: &str) -> Option<&ProviderSlot> {
        match owner {
            None => self.global.get(name),
            Some(owner) => self.users.get(owner)?.get(name),
        }
    }

    fn insert(&mut self, owner: Option<&UserId>, name: InstanceName, slot: ProviderSlot) {
        match owner {
            None => self.global.insert(name, slot),
            Some(owner) => self
                .users
                .entry(owner.clone())
                .or_default()
                .insert(name, slot),
        };
    }

    fn remove(&mut self, owner: Option<&UserId>, name: &InstanceName) -> Option<ProviderSlot> {
        match owner {
            None => self.global.remove(name),
            Some(owner) => {
                let slots = self.users.get_mut(owner)?;
                let removed = slots.remove(name);
                if slots.is_empty() {
                    self.users.remove(owner);
                }
                removed
            }
        }
    }

    /// Whether the user agent of `user` may use the global provider `name`.
    fn allows(&self, name: &str, user: &UserId) -> bool {
        self.access
            .get(name)
            .is_none_or(|access| access.allows(user))
    }
}

/// A provider that is running, as a model list offers it: how a model on it is written, and the
/// provider itself.
pub struct ListedProvider {
    /// The provider instance as a model reference writes it: `ollama`, or `my:ollama`.
    pub reference: String,
    /// The provider.
    pub provider: Arc<dyn Provider>,
    /// What it was built from, if it was registered with settings: what scrubs its errors.
    pub settings: Option<Arc<ProviderSettings>>,
}

fn get<T: ?Sized>(map: &Map<T>, name: &str) -> Option<Arc<T>> {
    map.read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
        .cloned()
}

fn all<T: ?Sized>(map: &Map<T>) -> Vec<(InstanceName, Arc<T>)> {
    map.read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(name, item)| (name.clone(), item.clone()))
        .collect()
}

fn insert<T: ?Sized>(map: &Map<T>, name: &InstanceName, item: Arc<T>) -> Option<Arc<T>> {
    map.write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name.clone(), item)
}

/// Configured instances and the objects serving them. Shared as `Arc<Registry>`.
pub struct Registry {
    root: DataRoot,
    config: LiveConfig,
    /// The users and their identities, which the router, the web login, and the time zone and
    /// delivery lookups read.
    users: UserList,
    providers: RwLock<Providers>,
    /// The last [`ProviderEntry::generation`] handed out.
    provider_generations: AtomicU64,
    channels: Map<dyn Channel>,
    toolsets: Map<dyn Toolset>,
    /// The toolsets that users own, by owner and instance name.
    user_toolsets: RwLock<BTreeMap<(UserId, InstanceName), Arc<dyn Toolset>>>,
    environments: RwLock<BTreeMap<InstanceName, EnvironmentState>>,
    /// Counts every change to `environments`: a registration or a withdrawal.
    environment_changes: watch::Sender<u64>,
    tools: ToolIndex,
    /// The core tools' implementations, by name.
    core_tools: RwLock<BTreeMap<String, Arc<dyn CoreTool>>>,
    /// The built-in web channel, typed (it's in `channels` too).
    #[cfg(feature = "channel-web")]
    web: std::sync::OnceLock<Arc<crate::channels::web::WebChannel>>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn names<T: ?Sized>(map: &Map<T>) -> Vec<InstanceName> {
            all(map).into_iter().map(|(name, _)| name).collect()
        }
        f.debug_struct("Registry")
            .field("root", &self.root)
            .field(
                "providers",
                &self
                    .providers
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .global
                    .keys()
                    .collect::<Vec<_>>(),
            )
            .field("channels", &names(&self.channels))
            .field("toolsets", &names(&self.toolsets))
            .field(
                "environments",
                &self
                    .environments
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .keys()
                    .collect::<Vec<_>>(),
            )
            .field("tools", &self.tools.snapshot().len())
            .finish_non_exhaustive()
    }
}

impl Registry {
    /// A registry for `config` with nothing registered. [`from_config`](Self::from_config) is
    /// the daemon's constructor; this one is for tests that register fakes.
    pub fn new(root: DataRoot, config: Arc<Config>) -> Self {
        Self {
            root,
            users: UserList::default(),
            config: LiveConfig::new(config),
            providers: RwLock::default(),
            provider_generations: AtomicU64::new(0),
            channels: RwLock::default(),
            toolsets: RwLock::default(),
            user_toolsets: RwLock::default(),
            environments: RwLock::default(),
            environment_changes: watch::channel(0).0,
            tools: ToolIndex::new(),
            core_tools: RwLock::default(),
            #[cfg(feature = "channel-web")]
            web: std::sync::OnceLock::new(),
        }
    }

    /// Builds every built-in channel `config` configures. Plugin channels and toolsets are left
    /// [pending](Self::pending). Providers are instances stored in the database, which the
    /// instance manager registers ([`register_provider_settings`](Self::register_provider_settings)),
    /// so none exists until it has started; an agent whose model names none still loads.
    ///
    /// # Errors
    ///
    /// [`RegistryError::Config`] naming the `doozers.toml` key (with its line and column) of the
    /// instance at fault.
    pub fn from_config(root: DataRoot, config: Arc<Config>) -> Result<Self, RegistryError> {
        let registry = Self::new(root, config);
        let config = registry.config();
        // Keys the built-in components ignored, under `doozers.toml`'s
        // `[<kind>.<instance>.config]`.
        let mut unknown = Vec::new();
        for instance in config.channels.values() {
            if let ChannelRuntime::BuiltIn = instance.runtime {
                let (channel, keys) =
                    build_channel(&registry, instance).map_err(|(key, reason)| {
                        let path = KeyPath::root()
                            .key("channel")
                            .key(instance.name.as_str())
                            .key(key);
                        registry.doozers_toml_error(path, reason)
                    })?;
                insert(&registry.channels, &instance.name, channel);
                let at = KeyPath::root()
                    .key("channel")
                    .key(instance.name.as_str())
                    .key("config");
                unknown.extend(keys.iter().map(|key| at.join(key)));
            }
        }
        registry.report_unknown_keys(unknown);
        Ok(registry)
    }

    /// Logs the keys that built-in components ignored, once each.
    fn report_unknown_keys(&self, keys: Vec<KeyPath>) {
        if keys.is_empty() {
            return;
        }
        let file = self.root.config_file();
        // Only to give the keys positions; without the file they are logged without one.
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        for key in keys {
            warn!("{}", UnknownKey::new(&file, &source, key));
        }
    }

    /// An error at `key` in `doozers.toml`, with the key's position if the file can be read again
    /// (only on this error path, so loading never keeps the source around).
    fn doozers_toml_error(&self, key: KeyPath, reason: String) -> ConfigError {
        let file = self.root.config_file();
        let error = ConfigError::at(&file, key, reason);
        match std::fs::read_to_string(&file) {
            Ok(source) => error.located(&file, &source),
            Err(_) => error,
        }
    }

    /// The data root.
    pub fn root(&self) -> &DataRoot {
        &self.root
    }

    /// The configuration now: the one the registry was built from, plus the agents created since
    /// ([`live_config`](Self::live_config)). A snapshot; keep it for the work at hand.
    pub fn config(&self) -> Arc<Config> {
        self.config.get()
    }

    /// The shared configuration that agents created at runtime are added to.
    pub fn live_config(&self) -> &LiveConfig {
        &self.config
    }

    /// The users and their identities, shared with the router and the web login.
    pub fn users(&self) -> UserList {
        self.users.clone()
    }

    /// The tool index: the tools every user is offered.
    pub fn tools(&self) -> &ToolIndex {
        &self.tools
    }

    /// The tools a session of `user` is offered now: the index's
    /// [`snapshot`](ToolIndex::snapshot), plus what each [per-user](Toolset::per_user) toolset
    /// lists for `user` (`None`, as in a group session: none of them). A toolset that can't list
    /// the user's tools is logged and offers them none.
    pub async fn tools_for(&self, user: Option<&UserId>) -> Arc<ToolSnapshot> {
        let snapshot = self.tools.snapshot();
        let Some(user) = user else {
            return snapshot;
        };
        let per_user: Vec<_> = self
            .toolsets()
            .into_iter()
            .filter(|(_, toolset)| toolset.per_user())
            .collect();
        if per_user.is_empty() {
            return snapshot;
        }
        let lists = join_all(per_user.iter().map(|(name, toolset)| async move {
            match toolset.user_tools(user).await {
                Ok(tools) => {
                    let (kept, rejected) = prefix_tools(name, tools);
                    for error in &rejected {
                        warn!(toolset = %name, %user, %error, "tool skipped");
                    }
                    kept
                }
                Err(error) => {
                    warn!(toolset = %name, %user, %error, "cannot list the user's tools");
                    Vec::new()
                }
            }
        }))
        .await;
        Arc::new(snapshot.with(lists.into_iter().flatten()))
    }

    /// The tools a session of `agent` is offered now: [`tools_for`](Self::tools_for) `user`, and,
    /// for a user's own agent, the toolsets its owner owns ([`user_tools`](Self::user_tools)),
    /// when `user` is the owner too (what a per-user toolset lists is the user's own). Another
    /// user's toolsets are never offered, and neither are any to a global agent.
    pub async fn tools_for_agent(
        &self,
        agent: &AgentConfig,
        user: Option<&UserId>,
    ) -> Arc<ToolSnapshot> {
        let snapshot = self.tools_for(user).await;
        let Some(owner) = &agent.owner else {
            return snapshot;
        };
        let more = if user == Some(owner) {
            self.user_tools(owner).await
        } else {
            self.tools.owned_tools(owner)
        };
        if more.is_empty() {
            return snapshot;
        }
        Arc::new(snapshot.with(more))
    }

    /// The tools of the toolsets `owner` owns, named `my_<instance>__<tool>`: their index entries,
    /// and what each of their [per-user](Toolset::per_user) toolsets lists for `owner`.
    pub async fn user_tools(&self, owner: &UserId) -> Vec<IndexedTool> {
        let mut tools = self.tools.owned_tools(owner);
        let per_user: Vec<_> = self
            .user_toolsets
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|((user, _), toolset)| user == owner && toolset.per_user())
            .map(|((_, name), toolset)| (name.clone(), toolset.clone()))
            .collect();
        let lists = join_all(per_user.iter().map(|(name, toolset)| async move {
            match toolset.user_tools(owner).await {
                Ok(tools) => {
                    let (kept, rejected) = prefix_tools_of(Some(owner), name, tools);
                    for error in &rejected {
                        warn!(toolset = %name, user = %owner, %error, "tool skipped");
                    }
                    kept
                }
                Err(error) => {
                    warn!(toolset = %name, user = %owner, %error, "cannot list the user's tools");
                    Vec::new()
                }
            }
        }))
        .await;
        tools.extend(lists.into_iter().flatten());
        tools
    }

    /// Registers a core tool: its implementation, and its spec in the tool index (replacing any
    /// earlier tool of that name).
    ///
    /// # Errors
    ///
    /// [`ToolNameError::NotCoreTool`] if its name isn't one of [`CORE_TOOLS`].
    pub fn register_core_tool(&self, tool: Arc<dyn CoreTool>) -> Result<(), ToolNameError> {
        let spec = tool.spec();
        let name = spec.name.clone();
        self.tools.set_core_tool(spec)?;
        self.core_tools
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, tool);
        Ok(())
    }

    /// The implementation of the core tool `name`, if one is registered.
    pub fn core_tool(&self, name: &str) -> Option<Arc<dyn CoreTool>> {
        self.core_tools
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    /// Registers `provider` for the global provider instance `name` with no settings (a fake in a
    /// test), replacing any earlier one. A provider instance is stored in the database, so the
    /// name needs no entry in the configuration.
    pub fn register_provider(&self, name: &InstanceName, provider: Arc<dyn Provider>) {
        self.set_provider(None, name, provider, None);
    }

    /// Registers `provider` for the instance `settings` describes (a user's own if it has an
    /// owner), replacing any earlier one, and keeps the settings it was built from for the agent
    /// loop (scrubbing errors, configured context windows). Each registration gets a generation
    /// of its own.
    pub fn register_provider_settings(
        &self,
        settings: ProviderSettings,
        provider: Arc<dyn Provider>,
    ) {
        let (name, owner) = (settings.name.clone(), settings.owner.clone());
        self.set_provider(owner.as_ref(), &name, provider, Some(Arc::new(settings)));
    }

    /// Withdraws the global provider instance `name`, running or disabled: models on it fail
    /// until it is registered again. Returns the provider, or `None` if none was running.
    pub fn unregister_provider(&self, name: &InstanceName) -> Option<Arc<dyn Provider>> {
        self.take_provider(None, name)
    }

    /// [`unregister_provider`](Self::unregister_provider) for the provider instance `name` that
    /// `owner` owns.
    pub fn unregister_user_provider(
        &self,
        owner: &UserId,
        name: &InstanceName,
    ) -> Option<Arc<dyn Provider>> {
        self.take_provider(Some(owner), name)
    }

    fn take_provider(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
    ) -> Option<Arc<dyn Provider>> {
        let mut providers = self
            .providers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if owner.is_none() {
            providers.access.remove(name);
        }
        match providers.remove(owner, name) {
            Some(ProviderSlot::Running(entry)) => Some(entry.provider),
            _ => None,
        }
    }

    /// Says why the global provider instance `name` doesn't run (`Some`), so a turn on one of its
    /// models fails with the reason, or that it needn't say any more (`None`). A running provider
    /// is withdrawn in the same step, and registering one clears the reason.
    pub fn set_provider_disabled(&self, name: &InstanceName, reason: Option<String>) {
        self.disable_provider(None, name, reason);
    }

    /// Sets who may use the global provider `name` in their own agents: every user, or listed
    /// users. A user agent of anyone else is refused its models ([`RegistryError::ProviderNotAllowed`]),
    /// and the provider isn't offered in the model suggestions of their forms. Global agents use
    /// any global provider, so this never changes what they do. Withdrawing the provider
    /// ([`unregister_provider`](Self::unregister_provider)) forgets it, so a provider that is
    /// registered again needs it set again.
    pub fn set_provider_access(&self, name: &InstanceName, access: Access) {
        let mut providers = self
            .providers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        match access {
            Access::Everyone => providers.access.remove(name),
            listed => providers.access.insert(name.clone(), listed),
        };
    }

    /// [`set_provider_disabled`](Self::set_provider_disabled) for the provider instance `name`
    /// that `owner` owns.
    pub fn set_user_provider_disabled(
        &self,
        owner: &UserId,
        name: &InstanceName,
        reason: Option<String>,
    ) {
        self.disable_provider(Some(owner), name, reason);
    }

    fn disable_provider(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
        reason: Option<String>,
    ) {
        let mut providers = self
            .providers
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        match reason {
            Some(reason) => providers.insert(owner, name.clone(), ProviderSlot::Disabled(reason)),
            None => {
                if matches!(
                    providers.get(owner, name.as_str()),
                    Some(ProviderSlot::Disabled(_))
                ) {
                    providers.remove(owner, name);
                }
            }
        }
    }

    /// Registers `provider` under `name` (a user's own if `owner` is set) with the settings it
    /// was built from, replacing any earlier one and any reason it was disabled. Each
    /// registration gets a generation of its own.
    fn set_provider(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
        provider: Arc<dyn Provider>,
        settings: Option<Arc<ProviderSettings>>,
    ) {
        let generation = self.provider_generations.fetch_add(1, Ordering::Relaxed) + 1;
        self.providers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                owner,
                name.clone(),
                ProviderSlot::Running(ProviderEntry {
                    provider,
                    settings,
                    generation,
                }),
            );
    }

    /// Registers the channel for the configured channel instance `name` (the plugin host's
    /// `RemoteChannel`, or a built-in), replacing (and returning) any earlier one. Consuming its
    /// events is the caller's job.
    ///
    /// # Errors
    ///
    /// [`RegistryError::NotConfigured`] if there is no channel instance `name`: the running
    /// configuration lists them ([`LiveConfig::set_channel_instance`]).
    pub fn register_channel(
        &self,
        name: &InstanceName,
        channel: Arc<dyn Channel>,
    ) -> Result<Option<Arc<dyn Channel>>, RegistryError> {
        self.check_configured(Kind::Channel, name)?;
        Ok(insert(&self.channels, name, channel))
    }

    /// Withdraws the channel registered for the channel instance `name` and returns it. A channel
    /// that goes away this way (the instance was removed, renamed, or disabled) leaves nothing
    /// behind: replies to it fail as the channel being gone, instead of going to a plugin that no
    /// longer runs.
    pub fn unregister_channel(&self, name: &InstanceName) -> Option<Arc<dyn Channel>> {
        self.channels
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name)
    }

    /// Registers the toolset for the configured toolset instance `name`, replacing (and
    /// returning) any earlier one, and loads its tools into the index: subscribes to
    /// [`Toolset::tool_changes`] first, then indexes [`Toolset::list_tools`], then applies every
    /// later list the stream yields (new sessions see them; running ones keep their
    /// snapshot). A failed `list_tools` is logged and keeps the instance's previous tools (none
    /// on first registration) until a change arrives. A [per-user](Toolset::per_user) toolset
    /// gets no tools in the index: each user's are listed for their sessions
    /// ([`tools_for`](Self::tools_for)). Must be called inside a Tokio runtime.
    /// The instance must be in the [live configuration](Self::live_config), so a toolset added at
    /// runtime ([`LiveConfig::add_toolset`](crate::config::LiveConfig::add_toolset)) can be
    /// registered.
    ///
    /// Cancel-safe: nothing changes until `list_tools` has returned, and then the object, its
    /// tools, and its change watcher are installed together without another `await`. Dropping
    /// the future while `list_tools` runs leaves the previous object (and its watcher) in place.
    ///
    /// # Errors
    ///
    /// [`RegistryError::NotConfigured`] if `[toolset.<name>]` doesn't exist.
    pub async fn register_toolset(
        &self,
        name: &InstanceName,
        toolset: Arc<dyn Toolset>,
    ) -> Result<Option<Arc<dyn Toolset>>, RegistryError> {
        self.register_toolset_of(None, name, toolset).await
    }

    /// [`register_toolset`](Self::register_toolset) for the toolset `name` that `owner` owns
    /// (`None`: a global one). A user's tools are in the index under `my_<name>__<tool>`, and only
    /// [`tools_for_agent`](Self::tools_for_agent) offers them, to the owner's agents.
    ///
    /// # Errors
    ///
    /// [`RegistryError::NotConfigured`] if there is no such toolset in the live configuration.
    pub async fn register_toolset_of(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
        toolset: Arc<dyn Toolset>,
    ) -> Result<Option<Arc<dyn Toolset>>, RegistryError> {
        self.check_toolset_configured(owner, name)?;
        if toolset.per_user() {
            // Each user's tools are listed for their sessions ([`Self::tools_for`]).
            let old = self.insert_toolset(owner, name, toolset);
            let generation = self.tools.begin(owner, name);
            self.tools.apply(owner, name, generation, Vec::new());
            return Ok(old);
        }
        let changes = toolset.tool_changes();
        let listed = toolset.list_tools().await;
        let old = self.insert_toolset(owner, name, toolset);
        let generation = self.tools.begin(owner, name);
        match listed {
            Ok(tools) => self.tools.apply(owner, name, generation, tools),
            Err(error) => warn!(toolset = %name, %error, "cannot list the toolset's tools"),
        }
        if let Some(changes) = changes {
            self.tools.watch(owner, name, generation, changes);
        }
        Ok(old)
    }

    fn insert_toolset(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
        toolset: Arc<dyn Toolset>,
    ) -> Option<Arc<dyn Toolset>> {
        match owner {
            None => insert(&self.toolsets, name, toolset),
            Some(owner) => self
                .user_toolsets
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .insert((owner.clone(), name.clone()), toolset),
        }
    }

    /// Removes the toolset registered for instance `name` and withdraws its tools from the
    /// index: sessions started after this don't offer them, and a running session's snapshot
    /// still lists them, but a call to one finds no toolset and fails as unavailable. The
    /// toolset's change watcher is stopped, and an update it still had in flight is dropped.
    /// Returns the object, or `None` if none was registered. The instance's configuration is
    /// untouched; take it out of [`live_config`](Self::live_config) separately.
    pub fn unregister_toolset(&self, name: &InstanceName) -> Option<Arc<dyn Toolset>> {
        self.unregister_toolset_of(None, name)
    }

    /// [`unregister_toolset`](Self::unregister_toolset) for the toolset `name` that `owner` owns
    /// (`None`: a global one).
    pub fn unregister_toolset_of(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
    ) -> Option<Arc<dyn Toolset>> {
        let old = match owner {
            None => self
                .toolsets
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(name),
            Some(owner) => self
                .user_toolsets
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&(owner.clone(), name.clone())),
        };
        self.tools.remove_toolset_of(owner, name);
        old
    }

    /// Registers `client` as the connected plugin of the configured environment instance `name`,
    /// with the `info` it reported after `Configure` and the `capabilities` its `Describe`
    /// reported, replacing any earlier client, schema, and capabilities. The
    /// instance's [`connections`](EnvironmentEntry::connections) count goes up and
    /// [`environment_changes`](Self::environment_changes) notifies. Returns the earlier client.
    ///
    /// # Errors
    ///
    /// [`RegistryError::NotConfigured`] if `[environment.<name>]` doesn't exist.
    pub fn register_environment(
        &self,
        name: &InstanceName,
        client: Arc<dyn Environment>,
        info: EnvironmentInfo,
        capabilities: EnvironmentCapabilities,
    ) -> Result<Option<Arc<dyn Environment>>, RegistryError> {
        self.check_configured(Kind::Environment, name)?;
        let old = {
            let mut states = self
                .environments
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let state = states.entry(name.clone()).or_default();
            state.options_schema = Some(info.options_schema);
            state.capabilities = capabilities;
            state.connections += 1;
            state.client.replace(client)
        };
        self.environment_changes
            .send_modify(|changes| *changes += 1);
        Ok(old)
    }

    /// Withdraws the client of environment instance `name`, which has disconnected: the instance
    /// is no longer [reachable](EnvironmentEntry::reachable), and calls through a client taken
    /// earlier fail as the plugin's connection is gone. Its schema and capabilities stay. Returns the client, or
    /// `None` if none was registered. The instance's configuration is untouched.
    pub fn unregister_environment(&self, name: &InstanceName) -> Option<Arc<dyn Environment>> {
        let old = self
            .environments
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(name)
            .and_then(|state| state.client.take());
        if old.is_some() {
            self.environment_changes
                .send_modify(|changes| *changes += 1);
        }
        old
    }

    fn check_toolset_configured(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
    ) -> Result<(), RegistryError> {
        if self.config().toolset_of(owner, name.as_str()).is_some() {
            Ok(())
        } else {
            Err(RegistryError::NotConfigured {
                kind: Kind::Toolset,
                name: name.clone(),
            })
        }
    }

    fn check_configured(&self, kind: Kind, name: &InstanceName) -> Result<(), RegistryError> {
        let config = self.config();
        let configured = match kind {
            // A provider instance is a row of the database, not of the configuration.
            Kind::Provider => true,
            Kind::Channel => config.channel_instances.contains_key(name),
            Kind::Toolset => config.toolsets.contains_key(name),
            Kind::Environment => config.environments.contains_key(name),
        };
        if configured {
            Ok(())
        } else {
            Err(RegistryError::NotConfigured {
                kind,
                name: name.clone(),
            })
        }
    }

    /// The global provider registered for instance `name`.
    pub fn provider(&self, name: &str) -> Option<Arc<dyn Provider>> {
        self.provider_entry(None, name).map(|entry| entry.provider)
    }

    /// Why `agent_owner`'s agent can't use `model`, if it can't: its provider isn't registered
    /// or is disabled, or it is `my:` and the agent isn't a user's. `None` if it can be served.
    pub fn model_problem(&self, agent_owner: Option<&UserId>, model: &ModelRef) -> Option<String> {
        self.lookup_model(agent_owner, model)
            .err()
            .map(|error| error.to_string())
    }

    /// The provider `model` names for an agent owned by `agent_owner` (`None`: a global agent),
    /// or why it can't be used. A `my:` model is on a provider the agent's owner owns, and a
    /// global agent has no owner to own one.
    fn lookup_model(
        &self,
        agent_owner: Option<&UserId>,
        model: &ModelRef,
    ) -> Result<ProviderEntry, RegistryError> {
        let name = &model.provider;
        let provider_owner = if model.user {
            let Some(owner) = agent_owner else {
                return Err(RegistryError::UserProviderForGlobalAgent(name.clone()));
            };
            if self
                .users
                .get()
                .user(owner)
                .is_some_and(|user| !user.is_active())
            {
                return Err(RegistryError::ProviderOwnerDisabled(name.clone()));
            }
            Some(owner)
        } else {
            None
        };
        let providers = self
            .providers
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let slot = providers.get(provider_owner, name.as_str());
        // Access limits what a user's agent uses of the global providers, never a global agent
        // or a user's own provider.
        if let (false, Some(owner), Some(_)) = (model.user, agent_owner, slot)
            && !providers.allows(name.as_str(), owner)
        {
            return Err(RegistryError::ProviderNotAllowed(name.clone()));
        }
        match slot {
            Some(ProviderSlot::Running(entry)) => Ok(entry.clone()),
            Some(ProviderSlot::Disabled(reason)) if model.user => {
                Err(RegistryError::UserProviderDisabled {
                    name: name.clone(),
                    reason: reason.clone(),
                })
            }
            Some(ProviderSlot::Disabled(reason)) => Err(RegistryError::ProviderDisabled {
                name: name.clone(),
                reason: reason.clone(),
            }),
            None if model.user => Err(RegistryError::UnknownUserProvider(name.clone())),
            None => Err(RegistryError::UnknownProvider(name.clone())),
        }
    }

    fn provider_entry(&self, owner: Option<&UserId>, name: &str) -> Option<ProviderEntry> {
        match self
            .providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(owner, name)
        {
            Some(ProviderSlot::Running(entry)) => Some(entry.clone()),
            _ => None,
        }
    }

    /// The channel registered for instance `name`.
    pub fn channel(&self, name: &str) -> Option<Arc<dyn Channel>> {
        get(&self.channels, name)
    }

    /// The built-in web channel, typed, if `doozers.toml` configures one: its pages
    /// ([`WebApp`](crate::channels::web::WebApp)), approval prompts, and invite and recovery links
    /// need more than [`Channel`].
    #[cfg(feature = "channel-web")]
    pub fn web_channel(&self) -> Option<Arc<crate::channels::web::WebChannel>> {
        self.web.get().cloned()
    }

    /// The toolset registered for instance `name`.
    pub fn toolset(&self, name: &str) -> Option<Arc<dyn Toolset>> {
        get(&self.toolsets, name)
    }

    /// The toolset registered for the instance `name` that `owner` owns (`None`: the global one).
    pub fn toolset_of(&self, owner: Option<&UserId>, name: &str) -> Option<Arc<dyn Toolset>> {
        match owner {
            None => self.toolset(name),
            Some(owner) => self
                .user_toolsets
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|((user, instance), _)| user == owner && instance.as_str() == name)
                .map(|(_, toolset)| toolset.clone()),
        }
    }

    /// The configured environment instance `name`, with its client if it is connected.
    pub fn environment(&self, name: &str) -> Option<EnvironmentEntry> {
        let config = self.config();
        let instance = config.environments.get(name)?;
        let states = self
            .environments
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Some(environment_entry(instance, states.get(name)))
    }

    /// Every configured environment instance, by name, connected or not.
    pub fn environments(&self) -> Vec<EnvironmentEntry> {
        let config = self.config();
        let states = self
            .environments
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        config
            .environments
            .values()
            .map(|instance| environment_entry(instance, states.get(&instance.name)))
            .collect()
    }

    /// A receiver that wakes whenever an environment plugin connects (a registration through
    /// [`register_environment`](Self::register_environment)) or disconnects
    /// ([`unregister_environment`](Self::unregister_environment)). The value only counts the
    /// changes; read [`environments`](Self::environments) to see what is connected.
    pub fn environment_changes(&self) -> watch::Receiver<u64> {
        self.environment_changes.subscribe()
    }

    /// Every registered global provider, by instance name.
    pub fn providers(&self) -> Vec<(InstanceName, Arc<dyn Provider>)> {
        self.providers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .global
            .iter()
            .filter_map(|(name, slot)| match slot {
                ProviderSlot::Running(entry) => Some((name.clone(), entry.provider.clone())),
                ProviderSlot::Disabled(_) => None,
            })
            .collect()
    }

    /// The providers an agent owned by `owner` (`None`: a global agent) may use, running now: the
    /// global ones (for a user's agent, those its owner may use), and, for a user's agent, the
    /// user's own as `my:<name>`.
    pub fn providers_for(&self, owner: Option<&UserId>) -> Vec<ListedProvider> {
        let providers = self
            .providers
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let own = owner.and_then(|owner| providers.users.get(owner));
        let listed = |prefix: &str, slots: &BTreeMap<InstanceName, ProviderSlot>| {
            slots
                .iter()
                .filter_map(|(name, slot)| match slot {
                    ProviderSlot::Running(entry) => Some(ListedProvider {
                        reference: format!("{prefix}{name}"),
                        provider: entry.provider.clone(),
                        settings: entry.settings.clone(),
                    }),
                    ProviderSlot::Disabled(_) => None,
                })
                .collect::<Vec<_>>()
        };
        let mut all = listed("", &providers.global);
        if let Some(owner) = owner {
            all.retain(|provider| providers.allows(&provider.reference, owner));
        }
        if let Some(own) = own {
            all.extend(listed(USER_PREFIX, own));
        }
        all
    }

    /// Every registered channel, by instance name.
    pub fn channels(&self) -> Vec<(InstanceName, Arc<dyn Channel>)> {
        all(&self.channels)
    }

    /// Every registered toolset, by instance name.
    pub fn toolsets(&self) -> Vec<(InstanceName, Arc<dyn Toolset>)> {
        all(&self.toolsets)
    }

    /// Configured channels, environments, and toolsets that nothing has registered yet, by kind
    /// and name, with the part of Doozers that will start them.
    pub fn pending(&self) -> Vec<Pending> {
        let config = self.config();
        let channels = config
            .channel_instances
            .values()
            .filter(|c| self.channel(c.name.as_str()).is_none())
            .map(|c| Pending {
                kind: Kind::Channel,
                name: c.name.clone(),
                reason: match config.channels.get(&c.plugin).map(|table| &table.runtime) {
                    Some(ChannelRuntime::Plugin(_)) => {
                        "registered by the plugin host once the plugin is up"
                    }
                    Some(ChannelRuntime::Remote(_)) => {
                        "registered by the plugin host once it has connected to the plugin"
                    }
                    Some(ChannelRuntime::BuiltIn) => "the built-in channel was not constructed",
                    None => "its plugin isn't defined",
                },
            });
        let environments = config
            .environments
            .values()
            .filter(|e| {
                self.environment(e.name.as_str())
                    .is_none_or(|e| !e.reachable())
            })
            .map(|e| Pending {
                kind: Kind::Environment,
                name: e.name.clone(),
                reason: match e.runtime {
                    EnvironmentRuntime::Plugin(_) => {
                        "registered by the plugin host once the plugin is up"
                    }
                    EnvironmentRuntime::Remote(_) => {
                        "registered by the plugin host once it has connected to the plugin"
                    }
                },
            });
        let toolsets = config
            .toolsets
            .values()
            .filter(|t| self.toolset(t.name.as_str()).is_none())
            .map(|t| Pending {
                kind: Kind::Toolset,
                name: t.name.clone(),
                reason: "registered by the toolset host",
            });
        channels.chain(environments).chain(toolsets).collect()
    }

    /// Logs one line per [pending](Self::pending) instance and a summary of what's registered.
    pub fn log_summary(&self) {
        for pending in self.pending() {
            info!(
                kind = %pending.kind,
                instance = %pending.name,
                reason = pending.reason,
                "instance not started",
            );
        }
        info!(
            providers = self.providers().len(),
            channels = self.channels().len(),
            toolsets = self.toolsets().len(),
            environments = self.environments().iter().filter(|e| e.reachable()).count(),
            tools = self.tools.snapshot().len(),
            pending = self.pending().len(),
            "registry ready",
        );
    }

    /// The provider and model id for `model`, as an agent owned by `agent_owner` (`None`: a
    /// global agent) uses it.
    ///
    /// # Errors
    ///
    /// [`RegistryError::UnknownProvider`] if no provider is registered for its instance, or
    /// [`RegistryError::UnknownUserProvider`] for a `my:` one; a disabled provider, and a `my:`
    /// model of a global agent or of a disabled owner, have errors of their own.
    pub fn resolve_model(
        &self,
        agent_owner: Option<&UserId>,
        model: &ModelRef,
    ) -> Result<ResolvedModel, RegistryError> {
        let entry = self.lookup_model(agent_owner, model)?;
        Ok(ResolvedModel {
            instance: model.provider.clone(),
            provider_owner: if model.user {
                agent_owner.cloned()
            } else {
                None
            },
            provider: entry.provider,
            model: model.model.clone(),
            settings: entry.settings,
            generation: entry.generation,
        })
    }

    /// The model `agent`'s turns use: the first in `models` (v1 has no fallback, PLAN section
    /// 1.1).
    ///
    /// # Errors
    ///
    /// [`RegistryError::NoModels`] or [`RegistryError::UnknownProvider`].
    pub fn agent_model(&self, agent: &AgentConfig) -> Result<ResolvedModel, RegistryError> {
        let model = agent
            .models
            .first()
            .ok_or_else(|| RegistryError::NoModels(agent.id.clone()))?;
        self.resolve_model(agent.owner.as_ref(), model)
    }

    /// The model that writes `agent`'s compaction summaries: `compaction_model`, else the
    /// [`agent_model`](Self::agent_model).
    ///
    /// # Errors
    ///
    /// As [`agent_model`](Self::agent_model).
    pub fn compaction_model(&self, agent: &AgentConfig) -> Result<ResolvedModel, RegistryError> {
        match &agent.compaction_model {
            Some(model) => self.resolve_model(agent.owner.as_ref(), model),
            None => self.agent_model(agent),
        }
    }
}

/// `instance` as the config says and `state` says it is connected.
fn environment_entry(
    instance: &crate::config::EnvironmentInstance,
    state: Option<&EnvironmentState>,
) -> EnvironmentEntry {
    EnvironmentEntry {
        name: instance.name.clone(),
        description: instance.description.clone(),
        stop_after: instance.stop_after,
        delete_after: instance.delete_after,
        options_schema: state.and_then(|state| state.options_schema.clone()),
        capabilities: state.map_or_else(Default::default, |state| state.capabilities),
        connections: state.map_or(0, |state| state.connections),
        client: state.and_then(|state| state.client.clone()),
    }
}

/// A built-in component and the keys of its `config` table that it ignored, or the `doozers.toml`
/// key under the instance table and the reason it can't be built.
type Built<T> = Result<(Arc<T>, Vec<KeyPath>), (&'static str, String)>;

/// Builds a built-in channel; the error is the key under `[channel.<instance>]` and the reason.
/// One arm per built-in component name.
#[cfg_attr(not(feature = "channel-web"), allow(unused_variables))]
fn build_channel(registry: &Registry, instance: &ChannelInstance) -> Built<dyn Channel> {
    match instance.component.as_str() {
        #[cfg(feature = "channel-web")]
        "web" => {
            use crate::channels::web::WebChannel;
            // One at most: two would both serve `/` and the trusted-proxy socket.
            if let Some(first) = registry.web.get() {
                return Err((
                    "component",
                    format!(
                        "only one web channel instance is allowed, and `[channel.{}]` is one",
                        first.instance()
                    ),
                ));
            }
            let web = Arc::new(WebChannel::from_instance(
                instance,
                &registry.config(),
                registry.users(),
            )?);
            registry.web.get_or_init(|| web.clone());
            let unknown = web.config().unknown_keys.clone();
            Ok((web, unknown))
        }
        #[cfg(not(feature = "channel-web"))]
        "web" => Err((
            "component",
            "this doozers was built without the `channel-web` feature".to_owned(),
        )),
        other => Err(("component", format!("no built-in channel {other:?}"))),
    }
}

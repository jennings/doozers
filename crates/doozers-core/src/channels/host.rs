//! [`ChannelHost`]: what the instance manager needs to keep channel instances
//! (`Docs/technical/instances.md`, `Docs/technical/plugin-host.md`).
//!
//! A channel instance runs by being supervised in the [`PluginHost`], which launches its program
//! (or connects to its remote plugin) under the instance's id. The plugin says what an instance's
//! settings are, by its `Describe`, so the host asks each launched or remote plugin once per
//! program ([`refresh`](InstanceHost::refresh)) and keeps the answer. The core adds the settings
//! it applies itself, as a group named `core`, which the plugin never sees:
//!
//! | Key                   | What it does                                                          |
//! | --------------------- | --------------------------------------------------------------------- |
//! | `core.unknown_senders`| What happens to a message from a sender who is nobody's identity      |
//! | `core.max_blob`       | The largest attachment the core fetches from the plugin               |
//! | `core.deadline`       | How long one call to send a message may take                          |
//! | `core.concurrency`    | How many calls to send a message run at once                          |
//!
//! The table of the plugin in `doozers.toml` caps the last three: an instance may ask for less.
//! The web channel is the one instance of the built-in plugin `web`. It is built into the core at
//! startup, with the settings of its table, so it has no settings of its own here, can be
//! restarted but not removed or renamed, and can't be added again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use doozers_store::{Instance, InstanceId, Store};
use doozers_types::{InstanceField, Kind, UserId, check_fields, parse_duration, parse_size};
use futures::FutureExt as _;
use serde_json::Value;
use tracing::{info, warn};

use super::import::complete_import;
use crate::admin::{PluginControl, PluginRuntime};
use crate::config::{
    ChannelInstance, ChannelInstanceRecord, ChannelRuntime, ConfigHash, InstanceName, Plugin,
    PluginConfig, PluginLocation,
};
use crate::instances::{Candidate, InstanceHost, InstanceManager, InstanceStatus, Rewrite};
use crate::plugin_host::{
    ChannelLimits, DescribeInfo, DescribedHook, Launcher, PluginHost, PluginState,
};
use crate::registry::Registry;
use crate::routes::Routes;
use crate::secrets::SecretProvider;
use crate::users::Users;

/// The group of the settings the core applies itself.
pub const CORE: &str = "core";

/// How long a failed `Describe` of a plugin is remembered, so the instances of one broken plugin
/// that start together don't each wait for the same failure.
const FAILURE_MEMORY: Duration = Duration::from_secs(5);

/// The settings the core applies to every instance of a launched or remote channel plugin.
pub fn core_fields() -> Vec<InstanceField> {
    vec![
        InstanceField::choice("core.unknown_senders", ["disabled"])
            .label("Unknown senders")
            .help(
                "What happens to a message from someone who isn't a user's identity. Only \
                 `disabled` exists: the message is dropped, and Doozers logs it. Pairing and open \
                 senders aren't built yet.",
            )
            .default_value("disabled"),
        InstanceField::byte_size("core.max_blob")
            .label("Largest attachment")
            .help(
                "The largest attachment Doozers fetches from the plugin, such as `10 MiB`. The \
                 limit in the plugin's table in doozers.toml is the most you can set.",
            ),
        InstanceField::duration("core.deadline")
            .label("Send deadline")
            .help(
                "How long one call to send a message may take, such as `2m`. A call that takes \
                 longer is sent again. The limit in doozers.toml is the most you can set.",
            ),
        InstanceField::integer("core.concurrency")
            .label("Concurrent sends")
            .help(
                "How many calls to send a message run at once. The limit in doozers.toml is the \
                 most you can set.",
            ),
    ]
}

/// What the host knows about one plugin's settings.
#[derive(Clone)]
struct Described {
    /// What the plugin's program (or address) was when it was asked.
    stamp: Stamp,
    /// The settings it declares, or why they aren't known.
    fields: Result<Vec<InstanceField>, String>,
    /// When it was asked.
    at: Instant,
}

/// What identifies the program or address a plugin was asked about: another one has to be asked
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stamp {
    Binary(Option<(PathBuf, u64, Option<SystemTime>)>),
    Remote(String),
}

/// What identifies the program or address of the plugin the table `table` defines now.
async fn stamp_of(launcher: &Launcher, table: &ChannelInstance) -> Stamp {
    match &table.runtime {
        ChannelRuntime::Remote(remote) => Stamp::Remote(remote.url.to_string()),
        _ => {
            let launcher = launcher.clone();
            let component = table.component.clone();
            let found = tokio::task::spawn_blocking(move || {
                let path = launcher.find_binary(Kind::Channel, &component)?;
                let meta = std::fs::metadata(&path).ok()?;
                Some((path, meta.len(), meta.modified().ok()))
            })
            .await
            .ok()
            .flatten();
            Stamp::Binary(found)
        }
    }
}

/// The channel plugins of this core, their instances, and the plugin host that runs them.
pub struct ChannelHost {
    registry: Arc<Registry>,
    plugins: Arc<PluginHost>,
    store: Store,
    /// Where the secrets of an instance whose settings are imported go.
    secrets: Arc<dyn SecretProvider>,
    /// The routes, whose list names each route's channel by its current name.
    routes: Arc<Routes>,
    /// The users, whose identities linked through a user's channel name the channel by its
    /// current name.
    users: Arc<Users>,
    /// What each plugin declares, by plugin name in lower case.
    described: Arc<Mutex<BTreeMap<String, Described>>>,
    /// Why each instance that isn't started isn't.
    disabled: Mutex<BTreeMap<InstanceId, String>>,
    /// The instances that are built into the core, not supervised.
    builtin: Mutex<BTreeSet<InstanceId>>,
}

impl std::fmt::Debug for ChannelHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelHost").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ChannelHost {
    /// A host that supervises channel instances in `plugins` and lists them in the running
    /// configuration of `registry`. `store` is where the instances are, to name the plugin of one
    /// that can't be started, and `secrets` where the secrets of an instance whose settings are
    /// imported go. `routes` and `users` are read again whenever an instance starts, so a renamed
    /// instance keeps its routes and what was linked through it, and `users` when one is removed.
    pub fn new(
        registry: Arc<Registry>,
        plugins: Arc<PluginHost>,
        store: Store,
        secrets: Arc<dyn SecretProvider>,
        routes: Arc<Routes>,
        users: Arc<Users>,
    ) -> Self {
        Self {
            registry,
            plugins,
            store,
            secrets,
            routes,
            users,
            described: Arc::default(),
            disabled: Mutex::default(),
            builtin: Mutex::default(),
        }
    }

    /// Makes the router's list of routes name each route's channel as it is called now.
    async fn reload_routes(&self) {
        if let Err(error) = self.routes.reload().await {
            warn!(%error, "cannot read the stored routes again after a channel changed");
        }
    }

    /// Makes the router's users name the channel of each identity linked through a user's channel
    /// as it is called now, and drop what was linked through one that is gone.
    async fn reload_users(&self) {
        if let Err(error) = self.users.reload().await {
            warn!(%error, "cannot read the users again after a channel changed");
        }
    }

    /// The plugin host.
    pub fn plugin_host(&self) -> &Arc<PluginHost> {
        &self.plugins
    }

    /// The channel plugin `plugin` (ignoring ASCII case), or why there is none.
    fn plugin(&self, plugin: &str) -> Result<Plugin, String> {
        self.registry
            .config()
            .plugins()
            .into_iter()
            .find(|found| {
                found.kind == Kind::Channel && found.name.as_str().eq_ignore_ascii_case(plugin)
            })
            .ok_or_else(|| {
                format!(
                    "there is no channel plugin `{plugin}`: it isn't built in and doozers.toml \
                     has no `[channel.{plugin}]` table"
                )
            })
    }

    /// The `[channel.<plugin>]` table, which says where the plugin runs and what limits it puts on
    /// its instances.
    fn table(&self, plugin: &str) -> Option<ChannelInstance> {
        self.registry
            .config()
            .channels
            .values()
            .find(|table| table.name.as_str().eq_ignore_ascii_case(plugin))
            .cloned()
    }

    /// What the instance `name` of the user `owner` (`None`: a global instance) is called in the
    /// running core: sessions, routes, the router, and the log call a user's channel
    /// `<owner>:<name>`, so it never meets a global one of the same name.
    fn key_name(owner: Option<&UserId>, name: &InstanceName) -> InstanceName {
        match owner {
            Some(owner) => InstanceName::owned(owner, name),
            None => name.clone(),
        }
    }

    /// The record the running configuration has for the instance called `name` (see
    /// [`key_name`](Self::key_name)) of `plugin`.
    fn record(&self, name: &InstanceName, plugin: &str) -> ChannelInstanceRecord {
        let component = self
            .plugin(plugin)
            .map(|found| found.component)
            .unwrap_or_default();
        let plugin = self.table(plugin).map_or_else(
            || InstanceName::new(plugin).unwrap_or_else(|_| name.clone()),
            |table| table.name,
        );
        ChannelInstanceRecord::new(name.clone(), plugin, component)
    }

    /// Lists every stored instance in the running configuration, before any is started: a route to
    /// one that isn't started is still a route to an instance that exists, and a plugin that is
    /// gone leaves its instances listed.
    pub fn list_instances(&self, instances: &[(InstanceName, String)]) {
        let records = instances
            .iter()
            .map(|(name, plugin)| self.record(name, plugin))
            .collect();
        self.registry.live_config().set_channel_instances(records);
    }

    /// What the supervisor of an instance that awaits its import awaits when the plugin comes up
    /// and answers `Describe`: imports the instance's settings from its table, and remembers
    /// what the plugin declares, as if the plugin had been asked on the instance's start. An
    /// import that can't be done is logged, and the instance keeps running on its table.
    fn imports_when_described(
        &self,
        id: InstanceId,
        name: &str,
        table: &ChannelInstance,
    ) -> DescribedHook {
        let store = self.store.clone();
        let secrets = self.secrets.clone();
        let described = self.described.clone();
        let plugins = self.plugins.clone();
        let (name, table) = (name.to_owned(), table.clone());
        Arc::new(move |info: DescribeInfo| {
            let (store, secrets, described, plugins) = (
                store.clone(),
                secrets.clone(),
                described.clone(),
                plugins.clone(),
            );
            let (name, table) = (name.clone(), table.clone());
            async move {
                // The plugin has answered: asking it again, until it changes, starts nothing.
                plugins.record_channel_plugin(&table, &info).await;
                match complete_import(&store, secrets.as_ref(), id, &table, &info).await {
                    Ok(Some(_)) => {
                        info!(
                            instance = %name,
                            "the plugin answered: the settings of the channel are imported from \
                             doozers.toml",
                        );
                        let stamp = stamp_of(plugins.launcher(), &table).await;
                        lock(&described).insert(
                            table.name.as_str().to_ascii_lowercase(),
                            Described {
                                stamp,
                                fields: info
                                    .instance_fields
                                    .ok_or_else(|| "the plugin declares no settings".to_owned()),
                                at: Instant::now(),
                            },
                        );
                    }
                    Ok(None) => {}
                    Err(reason) => warn!(
                        instance = %name,
                        reason,
                        "cannot import the settings of the channel from doozers.toml yet: it \
                         keeps running on them",
                    ),
                }
            }
            .boxed()
        })
    }

    /// Whether `plugin` is the built-in web channel's.
    fn is_builtin(plugin: &Plugin) -> bool {
        matches!(plugin.location, PluginLocation::BuiltIn)
    }

    /// What identifies the program or address of the plugin the table `table` defines now.
    async fn stamp(&self, table: &ChannelInstance) -> Stamp {
        stamp_of(self.plugins.launcher(), table).await
    }

    /// The limits of an instance with `settings`, within what `table` allows.
    fn limits(table: &ChannelInstance, settings: &Value) -> Result<ChannelLimits, String> {
        let core = settings.get(CORE);
        let get = |name: &str| {
            core.and_then(|core| core.get(name))
                .filter(|v| !v.is_null())
        };
        let max_blob = match get("max_blob") {
            None => table.max_blob,
            Some(value) => {
                let size = match value {
                    Value::String(text) => parse_size(text)?,
                    other => other
                        .as_u64()
                        .ok_or("the largest attachment must be a size")?,
                };
                if size == 0 {
                    return Err("the largest attachment must be more than 0 bytes".to_owned());
                }
                if size > table.max_blob {
                    return Err(format!(
                        "the largest attachment can't be more than {} bytes, the `max_blob` \
                         of the `[channel.{}]` table in doozers.toml",
                        table.max_blob, table.name
                    ));
                }
                size
            }
        };
        let send_deadline = match get("deadline") {
            None => table.deadline,
            Some(value) => {
                let deadline = parse_duration(
                    value
                        .as_str()
                        .ok_or("the send deadline must be a duration")?,
                )?;
                if deadline.is_zero() {
                    return Err("the send deadline must be longer than 0s".to_owned());
                }
                if deadline > table.deadline {
                    return Err(format!(
                        "the send deadline can't be longer than {:?}, the `deadline` of the \
                         `[channel.{}]` table in doozers.toml",
                        table.deadline, table.name
                    ));
                }
                deadline
            }
        };
        let send_concurrency = match get("concurrency") {
            None => table.concurrency,
            Some(value) => {
                let concurrency = value
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("the concurrent sends must be a whole number")?;
                if concurrency == 0 {
                    return Err("the concurrent sends must be at least 1".to_owned());
                }
                if concurrency > table.concurrency {
                    return Err(format!(
                        "the concurrent sends can't be more than {}, the `concurrency` of the \
                         `[channel.{}]` table in doozers.toml",
                        table.concurrency, table.name
                    ));
                }
                concurrency
            }
        };
        Ok(ChannelLimits {
            max_blob,
            send_deadline,
            send_concurrency: send_concurrency as usize,
        })
    }

    /// What the instance called `name` is built from, for the plugin host: the settings without
    /// the core's, and a hash of them that doesn't depend on a secret.
    fn instance_of(
        table: &ChannelInstance,
        name: InstanceName,
        candidate: &Candidate,
        limits: &ChannelLimits,
    ) -> ChannelInstance {
        let mut settings = candidate.settings.clone();
        if let Some(object) = settings.as_object_mut() {
            object.remove(CORE);
        }
        let config = PluginConfig::from_settings(settings, candidate.secret_paths.clone());
        let hash = toml::Table::try_from(config.redacted()).unwrap_or_default();
        let mut instance = table.clone();
        instance.name = name;
        instance.max_blob = limits.max_blob;
        instance.deadline = limits.send_deadline;
        instance.concurrency = u32::try_from(limits.send_concurrency).unwrap_or(u32::MAX);
        instance.config = config;
        instance.config_hash = ConfigHash::of(&hash);
        instance
    }

    /// Stops the instance `id` called `name`. With `forget`, it is being removed for good, and a
    /// remote plugin that is connected is told to delete the state it keeps for it.
    async fn stop_instance(&self, id: InstanceId, name: &InstanceName, forget: bool) {
        self.plugins.remove_channel(id, forget).await;
        lock(&self.disabled).remove(&id);
        lock(&self.builtin).remove(&id);
        self.registry.live_config().remove_channel_instance(name);
    }

    /// The directories and files of the instance `id` that the plugin host keeps: its data
    /// directory, pid file, sandbox spec, and `Describe` cache.
    fn files_of(&self, id: InstanceId) -> Vec<PathBuf> {
        let root = self.registry.root();
        let key = id.to_string();
        let mut files = Vec::new();
        if let Ok(path) = root.plugin_data_dir(Kind::Channel, &key) {
            files.push(path);
        }
        if let Ok(path) = root.pid_file(Kind::Channel, &key) {
            files.push(path);
        }
        if let Ok(path) = root.sandbox_spec_file(Kind::Channel, &key) {
            files.push(path);
        }
        files.push(
            root.cache_dir()
                .join("describe")
                .join(Kind::Channel.as_str())
                .join(format!("{key}.json")),
        );
        files
    }
}

#[async_trait]
impl InstanceHost for ChannelHost {
    fn kind(&self) -> Kind {
        Kind::Channel
    }

    fn plugins(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .registry
            .config()
            .plugins()
            .into_iter()
            .filter(|plugin| plugin.kind == Kind::Channel && !Self::is_builtin(plugin))
            .map(|plugin| plugin.name.to_string())
            .collect();
        names.sort_by_key(|name| name.to_ascii_lowercase());
        names
    }

    fn locked(&self, plugin: &str) -> Option<String> {
        self.plugin(plugin).ok().filter(Self::is_builtin).map(|_| {
            "the web channel is part of Doozers: it can't be removed or renamed".to_owned()
        })
    }

    async fn refresh(&self, plugin: &str) {
        let key = plugin.to_ascii_lowercase();
        let Some(table) = self.table(plugin) else {
            lock(&self.described).remove(&key);
            return;
        };
        if matches!(table.runtime, ChannelRuntime::BuiltIn) {
            return;
        }
        let stamp = self.stamp(&table).await;
        if let Some(known) = lock(&self.described).get(&key)
            && known.stamp == stamp
            && (known.fields.is_ok() || known.at.elapsed() < FAILURE_MEMORY)
        {
            return;
        }
        let fields = match self.plugins.describe_channel_plugin(&table).await {
            Ok(info) => info.instance_fields.ok_or_else(|| {
                "the plugin doesn't declare its settings (`instance_fields` in `Describe`), so \
                 Doozers can't build a form for an instance of it: update the plugin"
                    .to_owned()
            }),
            // A plugin that can't be asked now keeps the instances that run with the settings it
            // declared before: they are supervised, and retried with backoff like any plugin.
            Err(error) => match self.plugins.last_described_channel_plugin(plugin) {
                Some(last) if last.instance_fields.is_some() => {
                    warn!(plugin, %error, "cannot ask the channel plugin what it is; using what it last said");
                    Ok(last.instance_fields.unwrap_or_default())
                }
                _ => Err(format!(
                    "cannot ask the plugin what its settings are: {error}"
                )),
            },
        };
        lock(&self.described).insert(
            key,
            Described {
                stamp,
                fields,
                at: Instant::now(),
            },
        );
    }

    fn retry(&self, plugin: &str) {
        let mut described = lock(&self.described);
        let key = plugin.to_ascii_lowercase();
        if described
            .get(&key)
            .is_some_and(|known| known.fields.is_err())
        {
            described.remove(&key);
        }
    }

    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        let defined = self.plugin(plugin)?;
        if Self::is_builtin(&defined) {
            // The web channel's settings are in doozers.toml and apply at startup.
            return Ok(Vec::new());
        }
        let declared = lock(&self.described)
            .get(&defined.name.as_str().to_ascii_lowercase())
            .map(|described| described.fields.clone())
            .unwrap_or_else(|| {
                Err("the plugin hasn't been asked what its settings are".to_owned())
            })?;
        let mut fields = declared;
        fields.extend(core_fields());
        check_fields(&fields).map_err(|reason| {
            format!(
                "the plugin's settings conflict with the ones Doozers keeps for itself: {reason}"
            )
        })?;
        Ok(fields)
    }

    fn check(&self, candidate: &Candidate) -> Result<(), String> {
        let defined = self.plugin(&candidate.plugin)?;
        if Self::is_builtin(&defined) {
            // The web channel's instance is made by the import, so it is listed already when it
            // is validated at startup; an add of one has no instance yet. It is never a user's.
            let exists = self
                .registry
                .config()
                .channel_instances
                .contains_key(candidate.name.as_str());
            return if candidate.owner.is_none()
                && exists
                && candidate.name.as_str() == defined.name.as_str()
            {
                Ok(())
            } else {
                Err(
                    "there is one web channel, and it is part of Doozers: it can't be added"
                        .to_owned(),
                )
            };
        }
        let table = self.table(&candidate.plugin).ok_or_else(|| {
            format!(
                "there is no `[channel.{}]` table in doozers.toml",
                candidate.plugin
            )
        })?;
        Self::limits(&table, &candidate.settings)?;
        Ok(())
    }

    fn refused_key(&self, _plugin: &str, reason: &str) -> String {
        [
            ("the largest attachment", "core.max_blob"),
            ("the send deadline", "core.deadline"),
            ("the concurrent sends", "core.concurrency"),
        ]
        .iter()
        .find(|(start, _)| reason.starts_with(start))
        .map_or_else(String::new, |(_, key)| (*key).to_owned())
    }

    async fn start(&self, id: InstanceId, candidate: &Candidate) -> Result<(), String> {
        let defined = self.plugin(&candidate.plugin)?;
        let name = Self::key_name(candidate.owner.as_ref(), &candidate.name);
        let record = self.record(&name, &candidate.plugin);
        self.registry.live_config().set_channel_instance(record);
        self.reload_routes().await;
        self.reload_users().await;
        lock(&self.disabled).remove(&id);
        if Self::is_builtin(&defined) {
            return if self.registry.channel(name.as_str()).is_some() {
                lock(&self.builtin).insert(id);
                Ok(())
            } else {
                Err("this doozers was built without the web channel".to_owned())
            };
        }
        let table = self.table(&candidate.plugin).ok_or_else(|| {
            format!(
                "there is no `[channel.{}]` table in doozers.toml",
                candidate.plugin
            )
        })?;
        let limits = Self::limits(&table, &candidate.settings)?;
        let instance = Self::instance_of(&table, name, candidate, &limits);
        let key = self
            .store
            .instance_by_id(id)
            .await
            .map_err(|error| format!("cannot read the instance: {error}"))?
            .ok_or_else(|| "the instance is gone".to_owned())?
            .key;
        self.plugins
            .start_channel(id, key, &table.name, &instance, limits, None)
            .await
    }

    fn forgets_stopped(&self) -> bool {
        true
    }

    async fn forget_stopped(&self, row: &Instance, candidate: &Candidate) {
        let Ok(defined) = self.plugin(&candidate.plugin) else {
            return;
        };
        if Self::is_builtin(&defined) {
            return;
        }
        let Some(table) = self.table(&candidate.plugin) else {
            return;
        };
        let Ok(limits) = Self::limits(&table, &candidate.settings) else {
            return;
        };
        let name = Self::key_name(candidate.owner.as_ref(), &candidate.name);
        let instance = Self::instance_of(&table, name, candidate, &limits);
        self.plugins
            .forget_channel(row.id, row.key, &table.name, &instance)
            .await;
    }

    async fn start_awaiting(&self, row: &Instance) -> Result<(), String> {
        let own = InstanceName::new(row.name.clone())?;
        let name = Self::key_name(row.owner.as_ref(), &own);
        let defined = self.plugin(&row.plugin)?;
        if Self::is_builtin(&defined) {
            return Err("the web channel has no settings to import".to_owned());
        }
        let table = self.table(&row.plugin).ok_or_else(|| {
            format!(
                "there is no `[channel.{}]` table in doozers.toml",
                row.plugin
            )
        })?;
        let record = self.record(&name, &row.plugin);
        self.registry.live_config().set_channel_instance(record);
        self.reload_routes().await;
        self.reload_users().await;
        lock(&self.disabled).remove(&row.id);
        let limits = Self::limits(&table, &Value::Object(serde_json::Map::new()))?;
        // The table's own `config` is what the plugin is configured with, as before the import:
        // its secrets are resolved from where doozers.toml says, and none is in a row.
        let mut instance = table.clone();
        instance.name = name;
        let on_described = self.imports_when_described(row.id, &row.name, &table);
        self.plugins
            .start_channel(
                row.id,
                row.key,
                &table.name,
                &instance,
                limits,
                Some(on_described),
            )
            .await
    }

    async fn stop(&self, id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.stop_instance(id, &Self::key_name(owner, name), false)
            .await;
    }

    async fn stop_removed(&self, id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.stop_instance(id, &Self::key_name(owner, name), true)
            .await;
        // A user's channel takes its routes with it. A global channel's stay, flagged by the
        // routes page, as an admin removed it on purpose and may add it again.
        if owner.is_some() {
            match self.store.routes_remove_instance(id).await {
                Ok(0) => {}
                Ok(_) => self.reload_routes().await,
                Err(error) => {
                    warn!(%error, "cannot delete the routes of a removed channel instance");
                }
            }
            // Removing the instance deleted what was linked through it, so the router must stop
            // resolving senders by it.
            self.reload_users().await;
        }
    }

    async fn removed(&self, id: InstanceId) {
        for path in self.files_of(id) {
            let removed = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(error) = removed
                && error.kind() != std::io::ErrorKind::NotFound
            {
                warn!(path = %path.display(), %error, "cannot delete what a removed channel instance kept");
            }
        }
    }

    async fn disabled(
        &self,
        id: InstanceId,
        owner: Option<&UserId>,
        name: &InstanceName,
        reason: &str,
    ) {
        let name = Self::key_name(owner, name);
        self.plugins.remove_channel(id, false).await;
        lock(&self.disabled).insert(id, reason.to_owned());
        // The instance still exists: routes to it stay valid.
        match self.store.instance_by_id(id).await {
            Ok(Some(row)) => {
                let record = self.record(&name, &row.plugin);
                self.registry.live_config().set_channel_instance(record);
            }
            Ok(None) => {}
            Err(error) => warn!(%error, "cannot read the plugin of a disabled channel instance"),
        }
        self.reload_routes().await;
    }

    fn allows_user_instances(&self) -> bool {
        true
    }

    fn owner_unavailable(&self, owner: &UserId) -> Option<String> {
        match self.registry.users().get().user(owner) {
            Some(user) if user.is_active() => None,
            Some(_) => Some("its owner is disabled".to_owned()),
            None => Some("its owner doesn't exist".to_owned()),
        }
    }

    fn status(&self, id: InstanceId) -> Option<InstanceStatus> {
        if let Some(reason) = lock(&self.disabled).get(&id) {
            return Some(InstanceStatus::Disabled(reason.clone()));
        }
        if lock(&self.builtin).contains(&id) {
            return Some(InstanceStatus::Running);
        }
        let status = self.plugins.channel_status(id)?;
        let error = || status.last_error.clone().unwrap_or_default();
        Some(match &status.state {
            PluginState::Starting => InstanceStatus::Starting,
            PluginState::Running { .. } => InstanceStatus::Running,
            PluginState::BackingOff { until } => InstanceStatus::BackingOff {
                until: *until,
                error: error(),
            },
            PluginState::Failed => InstanceStatus::Failed(error()),
            PluginState::Stopped => InstanceStatus::Disabled("Doozers is stopping".to_owned()),
        })
    }

    fn rewrite_references(&self, _: &str, _: &str, _: &str) -> Result<Rewrite, String> {
        // Agents refer to a channel's name nowhere, and routes and sessions refer to its id.
        Ok(Rewrite::Unchanged)
    }
}

/// What a change to a plugin's connection credentials restarts: the instances of a channel plugin
/// through the instance manager, which starts each again with its settings (and so also tries the
/// ones that failed to start), and the other plugins through the plugin host. For
/// [`Plugins::reconnect_through`](crate::plugins::Plugins::reconnect_through).
pub struct PluginRestarts {
    plugins: Arc<PluginHost>,
    channels: Arc<InstanceManager<ChannelHost>>,
}

impl PluginRestarts {
    /// Restarts through `plugins` and `channels`.
    pub fn new(plugins: Arc<PluginHost>, channels: Arc<InstanceManager<ChannelHost>>) -> Self {
        Self { plugins, channels }
    }
}

impl PluginControl for PluginRestarts {
    fn plugins(&self) -> Vec<PluginRuntime> {
        // The plugin host reports them.
        Vec::new()
    }

    fn restart(&self, kind: Kind, instance: &str) -> bool {
        self.plugins.restart(kind, instance)
    }

    fn restart_plugin(&self, kind: Kind, plugin: &str) -> bool {
        match kind {
            Kind::Channel => {
                let (channels, plugin) = (self.channels.clone(), plugin.to_owned());
                tokio::spawn(async move {
                    if let Err(error) = channels.restart_plugin(&plugin).await {
                        warn!(%plugin, %error, "cannot restart the instances of the channel plugin");
                    }
                });
                true
            }
            _ => self.plugins.restart_plugin(kind, plugin),
        }
    }
}

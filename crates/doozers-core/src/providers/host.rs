//! [`ProviderHost`]: what the instance manager needs to keep provider instances
//! (`Docs/technical/instances.md`, `Docs/technical/plugin-host.md`). A provider instance runs by
//! being registered in the [`Registry`], which agents' models resolve through.
//!
//! A built-in provider is a client of an HTTP API, so starting one launches nothing and stopping
//! one withdraws the registration. An instance of a provider plugin (a `[provider.<plugin>]` table
//! whose component isn't built in) runs by being supervised in the [`PluginHost`], which launches
//! its program, or connects to its remote plugin, and registers its provider when the plugin is
//! up. The plugin host is made after the runtime, which starts the instances, so it is bound later
//! ([`ProviderHost::bind_plugins`]), and the instances of plugins start then
//! ([`InstanceHost::starts_later`], `InstanceManager::start_deferred`). The plugin says what an
//! instance's settings are, by its `Describe`, which the host asks once per program
//! ([`refresh`](InstanceHost::refresh)) and keeps. A plugin's table caps what an instance may use
//! (`deadline`, `concurrency`), and nothing limits the addresses an instance of a plugin reaches:
//! the plugin makes its own connections, within its sandbox. A user's instance doesn't start
//! while its owner is disabled or gone ([`InstanceHost::owner_unavailable`]), so a plugin of
//! theirs doesn't launch or connect, and stops when the owner is disabled.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use async_trait::async_trait;
use doozers_store::{Access, Instance, InstanceId, Store};
use doozers_types::{InstanceField, Kind, UserId, check_fields};
use tracing::warn;

use super::{MediaSource, ProviderSettings, build, extra_setting_keys, instance_fields};
use crate::config::{InstanceName, PluginConfig, ProviderInstance, ProviderRuntime, USER_PREFIX};
use crate::instances::{Candidate, InstanceHost, InstanceStatus, Rewrite};
use crate::net::AddressPolicy;
use crate::plugin_host::{
    Descriptions, PluginHost, PluginState, ProviderLimits, Stamp, remove_instance_files,
};
use crate::registry::Registry;
use crate::rename::rename_model_references;

/// The reason a model gives while the plugin of its instance is starting.
const STARTING: &str = "its plugin is starting";

/// The plugin host an instance of a provider plugin runs in, and where its row is.
struct Binding {
    plugins: Arc<PluginHost>,
    store: Store,
}

/// The provider plugins of this core and the registry their instances run in.
pub struct ProviderHost {
    registry: Arc<Registry>,
    media: Arc<dyn MediaSource>,
    /// Set once, when the plugin host exists.
    binding: OnceLock<Binding>,
    /// What each provider plugin declares.
    described: Descriptions,
    /// Why each plugin instance that isn't started isn't.
    disabled: Mutex<BTreeMap<InstanceId, String>>,
}

impl std::fmt::Debug for ProviderHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderHost").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ProviderHost {
    /// A host that registers providers in `registry`, built to read attachments from `media`. The
    /// instances of provider plugins need [`bind_plugins`](Self::bind_plugins).
    pub fn new(registry: Arc<Registry>, media: Arc<dyn MediaSource>) -> Self {
        Self {
            registry,
            media,
            binding: OnceLock::new(),
            described: Descriptions::default(),
            disabled: Mutex::default(),
        }
    }

    /// Runs the instances of provider plugins in `plugins`. `store` is where the instances' rows
    /// are, for the key a remote plugin keeps an instance's state under. Only the first call
    /// counts. Call [`InstanceManager::start_deferred`](crate::instances::InstanceManager) after
    /// it, to start the instances that waited.
    pub fn bind_plugins(&self, plugins: Arc<PluginHost>, store: Store) {
        let _ = self.binding.set(Binding { plugins, store });
    }

    /// The built-in component the plugin `plugin` runs, or why there is no such plugin.
    fn component(&self, plugin: &str) -> Result<String, String> {
        self.registry
            .config()
            .plugins()
            .into_iter()
            .find(|found| {
                found.kind == Kind::Provider && found.name.as_str().eq_ignore_ascii_case(plugin)
            })
            .map(|found| found.component)
            .ok_or_else(|| {
                format!(
                    "there is no provider plugin `{plugin}`: it isn't built in and doozers.toml \
                     has no `[provider.{plugin}]` table"
                )
            })
    }

    /// The `[provider.<plugin>]` table of a provider plugin, launched or remote. `None` for a
    /// built-in provider and for a name nothing defines.
    fn table(&self, plugin: &str) -> Option<ProviderInstance> {
        self.registry
            .config()
            .providers
            .values()
            .find(|table| {
                table.name.as_str().eq_ignore_ascii_case(plugin)
                    && !matches!(table.runtime, ProviderRuntime::BuiltIn)
            })
            .cloned()
    }

    /// What `candidate` is built from, as the instance `id` (`None` when only checking it).
    fn settings_of(
        &self,
        id: Option<InstanceId>,
        candidate: &Candidate,
    ) -> Result<ProviderSettings, String> {
        Ok(ProviderSettings {
            name: candidate.name.clone(),
            owner: candidate.owner.clone(),
            id,
            component: self.component(&candidate.plugin)?,
            config: PluginConfig::from_settings(
                candidate.settings.clone(),
                candidate.secret_paths.clone(),
            ),
        })
    }

    /// What the instance of `owner` (`None`: a global one) may reach: everything for an admin's
    /// provider, and public addresses (and what `[core] user_networks` adds) for a user's.
    fn addresses_for(&self, owner: Option<&UserId>) -> AddressPolicy {
        self.registry.config().core.addresses_for(owner)
    }

    /// Refuses a provider whose `base_url` resolves to an address `addresses` doesn't allow, which
    /// names the reason where the connection would fail from deep in the HTTP client
    /// ([`AddressPolicy::check_saved`]).
    async fn check_resolved(
        settings: &ProviderSettings,
        addresses: &AddressPolicy,
    ) -> Result<(), String> {
        if !addresses.is_restricted() {
            return Ok(());
        }
        let json = settings.config.to_json();
        let Some(url) = json
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .and_then(|url| url::Url::parse(url).ok())
        else {
            return Ok(());
        };
        addresses
            .check_saved(&url)
            .await
            .map_err(|refusal| format!("`base_url` is refused: {refusal}"))
    }

    /// What `<plugin>/<instance>` its logs and the plugin call the instance: with the owner's
    /// username between them for a user's.
    fn label(&self, plugin: &str, owner: Option<&UserId>, name: &InstanceName) -> String {
        match owner {
            None => format!("{plugin}/{name}"),
            Some(owner) => {
                let users = self.registry.users().get();
                let user = users
                    .user(owner)
                    .map_or_else(|| owner.as_str().to_owned(), |user| user.username.clone());
                format!("{plugin}/{user}/{name}")
            }
        }
    }

    /// Withdraws the registration of the instance `name` that `owner` owns, running or disabled.
    fn unregister(&self, owner: Option<&UserId>, name: &InstanceName) {
        match owner {
            None => self.registry.unregister_provider(name),
            Some(owner) => self.registry.unregister_user_provider(owner, name),
        };
    }

    /// Tells the registry why the instance `name` that `owner` owns doesn't run.
    fn set_disabled(&self, owner: Option<&UserId>, name: &InstanceName, reason: &str) {
        // One step, so a turn never finds the name with neither a provider nor the reason.
        let reason = Some(reason.to_owned());
        match owner {
            None => self.registry.set_provider_disabled(name, reason),
            Some(owner) => self
                .registry
                .set_user_provider_disabled(owner, name, reason),
        }
    }

    /// Stops the plugin of the instance `id` (if it runs one), telling a remote plugin to delete
    /// the instance's state with `forget`.
    async fn stop_plugin(&self, id: InstanceId, forget: bool) {
        if let Some(binding) = self.binding.get() {
            binding.plugins.remove_provider(id, forget).await;
        }
        lock(&self.disabled).remove(&id);
    }

    /// Starts the instance `candidate` of the plugin `table` in the plugin host.
    async fn start_plugin(
        &self,
        id: InstanceId,
        candidate: &Candidate,
        table: &ProviderInstance,
    ) -> Result<(), String> {
        let binding = self
            .binding
            .get()
            .ok_or_else(|| "Doozers hasn't started its plugin host yet".to_owned())?;
        let row = binding
            .store
            .instance_by_id(id)
            .await
            .map_err(|error| format!("cannot read the instance: {error}"))?
            .ok_or_else(|| "the instance is gone".to_owned())?;
        let settings = self.settings_of(Some(id), candidate)?;
        let label = self.label(
            table.name.as_str(),
            candidate.owner.as_ref(),
            &candidate.name,
        );
        let limits = ProviderLimits {
            deadline: table.deadline,
            concurrency: table.concurrency as usize,
        };
        lock(&self.disabled).remove(&id);
        // Until the plugin is up and registers its provider, a model on the instance says why it
        // can't be used.
        self.set_disabled(candidate.owner.as_ref(), &candidate.name, STARTING);
        binding
            .plugins
            .start_provider(id, row.key, label, table, settings, limits)?;
        Ok(())
    }
}

#[async_trait]
impl InstanceHost for ProviderHost {
    fn kind(&self) -> Kind {
        Kind::Provider
    }

    fn plugins(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .registry
            .config()
            .plugins()
            .into_iter()
            .filter(|plugin| plugin.kind == Kind::Provider)
            .map(|plugin| plugin.name.to_string())
            .collect();
        names.sort_by_key(|name| name.to_ascii_lowercase());
        names
    }

    fn starts_later(&self, plugin: &str) -> bool {
        self.binding.get().is_none() && self.table(plugin).is_some()
    }

    async fn refresh(&self, plugin: &str) {
        let Some(table) = self.table(plugin) else {
            self.described.forget(plugin);
            return;
        };
        let Some(binding) = self.binding.get() else {
            return;
        };
        let remote = match &table.runtime {
            ProviderRuntime::Remote(remote) => Some(remote),
            _ => None,
        };
        let stamp = Stamp::of(
            binding.plugins.launcher(),
            Kind::Provider,
            &table.component,
            remote,
        )
        .await;
        if self.described.is_current(plugin, &stamp) {
            return;
        }
        let fields = match binding.plugins.describe_provider_plugin(&table).await {
            Ok(info) => info.instance_fields.ok_or_else(|| {
                "the plugin doesn't declare its settings (`instance_fields` in `Describe`), so \
                 Doozers can't build a form for an instance of it: update the plugin"
                    .to_owned()
            }),
            // A plugin that can't be asked now keeps the instances that run with the settings it
            // declared before: they are supervised, and retried with backoff like any plugin.
            Err(error) => match binding.plugins.last_described_provider_plugin(plugin) {
                Some(last) if last.instance_fields.is_some() => {
                    warn!(plugin, %error, "cannot ask the provider plugin what it is; using what it last said");
                    Ok(last.instance_fields.unwrap_or_default())
                }
                _ => Err(format!(
                    "cannot ask the plugin what its settings are: {error}"
                )),
            },
        };
        self.described.record(plugin, stamp, fields);
    }

    fn retry(&self, plugin: &str) {
        self.described.retry(plugin);
    }

    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        let component = self.component(plugin)?;
        if self.table(plugin).is_some() {
            let declared = self.described.fields(plugin).unwrap_or_else(|| {
                Err("the plugin hasn't been asked what its settings are".to_owned())
            })?;
            check_fields(&declared)
                .map_err(|reason| format!("the plugin's settings are malformed: {reason}"))?;
            return Ok(declared);
        }
        instance_fields(&component).ok_or_else(|| {
            format!(
                "this doozers was built without the provider `{component}` that the plugin \
                 `{plugin}` runs"
            )
        })
    }

    fn extra_keys(&self, plugin: &str) -> &'static [&'static str] {
        if self.table(plugin).is_some() {
            return &[];
        }
        self.component(plugin)
            .map_or(&[], |component| extra_setting_keys(&component))
    }

    fn check(&self, candidate: &Candidate) -> Result<(), String> {
        let settings = self.settings_of(None, candidate)?;
        if self.table(&candidate.plugin).is_some() {
            // The plugin checks its own settings when it is configured.
            return Ok(());
        }
        let addresses = self.addresses_for(candidate.owner.as_ref());
        build(&settings, &self.media, &addresses)
            .map(drop)
            .map_err(|(_, reason)| reason)
    }

    async fn check_saved(&self, candidate: &Candidate) -> Result<(), String> {
        if self.table(&candidate.plugin).is_some() {
            return Ok(());
        }
        let settings = self.settings_of(None, candidate)?;
        let addresses = self.addresses_for(candidate.owner.as_ref());
        Self::check_resolved(&settings, &addresses).await
    }

    fn refused_key(&self, plugin: &str, reason: &str) -> String {
        // The provider's own parser quotes the settings it keeps itself in backticks.
        self.extra_keys(plugin)
            .iter()
            .find(|key| reason.contains(&format!("`{key}")))
            .map_or_else(String::new, |key| (*key).to_owned())
    }

    async fn start(&self, id: InstanceId, candidate: &Candidate) -> Result<(), String> {
        lock(&self.disabled).remove(&id);
        if let Some(table) = self.table(&candidate.plugin) {
            return self.start_plugin(id, candidate, &table).await;
        }
        let settings = self.settings_of(Some(id), candidate)?;
        // The address policy checks a host name's addresses each time the provider connects, so
        // starting needs no lookup of its own.
        let addresses = self.addresses_for(candidate.owner.as_ref());
        let (provider, _) =
            build(&settings, &self.media, &addresses).map_err(|(_, reason)| reason)?;
        self.registry.register_provider_settings(settings, provider);
        Ok(())
    }

    async fn deferred(&self, _id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.set_disabled(owner, name, STARTING);
    }

    async fn stop(&self, id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.stop_plugin(id, false).await;
        self.unregister(owner, name);
    }

    async fn stop_removed(&self, id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.stop_plugin(id, true).await;
        self.unregister(owner, name);
    }

    async fn removed(&self, id: InstanceId) {
        remove_instance_files(self.registry.root(), Kind::Provider, id);
    }

    async fn disabled(
        &self,
        id: InstanceId,
        owner: Option<&UserId>,
        name: &InstanceName,
        reason: &str,
    ) {
        // An instance that is disabled doesn't run its plugin.
        self.stop_plugin(id, false).await;
        lock(&self.disabled).insert(id, reason.to_owned());
        self.set_disabled(owner, name, reason);
    }

    fn status(&self, id: InstanceId) -> Option<InstanceStatus> {
        if let Some(reason) = lock(&self.disabled).get(&id) {
            return Some(InstanceStatus::Disabled(reason.clone()));
        }
        // A built-in provider has nothing supervised: the manager's own record says it runs.
        let status = self.binding.get()?.plugins.provider_status(id)?;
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

    fn forgets_stopped(&self) -> bool {
        true
    }

    async fn forget_stopped(&self, row: &Instance, candidate: &Candidate) {
        // Only a remote plugin keeps state the core can't delete, and only a plugin has a table.
        let (Some(binding), Some(table)) = (self.binding.get(), self.table(&candidate.plugin))
        else {
            return;
        };
        let settings = match self.settings_of(Some(row.id), candidate) {
            Ok(settings) => settings,
            Err(error) => {
                warn!(instance = %candidate.name, %error, "cannot tell the plugin to forget a removed provider instance");
                return;
            }
        };
        let label = self.label(
            table.name.as_str(),
            candidate.owner.as_ref(),
            &candidate.name,
        );
        binding
            .plugins
            .forget_provider(row.id, row.key, label, &table, &settings)
            .await;
    }

    fn supports_access(&self) -> bool {
        true
    }

    fn set_access(&self, name: &InstanceName, access: &Access) {
        self.registry.set_provider_access(name, access.clone());
    }

    fn reference_name(&self, owner: Option<&UserId>, name: &str) -> String {
        match owner {
            None => name.to_owned(),
            Some(_) => format!("{USER_PREFIX}{name}"),
        }
    }

    fn rewrite_references(
        &self,
        agent_toml: &str,
        old: &str,
        new: &str,
    ) -> Result<Rewrite, String> {
        rename_model_references(agent_toml, old, new)
    }
}

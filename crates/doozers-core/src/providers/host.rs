//! [`ProviderHost`]: what the instance manager needs to keep provider instances
//! (`Docs/technical/instances.md`). A provider instance runs by being registered in the
//! [`Registry`], which agents' models resolve through; a provider is a client of an HTTP API, so
//! starting one launches nothing and stopping one withdraws the registration.

use std::sync::Arc;

use async_trait::async_trait;
use doozers_store::{Access, InstanceId};
use doozers_types::{InstanceField, Kind, UserId};

use super::{MediaSource, ProviderSettings, build, extra_setting_keys, instance_fields};
use crate::config::{InstanceName, PluginConfig, USER_PREFIX};
use crate::instances::{Candidate, InstanceHost, Rewrite};
use crate::net::AddressPolicy;
use crate::registry::Registry;
use crate::rename::rename_model_references;

/// The provider plugins of this core and the registry their instances run in.
pub struct ProviderHost {
    registry: Arc<Registry>,
    media: Arc<dyn MediaSource>,
}

impl ProviderHost {
    /// A host that registers providers in `registry`, built to read attachments from `media`.
    pub fn new(registry: Arc<Registry>, media: Arc<dyn MediaSource>) -> Self {
        Self { registry, media }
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

    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        let component = self.component(plugin)?;
        instance_fields(&component).ok_or_else(|| {
            format!(
                "this doozers was built without the provider `{component}` that the plugin \
                 `{plugin}` runs"
            )
        })
    }

    fn extra_keys(&self, plugin: &str) -> &'static [&'static str] {
        self.component(plugin)
            .map_or(&[], |component| extra_setting_keys(&component))
    }

    fn check(&self, candidate: &Candidate) -> Result<(), String> {
        let settings = self.settings_of(None, candidate)?;
        let addresses = self.addresses_for(candidate.owner.as_ref());
        build(&settings, &self.media, &addresses)
            .map(drop)
            .map_err(|(_, reason)| reason)
    }

    async fn check_saved(&self, candidate: &Candidate) -> Result<(), String> {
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
        let settings = self.settings_of(Some(id), candidate)?;
        // The address policy checks a host name's addresses each time the provider connects, so
        // starting needs no lookup of its own.
        let addresses = self.addresses_for(candidate.owner.as_ref());
        let (provider, _) =
            build(&settings, &self.media, &addresses).map_err(|(_, reason)| reason)?;
        self.registry.register_provider_settings(settings, provider);
        Ok(())
    }

    async fn stop(&self, _id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        match owner {
            None => self.registry.unregister_provider(name),
            Some(owner) => self.registry.unregister_user_provider(owner, name),
        };
    }

    async fn disabled(
        &self,
        _id: InstanceId,
        owner: Option<&UserId>,
        name: &InstanceName,
        reason: &str,
    ) {
        // One step, so a turn never finds the name with neither a provider nor the reason.
        let reason = Some(reason.to_owned());
        match owner {
            None => self.registry.set_provider_disabled(name, reason),
            Some(owner) => self
                .registry
                .set_user_provider_disabled(owner, name, reason),
        }
    }

    fn allows_user_instances(&self) -> bool {
        true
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

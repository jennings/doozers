//! [`ProviderHost`]: what the instance manager needs to keep provider instances
//! (`Docs/technical/instances.md`). A provider instance runs by being registered in the
//! [`Registry`], which agents' models resolve through; a provider is a client of an HTTP API, so
//! starting one launches nothing and stopping one withdraws the registration.

use std::sync::Arc;

use async_trait::async_trait;
use doozers_store::InstanceId;
use doozers_types::{InstanceField, Kind, UserId};

use super::{MediaSource, ProviderSettings, build, extra_setting_keys, instance_fields};
use crate::config::{InstanceName, PluginConfig};
use crate::instances::{Candidate, InstanceHost, Rewrite};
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

    /// What `candidate` is built from.
    fn settings_of(&self, candidate: &Candidate) -> Result<ProviderSettings, String> {
        Ok(ProviderSettings {
            name: candidate.name.clone(),
            component: self.component(&candidate.plugin)?,
            config: PluginConfig::from_settings(
                candidate.settings.clone(),
                candidate.secret_paths.clone(),
            ),
        })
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
        let settings = self.settings_of(candidate)?;
        build(&settings, &self.media)
            .map(drop)
            .map_err(|(_, reason)| reason)
    }

    fn refused_key(&self, plugin: &str, reason: &str) -> String {
        // The provider's own parser quotes the settings it keeps itself in backticks.
        self.extra_keys(plugin)
            .iter()
            .find(|key| reason.contains(&format!("`{key}")))
            .map_or_else(String::new, |key| (*key).to_owned())
    }

    async fn start(&self, _id: InstanceId, candidate: &Candidate) -> Result<(), String> {
        let settings = self.settings_of(candidate)?;
        let (provider, _) = build(&settings, &self.media).map_err(|(_, reason)| reason)?;
        self.registry.register_provider_settings(settings, provider);
        Ok(())
    }

    async fn stop(&self, _id: InstanceId, _owner: Option<&UserId>, name: &InstanceName) {
        self.registry.unregister_provider(name);
    }

    async fn disabled(
        &self,
        _id: InstanceId,
        _owner: Option<&UserId>,
        name: &InstanceName,
        reason: &str,
    ) {
        // One step, so a turn never finds the name with neither a provider nor the reason.
        self.registry
            .set_provider_disabled(name, Some(reason.to_owned()));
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

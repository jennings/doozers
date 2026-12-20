//! Built-in model providers (PLAN section 4.2), each behind a Cargo feature, and the HTTP,
//! server-sent events, and wire-format plumbing they share.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use doozers_store::InstanceId;
use doozers_types::{MediaRef, Provider, Result, UserId};

use crate::config::{InstanceName, KeyPath, PluginConfig, ProviderInstance};
use crate::net::AddressPolicy;

mod host;
mod import;

pub use host::ProviderHost;
pub use import::{IgnoredConfig, ImportError, ProviderImport, import_tables};

#[cfg(feature = "provider-anthropic")]
pub mod anthropic;
#[cfg(any(feature = "provider-anthropic", feature = "provider-openai"))]
pub mod http;
#[cfg(feature = "provider-openai")]
pub mod openai;
#[cfg(any(feature = "provider-anthropic", feature = "provider-openai"))]
pub mod sse;
#[cfg(any(feature = "provider-anthropic", feature = "provider-openai"))]
pub mod wire;

/// Where a provider gets the bytes of the attachments it sends inline (images, PDFs). In the
/// daemon this is the blob store (PLAN section 11.5).
///
/// It returns only bytes: the media type comes from the [`MediaRef`], which the core recorded
/// when it stored the blob. A provider calls it only for media types its model accepts, while
/// building a request, so an error fails that request before anything is sent.
#[async_trait]
pub trait MediaSource: Send + Sync {
    /// The content of `media`. [`doozers_types::Error::NotFound`] if it no longer exists.
    async fn read(&self, media: &MediaRef) -> Result<Bytes>;
}

/// What a built-in provider is built from: the instance's name, owner and id, the component it runs
/// (`anthropic` or `openai`), and its settings as JSON, with the secrets in place. `Debug` shows
/// the secrets as `<redacted>`.
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    /// The instance name.
    pub name: InstanceName,
    /// The user who owns the instance, or `None` for a global one.
    pub owner: Option<UserId>,
    /// The instance's id, for one the instance manager started: what a turn records its usage
    /// against, so a rename or removal during the turn doesn't lose it. `None` for a provider
    /// built from a configuration table or for a test.
    pub id: Option<InstanceId>,
    /// The built-in component.
    pub component: String,
    /// The settings.
    pub config: PluginConfig,
}

impl From<&ProviderInstance> for ProviderSettings {
    fn from(instance: &ProviderInstance) -> Self {
        Self {
            name: instance.name.clone(),
            owner: None,
            id: None,
            component: instance.component.clone(),
            config: instance.config.clone(),
        }
    }
}

/// The settings an instance of the built-in provider `component` has (`anthropic` or `openai`),
/// as the web forms list them. `None` for another name, or a provider left out of the build.
pub fn instance_fields(component: &str) -> Option<Vec<doozers_types::InstanceField>> {
    match component {
        #[cfg(feature = "provider-anthropic")]
        "anthropic" => Some(anthropic::instance_fields()),
        #[cfg(feature = "provider-openai")]
        "openai" => Some(openai::instance_fields()),
        _ => None,
    }
}

/// The top-level keys of an instance's settings that aren't declared fields, which the component
/// keeps as given and checks itself: the OpenAI-compatible provider's `models`, a table of model
/// ids to settings of their own, which no field type can hold.
pub fn extra_setting_keys(component: &str) -> &'static [&'static str] {
    match component {
        "openai" => &["models"],
        _ => &[],
    }
}

/// The keys of `config` that the built-in provider `component` doesn't know and ignores, by path.
/// Empty if the settings don't parse, which building the provider reports.
#[cfg_attr(
    not(any(feature = "provider-anthropic", feature = "provider-openai")),
    allow(unused_variables)
)]
pub fn unknown_keys(component: &str, config: &serde_json::Value) -> Vec<KeyPath> {
    match component {
        #[cfg(feature = "provider-anthropic")]
        "anthropic" => anthropic::AnthropicConfig::from_json(config)
            .map(|parsed| parsed.unknown_keys)
            .unwrap_or_default(),
        #[cfg(feature = "provider-openai")]
        "openai" => openai::OpenAiConfig::from_json(config)
            .map(|parsed| parsed.unknown_keys)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// A built-in provider and the keys of its settings that it ignored, or the key of the instance's
/// table in `doozers.toml` and the reason it can't be built.
pub type Built = std::result::Result<(Arc<dyn Provider>, Vec<KeyPath>), (&'static str, String)>;

/// Builds the built-in provider `settings` describes, reading attachment bytes from `media` and
/// connecting only where `addresses` allows: [`AddressPolicy::unrestricted`] for a provider an
/// admin created, and the user policy for one a user owns
/// ([`CoreConfig::addresses_for`](crate::config::CoreConfig::addresses_for)). One arm per
/// component name. The error is the key (`component`, or `config` for settings the component
/// rejects) and the reason, which never shows a secret.
#[cfg_attr(
    not(any(feature = "provider-anthropic", feature = "provider-openai")),
    allow(unused_variables)
)]
pub fn build(
    settings: &ProviderSettings,
    media: &Arc<dyn MediaSource>,
    addresses: &AddressPolicy,
) -> Built {
    #[cfg(any(feature = "provider-anthropic", feature = "provider-openai"))]
    let invalid = |e: doozers_types::Error| ("config", settings.config.scrub(&e.to_string()));
    match settings.component.as_str() {
        #[cfg(feature = "provider-anthropic")]
        "anthropic" => {
            use anthropic::{AnthropicConfig, AnthropicProvider};
            let config = AnthropicConfig::from_json(&settings.config.to_json()).map_err(invalid)?;
            let unknown = config.unknown_keys.clone();
            let provider =
                AnthropicProvider::new(config, media.clone(), addresses).map_err(invalid)?;
            Ok((Arc::new(provider), unknown))
        }
        #[cfg(not(feature = "provider-anthropic"))]
        "anthropic" => Err((
            "component",
            "this doozers was built without the `provider-anthropic` feature".to_owned(),
        )),
        #[cfg(feature = "provider-openai")]
        "openai" => {
            use openai::{OpenAiConfig, OpenAiProvider};
            let config = OpenAiConfig::from_json(&settings.config.to_json()).map_err(invalid)?;
            let unknown = config.unknown_keys.clone();
            let provider =
                OpenAiProvider::new(config, media.clone(), addresses).map_err(invalid)?;
            Ok((Arc::new(provider), unknown))
        }
        #[cfg(not(feature = "provider-openai"))]
        "openai" => Err((
            "component",
            "this doozers was built without the `provider-openai` feature".to_owned(),
        )),
        other => Err(("component", format!("no built-in provider {other:?}"))),
    }
}

/// The context window `settings` set for `model`, in tokens. For when the
/// provider's model list doesn't report one: the server lists the model under another id (Ollama's
/// `:latest`), not at all, or listing failed. Only the OpenAI-compatible provider has the setting
/// (`models."<id>".context_window`, else `context_window`); listed models already carry it in
/// their `ModelInfo`.
#[cfg_attr(not(feature = "provider-openai"), allow(unused_variables))]
pub fn configured_context_window(settings: &ProviderSettings, model: &str) -> Option<u32> {
    match settings.component.as_str() {
        #[cfg(feature = "provider-openai")]
        "openai" => {
            openai::OpenAiConfig::from_json(&settings.config.to_json())
                .ok()?
                .settings(model)
                .context_window
        }
        _ => None,
    }
}

#[cfg(all(test, feature = "provider-anthropic", feature = "provider-openai"))]
mod tests {
    use super::*;

    #[test]
    fn a_builtin_provider_declares_its_settings_by_name() {
        let keys = |component| {
            instance_fields(component)
                .map(|fields| fields.into_iter().map(|f| f.key).collect::<Vec<_>>())
        };
        let anthropic = keys("anthropic").unwrap();
        assert_eq!(anthropic[0], "api_key");
        assert!(anthropic.contains(&"base_url".to_owned()));
        let openai = keys("openai").unwrap();
        assert!(openai.contains(&"base_url".to_owned()) && openai.contains(&"headers".to_owned()));
        assert_eq!(keys("ollama"), None);
    }
}

//! Built-in model providers (PLAN section 4.2), each behind a Cargo feature, and the HTTP,
//! server-sent events, and wire-format plumbing they share.

use async_trait::async_trait;
use bytes::Bytes;
use doozers_types::{MediaRef, Result};

use crate::config::{InstanceName, PluginConfig, ProviderInstance};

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

/// What a built-in provider is built from: the instance's name, the component it runs (`anthropic`
/// or `openai`), and its settings as JSON, with the secrets in place. `Debug` shows the secrets
/// as `<redacted>`.
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    /// The instance name.
    pub name: InstanceName,
    /// The built-in component.
    pub component: String,
    /// The settings.
    pub config: PluginConfig,
}

impl From<&ProviderInstance> for ProviderSettings {
    fn from(instance: &ProviderInstance) -> Self {
        Self {
            name: instance.name.clone(),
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

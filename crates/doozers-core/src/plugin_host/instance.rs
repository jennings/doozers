//! A configured gRPC plugin instance of any kind, as the host launches or connects to it.
//!
//! Channels and environments are both gRPC plugins that differ only in their service, their
//! `Describe` capabilities, and what the core does with them once they are up. The launch, the
//! remote connection, the pid files, the `Describe` cache, and supervision work on a
//! [`PluginInstance`], which each kind's configuration converts to.

use doozers_plugin_sdk::convert::fields::instance_fields_from_proto;
use doozers_plugin_sdk::convert::output_mode_from_proto;
use doozers_proto::channel::v1::channel_service_server::SERVICE_NAME as CHANNEL_SERVICE;
use doozers_proto::environment::v1::environment_service_server::SERVICE_NAME as ENVIRONMENT_SERVICE;
use doozers_proto::plugin::v1::{DescribeResponse, PluginKind, describe_response};
use doozers_proto::provider::v1::provider_service_server::SERVICE_NAME as PROVIDER_SERVICE;

use doozers_store::InstanceKey;
use doozers_types::{InstanceField, check_fields};

use crate::config::{
    ChannelInstance, ChannelRuntime, ConfigHash, EnvironmentInstance, EnvironmentRuntime,
    InstanceName, Kind, Launch, PluginConfig, ProviderInstance, ProviderRuntime, RemoteAddress,
};

/// What differs between the kinds of gRPC plugin.
#[derive(Debug)]
pub(crate) struct KindSpec {
    /// The kind: the directories of its instances and the name of its binaries.
    pub kind: Kind,
    /// The kind `Describe` must report.
    pub proto: PluginKind,
    /// The gRPC service whose health supervision checks.
    pub service: &'static str,
    /// Whether `Configure` returns an identity namespace the core checks (channels).
    pub identity_namespace: bool,
    /// Checks the capabilities `Describe` reported, naming what is wrong.
    capabilities: fn(&DescribeResponse) -> Result<(), String>,
}

/// Channel plugins.
pub(crate) static CHANNEL: KindSpec = KindSpec {
    kind: Kind::Channel,
    proto: PluginKind::Channel,
    service: CHANNEL_SERVICE,
    identity_namespace: true,
    capabilities: channel_capabilities,
};

fn channel_capabilities(describe: &DescribeResponse) -> Result<(), String> {
    let Some(describe_response::Capabilities::Channel(capabilities)) = &describe.capabilities
    else {
        return Err("it describes no channel capabilities".to_owned());
    };
    if output_mode_from_proto(capabilities.output).is_err() {
        return Err(format!(
            "its output mode {} is unspecified or unknown",
            capabilities.output
        ));
    }
    Ok(())
}

/// Environment plugins.
pub(crate) static ENVIRONMENT: KindSpec = KindSpec {
    kind: Kind::Environment,
    proto: PluginKind::Environment,
    service: ENVIRONMENT_SERVICE,
    identity_namespace: false,
    capabilities: environment_capabilities,
};

fn environment_capabilities(describe: &DescribeResponse) -> Result<(), String> {
    match &describe.capabilities {
        Some(describe_response::Capabilities::Environment(_)) => Ok(()),
        _ => Err("it describes no environment capabilities".to_owned()),
    }
}

/// Provider plugins.
pub(crate) static PROVIDER: KindSpec = KindSpec {
    kind: Kind::Provider,
    proto: PluginKind::Provider,
    service: PROVIDER_SERVICE,
    identity_namespace: false,
    capabilities: provider_capabilities,
};

fn provider_capabilities(describe: &DescribeResponse) -> Result<(), String> {
    match &describe.capabilities {
        Some(describe_response::Capabilities::Provider(_)) => Ok(()),
        _ => Err("it describes no provider capabilities".to_owned()),
    }
}

/// Checks `Describe` against the binary `doozers-<kind>-<component>`: the kind, the name, and the
/// capabilities of the kind. The error is the reason.
pub(crate) fn check_describe(
    describe: &DescribeResponse,
    spec: &KindSpec,
    component: &str,
) -> Result<(), String> {
    let kind = PluginKind::try_from(describe.kind).unwrap_or(PluginKind::Unspecified);
    if kind != spec.proto {
        return Err(format!(
            "it describes itself as {}, expected {}",
            kind.as_str_name(),
            spec.proto.as_str_name()
        ));
    }
    if describe.name != component {
        return Err(format!(
            "it is named {:?}, expected {component:?}",
            describe.name
        ));
    }
    (spec.capabilities)(describe)
}

/// The instance settings `describe` declares: `None` for a plugin that says nothing about them (one
/// that predates `instance_fields`), where the core can't check an instance's settings. A plugin
/// declares them by setting `declares_instance_fields`, or by listing some: a plugin that fills in
/// the list and forgets the announcement means to declare them.
///
/// A field of a type this version doesn't know is kept (`FieldType::Unknown`): its value goes
/// unchecked.
///
/// # Errors
///
/// The reason a declaration is malformed ([`check_fields`]).
pub(crate) fn declared_fields(
    describe: &DescribeResponse,
) -> Result<Option<Vec<InstanceField>>, String> {
    if !describe.declares_instance_fields && describe.instance_fields.is_empty() {
        return Ok(None);
    }
    let fields = instance_fields_from_proto(describe.instance_fields.clone())
        .map_err(|error| error.to_string())?;
    check_fields(&fields)?;
    Ok(Some(fields))
}

/// Where an instance runs.
#[derive(Debug, Clone)]
pub(crate) enum InstanceRuntime {
    /// A binary the core launches.
    Launched(Launch),
    /// A plugin someone else runs.
    Remote(RemoteAddress),
}

/// One configured plugin instance: what a launch or a connection, and supervision, need.
#[derive(Debug, Clone)]
pub(crate) struct PluginInstance {
    pub spec: &'static KindSpec,
    /// What the instance is called: for sessions and routes, and in its status.
    pub name: InstanceName,
    /// What its logs and the plugin call it (`Configure`'s `instance`): its name, or for a
    /// provider instance `<plugin>/<instance>`, with the owner between them for a user's.
    pub label: String,
    /// What keys its files: `data/<kind>/<key>/`, `run/pids/<kind>/<key>.pid`,
    /// `run/sandbox/<kind>/<key>.json`, and its `Describe` cache. The id of a stored instance, so a
    /// rename moves nothing; the name of one that isn't stored.
    pub key: String,
    /// The plugin it is an instance of: the table of `doozers.toml` that says where it runs, and
    /// whose connection credentials a remote one uses. The instance's own name for an
    /// environment.
    pub plugin: InstanceName,
    pub component: String,
    pub runtime: InstanceRuntime,
    pub config: PluginConfig,
    pub config_hash: ConfigHash,
    /// Only ask the plugin what it is: `Describe`, and no `Configure`. For learning the settings
    /// of a plugin that has no instance yet.
    pub probe: bool,
    /// What a remote plugin keeps the instance's state under: sent in `Configure`. Empty for an
    /// instance that isn't stored, and for a launched plugin, which has a data directory of its
    /// own.
    pub instance_key: Vec<u8>,
    /// Whether a user owns it, which its name says: `<owner>:<name>`, which no global instance
    /// has. Looking an instance up or restarting it by a name without an owner is about the
    /// global instances, which can have the name a user's has without it.
    pub owned: bool,
}

impl PluginInstance {
    /// The kind.
    pub(crate) fn kind(&self) -> Kind {
        self.spec.kind
    }

    /// The plugin channel `instance`, keyed by its name, or `None` for a built-in channel.
    pub(crate) fn channel(instance: &ChannelInstance) -> Option<Self> {
        let key = instance.name.to_string();
        Self::channel_keyed(instance, key, instance.name.clone())
    }

    /// The plugin channel `instance` of the plugin `plugin`, with its files keyed by `key`.
    pub(crate) fn channel_keyed(
        instance: &ChannelInstance,
        key: String,
        plugin: InstanceName,
    ) -> Option<Self> {
        let runtime = match &instance.runtime {
            ChannelRuntime::BuiltIn => return None,
            ChannelRuntime::Plugin(launch) => InstanceRuntime::Launched(launch.clone()),
            ChannelRuntime::Remote(remote) => InstanceRuntime::Remote(remote.clone()),
        };
        Some(Self {
            spec: &CHANNEL,
            name: instance.name.clone(),
            label: instance.name.to_string(),
            key,
            plugin,
            component: instance.component.clone(),
            runtime,
            config: instance.config.clone(),
            config_hash: instance.config_hash,
            probe: false,
            instance_key: Vec::new(),
            owned: instance.name.is_owned(),
        })
    }

    /// This instance with the key the core gives its stored instance, which a remote plugin keeps
    /// the instance's state under ([`doozers_store::Instance::key`]).
    pub(crate) fn with_instance_key(mut self, key: InstanceKey) -> Self {
        self.instance_key = key.to_vec();
        self
    }

    /// An instance of the plugin that `table` defines that only asks it what it is, in files of
    /// its own (`probe-<plugin>`).
    pub(crate) fn channel_probe(table: &ChannelInstance) -> Option<Self> {
        let mut probe =
            Self::channel_keyed(table, format!("probe-{}", table.name), table.name.clone())?;
        probe.config = PluginConfig::from_settings(serde_json::json!({}), Default::default());
        probe.probe = true;
        Some(probe)
    }

    /// The environment `instance`.
    pub(crate) fn environment(instance: &EnvironmentInstance) -> Self {
        let runtime = match &instance.runtime {
            EnvironmentRuntime::Plugin(launch) => InstanceRuntime::Launched(launch.clone()),
            EnvironmentRuntime::Remote(remote) => InstanceRuntime::Remote(remote.clone()),
        };
        Self {
            spec: &ENVIRONMENT,
            name: instance.name.clone(),
            label: instance.name.to_string(),
            key: instance.name.to_string(),
            plugin: instance.name.clone(),
            component: instance.component.clone(),
            runtime,
            config: instance.config.clone(),
            config_hash: instance.config_hash,
            probe: false,
            instance_key: Vec::new(),
            owned: false,
        }
    }

    /// The instance `name` of the provider plugin that `table` defines, whose files are keyed by
    /// `key`, with `config` as its settings, or `None` for a built-in provider. `name` is what
    /// supervision calls it: `<owner>:<name>` for a user's, as for a channel. `label` is what its
    /// logs and the plugin call it: `<plugin>/<instance>`, with the owner between them for a
    /// user's.
    pub(crate) fn provider(
        table: &ProviderInstance,
        name: InstanceName,
        label: String,
        key: String,
        config: PluginConfig,
        config_hash: ConfigHash,
    ) -> Option<Self> {
        let owned_name = name.is_owned();
        let runtime = match &table.runtime {
            ProviderRuntime::BuiltIn => return None,
            ProviderRuntime::Plugin(launch) => InstanceRuntime::Launched(launch.clone()),
            ProviderRuntime::Remote(remote) => InstanceRuntime::Remote(remote.clone()),
        };
        Some(Self {
            spec: &PROVIDER,
            name,
            label,
            key,
            plugin: table.name.clone(),
            component: table.component.clone(),
            runtime,
            config,
            config_hash,
            probe: false,
            instance_key: Vec::new(),
            owned: owned_name,
        })
    }

    /// An instance of the provider plugin that `table` defines that only asks it what it is, in
    /// files of its own (`probe-<plugin>`).
    pub(crate) fn provider_probe(table: &ProviderInstance) -> Option<Self> {
        let mut probe = Self::provider(
            table,
            table.name.clone(),
            table.name.to_string(),
            format!("probe-{}", table.name),
            PluginConfig::from_settings(serde_json::json!({}), Default::default()),
            table.config_hash,
        )?;
        probe.probe = true;
        Some(probe)
    }
}

#[cfg(test)]
mod tests {
    use doozers_proto::channel::v1::{ChannelCapabilities, OutputMode};
    use doozers_proto::provider::v1::ProviderCapabilities;

    use super::*;

    fn describe(kind: PluginKind, name: &str, channel: bool) -> DescribeResponse {
        DescribeResponse {
            kind: kind.into(),
            name: name.to_owned(),
            version: "1.0".to_owned(),
            requested_grants: None,
            capabilities: Some(if channel {
                describe_response::Capabilities::Channel(ChannelCapabilities {
                    output: OutputMode::Blocks.into(),
                    can_initiate: false,
                })
            } else {
                describe_response::Capabilities::Provider(ProviderCapabilities::default())
            }),
            ..DescribeResponse::default()
        }
    }

    #[test]
    fn describe_must_match_the_binary() {
        let check = |describe: &DescribeResponse| check_describe(describe, &CHANNEL, "irc");
        assert_eq!(check(&describe(PluginKind::Channel, "irc", true)), Ok(()));
        let err = check(&describe(PluginKind::Provider, "irc", true)).unwrap_err();
        assert!(err.contains("PLUGIN_KIND_PROVIDER"), "{err}");
        let err = check(&describe(PluginKind::Channel, "irk", true)).unwrap_err();
        assert!(err.contains("\"irk\""), "{err}");
        let err = check(&describe(PluginKind::Channel, "irc", false)).unwrap_err();
        assert!(err.contains("capabilities"), "{err}");
        let mut unknown = describe(PluginKind::Channel, "irc", true);
        unknown.kind = 7;
        assert!(check(&unknown).is_err());
        let mut no_output = describe(PluginKind::Channel, "irc", true);
        no_output.capabilities = Some(describe_response::Capabilities::Channel(
            ChannelCapabilities::default(),
        ));
        let err = check(&no_output).unwrap_err();
        assert!(err.contains("output mode 0"), "{err}");
    }

    #[test]
    fn a_provider_describe_must_be_a_provider_with_its_capabilities() {
        let check = |describe: &DescribeResponse| check_describe(describe, &PROVIDER, "echo");
        assert_eq!(
            check(&describe(PluginKind::Provider, "echo", false)),
            Ok(())
        );
        // A channel plugin installed as a provider is refused, by its kind.
        let err = check(&describe(PluginKind::Channel, "echo", true)).unwrap_err();
        assert!(err.contains("PLUGIN_KIND_CHANNEL"), "{err}");
        let err = check(&describe(PluginKind::Provider, "other", false)).unwrap_err();
        assert!(err.contains("\"other\""), "{err}");
        let mut none = describe(PluginKind::Provider, "echo", false);
        none.capabilities = None;
        let err = check(&none).unwrap_err();
        assert!(err.contains("provider capabilities"), "{err}");
    }

    #[test]
    fn an_environment_describe_must_be_an_environment_with_its_capabilities() {
        use doozers_proto::environment::v1::EnvironmentCapabilities;
        let environment = |kind: PluginKind, name: &str| DescribeResponse {
            kind: kind.into(),
            name: name.to_owned(),
            version: "1.0".to_owned(),
            requested_grants: None,
            capabilities: Some(describe_response::Capabilities::Environment(
                EnvironmentCapabilities::default(),
            )),
            ..DescribeResponse::default()
        };
        let check = |describe: &DescribeResponse| check_describe(describe, &ENVIRONMENT, "docker");
        assert_eq!(
            check(&environment(PluginKind::Environment, "docker")),
            Ok(())
        );
        // A channel plugin installed as an environment is refused, by its kind.
        let err = check(&environment(PluginKind::Channel, "docker")).unwrap_err();
        assert!(err.contains("PLUGIN_KIND_CHANNEL"), "{err}");
        assert!(err.contains("PLUGIN_KIND_ENVIRONMENT"), "{err}");
        let err = check(&environment(PluginKind::Environment, "other")).unwrap_err();
        assert!(err.contains("\"other\""), "{err}");
        // The right kind with another kind's capabilities.
        let mut channel_caps = describe(PluginKind::Environment, "docker", true);
        let err = check(&channel_caps).unwrap_err();
        assert!(err.contains("no environment capabilities"), "{err}");
        channel_caps.capabilities = None;
        assert!(check(&channel_caps).is_err());
        // And an environment's describe is no channel's.
        let err = check_describe(
            &environment(PluginKind::Environment, "docker"),
            &CHANNEL,
            "docker",
        )
        .unwrap_err();
        assert!(err.contains("PLUGIN_KIND_ENVIRONMENT"), "{err}");
    }
}

//! Test setup: toolset instances added to a loaded [`Config`], as the toolset host makes them
//! run (PLAN section 7.10). `doozers.toml` ignores a `[toolset.<name>]` table with `url`, and a
//! stdio table only defines a plugin.

use std::collections::BTreeMap;

use doozers_store::InstanceId;

use super::{Config, RemoteContext, Secrets, ToolsetSpec, instance_hash, remote_toolset};
use crate::net::AddressPolicy;
use crate::paths::DataRoot;

/// The id the next test instance gets.
fn next_id(config: &Config) -> InstanceId {
    InstanceId::new(i64::try_from(config.toolsets.len()).unwrap() + 1)
}

/// Adds each `(name, spec)` to `config` as a running remote toolset, in order. `spec` is TOML text
/// with the keys of a toolset (`url = "https://example.com/mcp"`), at the top level, as
/// [`ToolsetSpec::from_toml`] reads it. Credentials that are references resolve against the
/// `secrets.toml` of `root` as it is now, and no environment.
///
/// # Panics
///
/// If a spec doesn't parse or validate.
pub(crate) fn add_toolsets<N: AsRef<str>, S: AsRef<str>>(
    root: &DataRoot,
    config: &mut Config,
    toolsets: impl IntoIterator<Item = (N, S)>,
) {
    let secrets =
        Secrets::load(&root.secrets_file()).unwrap_or_else(|error| panic!("secrets: {error}"));
    for (name, spec) in toolsets {
        let (name, spec) = (name.as_ref(), spec.as_ref());
        let parsed =
            ToolsetSpec::from_toml(spec).unwrap_or_else(|error| panic!("toolset {name}: {error}"));
        let instance = remote_toolset(
            &RemoteContext {
                root,
                secrets: &secrets,
                env: &|_| None,
            },
            next_id(config),
            name,
            &parsed,
            AddressPolicy::unrestricted(),
            parsed.config_hash(),
        )
        .unwrap_or_else(|error| panic!("toolset {name}: {error}"));
        config.toolsets.insert(instance.name.clone(), instance);
    }
}

/// Makes each stdio `[toolset.<name>]` table of `config` run as the instance `<name>` of the
/// plugin `<name>`, with no value for any field, as the first start imports a table that has no
/// `env`.
pub(crate) fn run_plugins(config: &mut Config) {
    let plugins: Vec<_> = config.toolset_plugins.values().cloned().collect();
    for plugin in plugins {
        let hash = instance_hash(&plugin.config_hash, &serde_json::json!({}));
        let instance = plugin.instance(
            next_id(config),
            plugin.name.clone(),
            &BTreeMap::new(),
            AddressPolicy::unrestricted(),
            hash,
        );
        config.toolsets.insert(instance.name.clone(), instance);
    }
}

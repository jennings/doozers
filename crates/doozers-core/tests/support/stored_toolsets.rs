//! Toolset instances for a test configuration: they reach the running configuration as the toolset
//! host makes them (PLAN section 7.10). A remote server is built from a spec written as TOML, and
//! a stdio `[toolset.<name>]` table, which only defines a plugin, runs as an instance of the same
//! name.
#![allow(dead_code)] // Each test file uses a part of it.

use std::collections::BTreeMap;

use doozers_core::config::{Config, RemoteContext, Secrets, ToolsetSpec, remote_toolset};
use doozers_core::net::AddressPolicy;
use doozers_core::paths::DataRoot;
use doozers_store::InstanceId;

/// The id the next test instance gets.
fn next_id(config: &Config) -> InstanceId {
    InstanceId::new(i64::try_from(config.toolsets.len()).unwrap() + 1)
}

/// Adds each `(name, spec)` to `config` as a running remote toolset, in order. `spec` is TOML text
/// with the keys of a toolset (`url = "https://example.com/mcp"`), at the top level. Credentials
/// that are references resolve against the `secrets.toml` of `root` as it is now, and no
/// environment.
///
/// # Panics
///
/// If a spec doesn't parse or validate.
pub fn add_toolsets(root: &DataRoot, config: &mut Config, toolsets: &[(&str, &str)]) {
    let secrets =
        Secrets::load(&root.secrets_file()).unwrap_or_else(|error| panic!("secrets: {error}"));
    for (name, spec) in toolsets {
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
pub fn run_plugins(config: &mut Config) {
    let plugins: Vec<_> = config.toolset_plugins.values().cloned().collect();
    for plugin in plugins {
        let instance = plugin.instance(
            next_id(config),
            plugin.name.clone(),
            &BTreeMap::new(),
            AddressPolicy::unrestricted(),
            plugin.config_hash,
        );
        config.toolsets.insert(instance.name.clone(), instance);
    }
}

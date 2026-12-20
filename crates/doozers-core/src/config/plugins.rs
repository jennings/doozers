//! Plugins: what a `[<kind>.<name>]` table defines, and the built-ins that need no table (PLAN
//! sections 7.1 and 11.2).
//!
//! A table defines the plugin `<name>`. Its `component` (default: the table name) is a built-in or
//! the binary `doozers-<kind>-<component>`; `address` points at a remote plugin, and a stdio
//! toolset's table names the `command` to run. The built-ins are available under their own names
//! without a table, so a table only defines a plugin the core doesn't have, or reuses a built-in
//! under another name (`[provider.ollama] component = "openai"`).
//!
//! Until instances are stored in the database, a table also carries the settings of its one
//! instance, which is why [`Config::providers`] and the other maps still hold them. This module
//! only answers which plugins exist and where each runs.

use std::collections::BTreeMap;

use doozers_types::Kind;
use url::Url;

use super::Config;
use super::instances::{ChannelRuntime, EnvironmentRuntime, ProviderRuntime};
use super::names::InstanceName;

/// A plugin: a built-in, or one a `[<kind>.<name>]` table defines.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Plugin {
    /// The kind.
    pub kind: Kind,
    /// The plugin's name: the table name, or the built-in's own name.
    pub name: InstanceName,
    /// The component it runs: a built-in's name, or `<component>` of the binary
    /// `doozers-<kind>-<component>`. A stdio toolset has none, so this is its `command`.
    pub component: String,
    /// Whether a table in `doozers.toml` defines it.
    pub source: PluginSource,
    /// Where it runs.
    pub location: PluginLocation,
}

/// What defines a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSource {
    /// Always available, with no table.
    BuiltIn,
    /// A `[<kind>.<name>]` table of `doozers.toml`.
    Table,
}

/// Where a plugin runs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginLocation {
    /// Compiled into the core.
    BuiltIn,
    /// A binary the core launches, `doozers-<kind>-<component>`.
    Binary(String),
    /// A stdio MCP server the core launches: its `command`.
    Command(String),
    /// A plugin someone else runs, at this address. The core connects with the credentials of its
    /// `plugins` row.
    Remote(Url),
}

impl Plugin {
    /// Whether the core connects to it, with credentials set in the web UI.
    pub fn is_remote(&self) -> bool {
        matches!(self.location, PluginLocation::Remote(_))
    }
}

impl Config {
    /// Every plugin: the built-ins this core has (`Builtins`), each replaced by the table of the
    /// same name if there is one, and the tables that define others. A stored toolset is an
    /// instance of the `mcp` built-in, not a plugin of its own. Sorted by kind, then name.
    pub fn plugins(&self) -> Vec<Plugin> {
        let mut plugins: BTreeMap<(Kind, String), Plugin> = BTreeMap::new();
        let mut add = |plugin: Plugin| {
            plugins.insert(
                (plugin.kind, plugin.name.as_str().to_ascii_lowercase()),
                plugin,
            );
        };
        for kind in Kind::ALL {
            for name in self.builtins.names(kind) {
                add(Plugin {
                    kind,
                    name: InstanceName::new(*name).expect("a built-in name is valid"),
                    component: (*name).to_owned(),
                    source: PluginSource::BuiltIn,
                    location: PluginLocation::BuiltIn,
                });
            }
        }
        let table = |kind, name: &InstanceName, component: &str, location| Plugin {
            kind,
            name: name.clone(),
            component: component.to_owned(),
            source: PluginSource::Table,
            location,
        };
        for provider in self.providers.values() {
            let location = match &provider.runtime {
                ProviderRuntime::BuiltIn => PluginLocation::BuiltIn,
                ProviderRuntime::Plugin(launch) => PluginLocation::Binary(launch.binary.clone()),
                ProviderRuntime::Remote(remote) => PluginLocation::Remote(remote.url.clone()),
            };
            add(table(
                Kind::Provider,
                &provider.name,
                &provider.component,
                location,
            ));
        }
        for channel in self.channels.values() {
            let location = match &channel.runtime {
                ChannelRuntime::BuiltIn => PluginLocation::BuiltIn,
                ChannelRuntime::Plugin(launch) => PluginLocation::Binary(launch.binary.clone()),
                ChannelRuntime::Remote(remote) => PluginLocation::Remote(remote.url.clone()),
            };
            add(table(
                Kind::Channel,
                &channel.name,
                &channel.component,
                location,
            ));
        }
        for environment in self.environments.values() {
            let location = match &environment.runtime {
                EnvironmentRuntime::Plugin(launch) => PluginLocation::Binary(launch.binary.clone()),
                EnvironmentRuntime::Remote(remote) => PluginLocation::Remote(remote.url.clone()),
            };
            add(table(
                Kind::Environment,
                &environment.name,
                &environment.component,
                location,
            ));
        }
        for plugin in self.toolset_plugins.values() {
            add(table(
                Kind::Toolset,
                &plugin.name,
                &plugin.server.command,
                PluginLocation::Command(plugin.server.command.clone()),
            ));
        }
        plugins.into_values().collect()
    }
}

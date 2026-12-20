//! Component instances: `[provider.<instance>]`, `[channel.<instance>]`,
//! `[environment.<instance>]`, and `[toolset.<instance>]` (PLAN sections 7.2, 7.6, 7.10, 11.2).
//!
//! Every key at the instance level belongs to the core; only `config` goes to the component. A
//! key that has no effect on an instance of its shape (e.g. `sandbox` on a built-in channel) is an
//! error, not silently ignored. A key the core doesn't know at all is ignored and reported
//! (`Config::unknown_keys`), which serde finds for the typed tables and `auth` finds by hand.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use doozers_plugin_sdk::config::{ByteSize, HumanDuration};
use doozers_store::InstanceId;
use doozers_types::{InstanceField, Kind, UserId, check_fields};
use serde::Deserialize;
use serde::Serialize;
use serde::ser::Serializer;
use url::{Host, Url};

use super::error::{ConfigError, KeyPath, Position};
use super::hash::ConfigHash;
use super::legacy::{Purpose, Reference, Resolver};
use super::names::{
    Builtins, Component, InstanceName, MCP_TOOLSET, invalid_name_reason, is_valid_name,
};
use super::plugin_config::PluginConfig;
use super::sandbox::{self, Grants, Protected, SandboxSpec};
use super::secrets::{REDACTED, Secret};
use super::toolset::ToolsetError;
use super::toolset_fields::ToolsetField;
use crate::net::AddressPolicy;
use crate::paths::DataRoot;
use crate::sandbox::DERIVED_ENV;

/// The largest blob the core fetches from a plugin when the instance sets no `max_blob`: 50 MiB
/// (PLAN section 8.3).
pub const DEFAULT_MAX_BLOB: u64 = 50 << 20;

/// A toolset's per-call deadline when the instance sets no `deadline`: 5 minutes.
pub const DEFAULT_TOOL_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// How long one call to a channel plugin to send a message may take when the instance sets no
/// `deadline`: 5 minutes. A call that takes longer fails as unavailable, and the outbox sends it
/// again.
pub const DEFAULT_SEND_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// How many calls to send a message the core makes to a channel plugin at once when the instance
/// sets no `concurrency`: 16.
pub const DEFAULT_SEND_CONCURRENCY: u32 = 16;

/// How long a completion of a provider plugin may take, from the call to the end of its response
/// stream, when the plugin's table sets no `deadline`: 10 minutes. A completion that takes longer
/// fails as unavailable.
pub const DEFAULT_COMPLETE_DEADLINE: Duration = Duration::from_secs(10 * 60);

/// How many completions the core has open on one instance of a provider plugin at once when the
/// plugin's table sets no `concurrency`: 16. A request beyond that waits for one to end.
pub const DEFAULT_COMPLETE_CONCURRENCY: u32 = 16;

/// How long an environment's workspace may sit unused before it is stopped when the instance sets
/// no `stop_after`: 30 minutes (PLAN section 8.8).
pub const DEFAULT_STOP_AFTER: Duration = Duration::from_secs(30 * 60);

/// How long an environment's workspace may sit unused before it is deleted when the instance sets
/// no `delete_after`: 30 days (PLAN section 8.8).
pub const DEFAULT_DELETE_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A `[provider.<instance>]`: the plugin `<instance>`, which provider instances are of (PLAN
/// sections 4.1 and 7.1). A built-in component has the `config` its first instance is imported
/// from. A provider plugin, launched or remote, has none: its instances are added in the web UI.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProviderInstance {
    /// The instance name.
    pub name: InstanceName,
    /// The provider component: a built-in such as `openai`, or `<component>` of the binary
    /// `doozers-provider-<component>`.
    pub component: String,
    /// Where the component runs.
    pub runtime: ProviderRuntime,
    /// How long one completion of the plugin may take: [`DEFAULT_COMPLETE_DEADLINE`] unless set.
    /// Unused for a built-in.
    pub deadline: Duration,
    /// How many completions the core has open on one instance of the plugin at once:
    /// [`DEFAULT_COMPLETE_CONCURRENCY`] unless set. Unused for a built-in.
    pub concurrency: u32,
    /// The `config` table for the component, which the first start imports. Always empty for a
    /// plugin.
    pub config: PluginConfig,
    /// The hash of the instance's table as written (PLAN section 7.9).
    pub config_hash: ConfigHash,
}

/// Where a provider runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ProviderRuntime {
    /// Compiled into the core.
    BuiltIn,
    /// A plugin binary the core launches, one process for each instance.
    Plugin(Launch),
    /// A plugin someone else runs, reached over TCP, one connection for each instance (PLAN
    /// section 7.6).
    Remote(RemoteAddress),
}

/// A `[channel.<instance>]`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ChannelInstance {
    /// The instance name.
    pub name: InstanceName,
    /// The component name, e.g. `irc`. Remote channels have one too: identity namespaces must
    /// start with it (PLAN section 3.2).
    pub component: String,
    /// Where the component runs.
    pub runtime: ChannelRuntime,
    /// The largest blob the core fetches from the plugin, in bytes (PLAN section 8.3).
    /// [`DEFAULT_MAX_BLOB`] unless set; unused for built-ins.
    pub max_blob: u64,
    /// How long one call to the plugin to send a message may take: [`DEFAULT_SEND_DEADLINE`]
    /// unless set. A plugin table's value is the most an instance of it can ask for; unused for
    /// built-ins.
    pub deadline: Duration,
    /// How many calls to send a message the core makes to the plugin at once, at most:
    /// [`DEFAULT_SEND_CONCURRENCY`] unless set. A plugin table's value is the most an instance of
    /// it can ask for; unused for built-ins.
    pub concurrency: u32,
    /// The `config` table for the component.
    pub config: PluginConfig,
    /// The hash of the instance's table as written, for the `Describe` cache (PLAN section 7.9).
    pub config_hash: ConfigHash,
}

/// Where a channel runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ChannelRuntime {
    /// Compiled into the core.
    BuiltIn,
    /// A plugin binary the core launches.
    Plugin(Launch),
    /// A plugin someone else runs, reached over TCP (PLAN section 7.6).
    Remote(RemoteAddress),
}

/// A channel instance as the running configuration knows it: what the router, the routes pages,
/// the scheduler, and the plugin listing need to name it. The instance's settings are in the
/// database ([`crate::instances`]), and what runs it is in the plugin host.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChannelInstanceRecord {
    /// The instance name.
    pub name: InstanceName,
    /// The plugin it is of: the name of its `[channel.<plugin>]` table, or of the built-in.
    pub plugin: InstanceName,
    /// The component the plugin runs, `<component>` of the binary `doozers-channel-<component>`,
    /// or empty if the plugin isn't defined now. Identity namespaces start with it.
    pub component: String,
}

impl ChannelInstanceRecord {
    /// The instance `name` of `plugin`, which runs `component`.
    pub fn new(name: InstanceName, plugin: InstanceName, component: impl Into<String>) -> Self {
        Self {
            name,
            plugin,
            component: component.into(),
        }
    }
}

/// An `[environment.<instance>]`: isolated workspaces for an agent's workspace tools, provided by
/// a plugin (PLAN section 8.8).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EnvironmentInstance {
    /// The instance name.
    pub name: InstanceName,
    /// The component name, e.g. `docker`: the binary is `doozers-environment-<component>`.
    pub component: String,
    /// Where the plugin runs. Never built in: every environment is a plugin.
    pub runtime: EnvironmentRuntime,
    /// The `config` table for the plugin. Empty for a remote environment, whose settings live in
    /// its own configuration file.
    pub config: PluginConfig,
    /// What the model is told about the environment: what it is for and what runs in it.
    /// Empty unless set.
    pub description: String,
    /// Stop a workspace after this long without use. [`DEFAULT_STOP_AFTER`] unless set.
    pub stop_after: Duration,
    /// Delete a workspace after this long without use. [`DEFAULT_DELETE_AFTER`] unless set.
    pub delete_after: Duration,
    /// The hash of the instance's table as written, for the `Describe` cache (PLAN section 7.9).
    pub config_hash: ConfigHash,
}

/// Where an environment runs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EnvironmentRuntime {
    /// A plugin binary the core launches.
    Plugin(Launch),
    /// A plugin someone else runs, reached over TCP (PLAN section 7.6).
    Remote(RemoteAddress),
}

/// A plugin binary the core launches under the sandbox.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Launch {
    /// The binary name, `doozers-<kind>-<component>`, found in `<root>/plugins/` or on `$PATH`.
    pub binary: String,
    /// The sandbox it runs in.
    pub sandbox: Sandbox,
}

/// How a launched plugin or stdio toolset is sandboxed (PLAN section 12).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Sandbox {
    /// `unsandboxed = true`: launch without a sandbox, with a warning at every launch. `grants`
    /// is then the default and unused.
    pub unsandboxed: bool,
    /// The `sandbox` grants, with the kind's network default applied.
    pub grants: Grants,
}

/// Where a remote plugin is: its `address` (PLAN section 7.6). The credentials the core connects
/// with aren't here. They are set in the web UI and kept in the secret store
/// ([`crate::plugins`]); `doozers.toml` only has them for the one-time import
/// ([`LegacyAuth`]).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RemoteAddress {
    /// `http` or `https`. Plain `http` to a host other than loopback requires `insecure`.
    pub url: Url,
    /// `insecure = true`: allow plain text to a non-loopback host.
    pub insecure: bool,
}

/// The `auth` of a remote plugin's table in `doozers.toml`, read for the one-time import into the
/// web UI's credentials. It is not checked until then: once the import has run, the core ignores
/// it, so a problem in it (a secret that is gone) must not stop startup.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LegacyAuth {
    /// Where it is, `channel.mail.auth`.
    pub key: KeyPath,
    /// The credentials with their references resolved, or why they can't be: the message names
    /// the key and never quotes a credential.
    pub auth: Result<Auth, String>,
}

/// A remote toolset: an MCP server at `url` (PLAN section 7.6).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Remote {
    /// `http` or `https`. Plain `http` to a host other than loopback requires `insecure`.
    pub url: Url,
    /// How the core authenticates to it, if at all.
    pub auth: Option<Auth>,
    /// `insecure = true`: allow plain text to a non-loopback host.
    pub insecure: bool,
}

/// How the core authenticates to a remote component: `auth = { bearer = ... }`,
/// `auth = { basic = { ... } }` (remote toolsets only), or `auth = { oauth = { ... } }`. A remote
/// toolset keeps it in its spec. A remote plugin has it in the web UI ([`crate::plugins`]), and in
/// `doozers.toml` only for the one-time import.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Auth {
    /// A static bearer token.
    Bearer(Secret),
    /// HTTP basic authentication; remote toolsets only.
    Basic {
        /// The user name, which can't contain `:`.
        username: String,
        /// The password.
        password: Secret,
    },
    /// OAuth 2.0 client credentials; only in the `auth` of a remote plugin's table, which is
    /// imported once.
    OAuth(Box<OAuthClientCredentials>),
    /// OAuth 2.1 authorization code sign-in, each user with their own account; remote toolsets
    /// only.
    UserOAuth(Box<UserOAuth>),
}

/// `auth = { oauth = { ... } }` of a remote toolset: each user signs in to the server with their
/// own account (the authorization code grant with PKCE), and the core sends that user's token on
/// their calls. The server's authorization endpoints are discovered from its URL.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UserOAuth {
    /// The client id registered with the authorization server. `None` to register a client
    /// dynamically, if the server allows it.
    pub client_id: Option<String>,
    /// The client secret, for a confidential client. Needs `client_id`.
    pub client_secret: Option<Secret>,
    /// Scopes to request; the server's choice if empty.
    pub scopes: Vec<String>,
}

/// OAuth 2.0 client credentials grant settings.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OAuthClientCredentials {
    /// The token endpoint (`https`, or `http` to loopback).
    pub token_url: Url,
    /// The client id.
    pub client_id: String,
    /// The client secret.
    pub client_secret: Secret,
    /// Scopes to request; none if empty.
    pub scopes: Vec<String>,
}

/// A stdio `[toolset.<name>]` table: the plugin `<name>`, which instances of the toolset kind are
/// of (PLAN sections 7.1 and 7.10). It holds what every instance's server shares: the program, its
/// arguments, the environment variables that aren't an instance's to set, the sandbox, and the
/// limits. The settings an instance fills in are its `fields`, each an environment variable.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ToolsetPlugin {
    /// The plugin's name, which is also the name of the instance the first start imports from the
    /// table.
    pub name: InstanceName,
    /// The server every instance runs. Its `env` is what the table sets for no field.
    pub server: StdioServer,
    /// How long one tool call may run. [`DEFAULT_TOOL_DEADLINE`] unless set.
    pub deadline: Duration,
    /// `parallel = true`: every tool of the plugin's instances is parallel-safe (PLAN section 6.3).
    pub parallel: bool,
    /// Skill directories the instances offer (absolute paths).
    pub skills: Vec<PathBuf>,
    /// The settings an instance fills in, from `fields`: each an environment variable the server
    /// gets, or its default.
    pub fields: Vec<InstanceField>,
    /// What the table's `env` sets for a variable that a field declares, by name. The first start
    /// imports each as the first instance's value for the field, and ignores it after that.
    pub field_env: BTreeMap<String, TableEnv>,
    /// The hash of the table as written, for the tool-list cache (PLAN section 7.9).
    pub config_hash: ConfigHash,
}

/// One value of a stdio toolset table's `env`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TableEnv {
    /// The value, with a reference of a declared field resolved for the import. The reason
    /// there is none if the reference can't be resolved: it names the key and the secret or
    /// variable, never a value.
    pub value: Result<Secret, String>,
    /// Whether the table gave it as a reference (`{ secret = ".." }` or `{ env = ".." }`) rather
    /// than as text.
    pub reference: bool,
}

impl ToolsetPlugin {
    /// The instance `id` called `name` of this plugin, with `values` for its fields, by variable
    /// name: a field with no value gets its default. `addresses` limits what a remote server's
    /// connections may reach (a stdio server has its sandbox instead). `config_hash` is the hash
    /// of the plugin's table and the instance's settings.
    pub fn instance(
        &self,
        id: InstanceId,
        name: InstanceName,
        values: &BTreeMap<String, String>,
        addresses: AddressPolicy,
        settings_hash: ConfigHash,
    ) -> ToolsetInstance {
        let mut server = self.server.clone();
        for field in &self.fields {
            let value = values
                .get(&field.key)
                .filter(|value| !value.trim().is_empty())
                .cloned()
                .or_else(|| match &field.default {
                    Some(serde_json::Value::String(default)) => Some(default.clone()),
                    _ => None,
                });
            if let Some(value) = value {
                server.env.insert(field.key.clone(), Secret::new(value));
            }
        }
        ToolsetInstance {
            id,
            name,
            plugin: self.name.to_string(),
            transport: ToolsetTransport::Stdio(server),
            deadline: self.deadline,
            parallel: self.parallel,
            skills: self.skills.clone(),
            addresses,
            owner: None,
            config_hash: settings_hash,
        }
    }
}

/// A toolset instance as it runs (PLAN section 7.10): a stdio server of a plugin with the
/// environment its instance's settings make, or a remote MCP server of the built-in `mcp` plugin.
/// Built from an instance's row and secrets by the toolset host; nothing in `doozers.toml` makes
/// one.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ToolsetInstance {
    /// The row id. The instance's data directory, tool-list cache, sandbox spec, and users'
    /// tokens are keyed by it, so a rename moves nothing.
    pub id: InstanceId,
    /// The instance name, also the tool prefix: the instance `github` gives
    /// `github__create_issue`.
    pub name: InstanceName,
    /// The plugin it is of: `mcp`, or the name of a `[toolset.<name>]` table.
    pub plugin: String,
    /// How the core reaches the server.
    pub transport: ToolsetTransport,
    /// How long one tool call may run. [`DEFAULT_TOOL_DEADLINE`] unless set.
    pub deadline: Duration,
    /// `parallel = true`: every tool of this instance is parallel-safe (PLAN section 6.3).
    pub parallel: bool,
    /// Skill directories the toolset offers (absolute paths).
    pub skills: Vec<PathBuf>,
    /// The addresses a remote server's connections and OAuth requests may reach:
    /// [`AddressPolicy::unrestricted`] for a global instance, which an admin made, and the user
    /// policy for a user's own ([`CoreConfig::addresses_for`](super::CoreConfig::addresses_for)).
    pub addresses: AddressPolicy,
    /// The user who owns the instance, or `None` for a global one. A user's instance is used by
    /// that user's agents only, and its tools are named `my_<name>__<tool>`.
    pub owner: Option<UserId>,
    /// The hash of the plugin's table and the instance's settings, secrets left out, for the
    /// tool-list cache (PLAN section 7.9).
    pub config_hash: ConfigHash,
}

impl ToolsetInstance {
    /// The same instance, owned by `owner` (`None`: a global one).
    #[must_use]
    pub fn owned_by(mut self, owner: Option<UserId>) -> Self {
        self.owner = owner;
        self
    }

    /// What an agent calls this instance's tools by: the instance's name for a global instance, and
    /// `my_<name>` for a user's own. A tool is `<prefix>__<tool>`.
    pub fn prefix(&self) -> String {
        tool_prefix(self.owner.as_ref(), &self.name)
    }
}

/// What a tool name starts with, before `__`: `<name>` for a global instance, `my_<name>` for an
/// instance that `owner` owns. A `_` in it marks a user's instance, because names never have one.
pub fn tool_prefix(owner: Option<&UserId>, name: &InstanceName) -> String {
    match owner {
        None => name.to_string(),
        Some(_) => format!("{TOOL_USER_PREFIX}{name}"),
    }
}

/// What a user's tool prefix starts with.
pub const TOOL_USER_PREFIX: &str = "my_";

/// How the core reaches a toolset.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ToolsetTransport {
    /// A server the core launches and talks to over stdin and stdout.
    Stdio(StdioServer),
    /// A remote server over streamable HTTP.
    Http(Remote),
}

/// A stdio MCP server the core launches under the sandbox.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StdioServer {
    /// `command`: an absolute path, or a bare name to look up on the operator's `$PATH`.
    pub command: String,
    /// Arguments, passed unchanged.
    pub args: Vec<String>,
    /// Environment variables to add, by name. Values may come from secret references.
    pub env: BTreeMap<String, Secret>,
    /// Stop the server after this long without calls; off unless set (PLAN section 7.5).
    pub idle_stop: Option<Duration>,
    /// The sandbox it runs in.
    pub sandbox: Sandbox,
}

// `config`, `auth`, and `env` may hold credentials, so they're taken as raw TOML values and
// checked by hand: serde's type errors quote the offending value.

#[derive(Debug, Deserialize)]
pub(crate) struct RawProvider {
    component: Option<String>,
    config: Option<toml::Value>,
    address: Option<String>,
    auth: Option<toml::Value>,
    insecure: Option<bool>,
    deadline: Option<HumanDuration>,
    concurrency: Option<u32>,
    sandbox: Option<SandboxSpec>,
    unsandboxed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawChannel {
    component: Option<String>,
    config: Option<toml::Value>,
    address: Option<String>,
    auth: Option<toml::Value>,
    insecure: Option<bool>,
    max_blob: Option<ByteSize>,
    deadline: Option<HumanDuration>,
    concurrency: Option<u32>,
    sandbox: Option<SandboxSpec>,
    unsandboxed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawEnvironment {
    component: Option<String>,
    config: Option<toml::Value>,
    address: Option<String>,
    auth: Option<toml::Value>,
    insecure: Option<bool>,
    sandbox: Option<SandboxSpec>,
    unsandboxed: Option<bool>,
    description: Option<String>,
    stop_after: Option<HumanDuration>,
    delete_after: Option<HumanDuration>,
}

/// One toolset as written: the keys of a `[toolset.<name>]` table, deserializable from TOML and
/// from JSON (the form the web UI stores) with the same keys.
///
/// Nothing is checked yet beyond each value's type. [`validate_toolset`](super::validate_toolset)
/// turns it into a [`ToolsetInstance`], resolving credentials.
///
/// Credentials stay unresolved. `auth` is `{ bearer = <credential> }` or
/// `{ basic = { username, password = <credential> } }`, and the values of `env` are credentials;
/// a credential is a plain string or a reference, `{ secret = "<name>" }` (from `secrets.toml`) or
/// `{ env = "<VAR>" }`. `env` and `auth` are therefore raw values that validation checks by hand:
/// serde's type errors quote the offending value. `Debug` leaves both out.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolsetSpec {
    /// `command`: the stdio server to run, an absolute path or a program name on `$PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// `args`: arguments for the stdio server, passed unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// `env`: a table of environment variable names to credentials, for the stdio server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<toml::Value>,
    /// `fields`: the environment variables each instance of the stdio server fills in, by name.
    /// The instance sets them in `env`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<BTreeMap<String, ToolsetField>>,
    /// `url`: the address of a remote server, which makes the toolset remote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `auth`: how to authenticate to a remote server, `{ bearer = <credential> }`,
    /// `{ basic = { username, password = <credential> } }`, or `{ oauth = { ... } }`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<toml::Value>,
    /// `insecure`: allow plain `http` to a host other than loopback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insecure: Option<bool>,
    /// `deadline`: how long one tool call may run, e.g. `"90s"`.
    #[serde(
        serialize_with = "serialize_duration",
        skip_serializing_if = "Option::is_none"
    )]
    pub deadline: Option<HumanDuration>,
    /// `idle_stop`: stop the stdio server after this long without calls.
    #[serde(
        serialize_with = "serialize_duration",
        skip_serializing_if = "Option::is_none"
    )]
    pub idle_stop: Option<HumanDuration>,
    /// `parallel`: every tool of the toolset is parallel-safe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<bool>,
    /// `skills`: absolute paths of skill directories the toolset offers.
    #[serde(
        serialize_with = "serialize_paths",
        skip_serializing_if = "Option::is_none"
    )]
    pub skills: Option<Vec<PathBuf>>,
    /// `sandbox`: what the stdio server may reach.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxSpec>,
    /// `unsandboxed`: run the stdio server without a sandbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsandboxed: Option<bool>,
}

impl ToolsetSpec {
    /// Parses a spec from JSON, with the same keys as a `[toolset.<name>]` table. Keys the spec
    /// doesn't have are ignored, as in `doozers.toml`.
    ///
    /// # Errors
    ///
    /// The key whose value has the wrong type, or the syntax error at the root. The reason can
    /// quote values of the keys that aren't credentials (`env` and `auth` take any value here,
    /// and validation reports them without quoting).
    pub fn from_json(json: &str) -> Result<Self, ToolsetError> {
        let mut deserializer = serde_json::Deserializer::from_str(json);
        serde_path_to_error::deserialize(&mut deserializer).map_err(|e| ToolsetError {
            key: KeyPath::from(e.path()),
            reason: e.inner().to_string(),
        })
    }

    /// Parses a spec from TOML text: the keys of a `[toolset.<name>]` table, at the top level of
    /// the text (as [`to_toml`](Self::to_toml) writes them). Unlike `doozers.toml`, where an
    /// unknown key is a warning, a key the spec doesn't have is an error, so a typo in a file
    /// given to `doozers toolset set` isn't silently dropped.
    ///
    /// # Errors
    ///
    /// The key whose value has the wrong type or that the spec doesn't have, or the syntax error
    /// at the root, with its line and column. As for [`from_json`](Self::from_json), the reason
    /// can quote values of the keys that aren't credentials.
    pub fn from_toml(text: &str) -> Result<Self, ToolsetError> {
        let position = |error: &toml::de::Error| {
            error
                .span()
                .map(|span| Position::of_offset(text, span.start))
                .map(|at| format!("line {}, column {}", at.line, at.column))
        };
        let deserializer = toml::Deserializer::parse(text).map_err(|error| ToolsetError {
            key: KeyPath::root(),
            reason: match position(&error) {
                Some(at) => format!("invalid TOML at {at}: {}", error.message()),
                None => format!("invalid TOML: {}", error.message()),
            },
        })?;
        let mut unknown = Vec::new();
        let mut record = |path: serde_ignored::Path<'_>| unknown.push(KeyPath::from(&path));
        let spec = serde_path_to_error::deserialize(serde_ignored::Deserializer::new(
            deserializer,
            &mut record,
        ))
        .map_err(
            |error: serde_path_to_error::Error<toml::de::Error>| ToolsetError {
                key: KeyPath::from(error.path()),
                reason: match position(error.inner()) {
                    Some(at) => format!("{} (at {at})", error.inner().message()),
                    None => error.inner().message().to_owned(),
                },
            },
        )?;
        match unknown.into_iter().next() {
            Some(key) => Err(ToolsetError {
                key,
                reason: "unknown key".to_owned(),
            }),
            None => Ok(spec),
        }
    }

    /// The spec as TOML text, the keys of a `[toolset.<name>]` table at the top level, with
    /// credentials as references, as they were written ([`from_toml`](Self::from_toml) reads it
    /// back as the same spec). Durations are whole milliseconds (`"300000ms"`).
    ///
    /// # Errors
    ///
    /// The spec can't be written as TOML: an `env` or `auth` that isn't a table with values TOML
    /// can hold. A validated spec can.
    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        // Through a table, which writes the values of each table before its sub-tables, however
        // the spec's fields are ordered.
        toml::to_string(&toml::Table::try_from(self)?)
    }

    /// The hash of the spec for the tool-list cache (PLAN section 7.9), over the spec's keys with
    /// credentials as written, as references, so it never depends on a resolved secret value.
    ///
    /// It doesn't depend on key order, or on how a duration is spelled (`"5m"` and `"300s"` hash
    /// alike), but only on what the spec says: unlike the hash of a `doozers.toml` table, it knows
    /// no keys the spec lacks.
    pub fn config_hash(&self) -> ConfigHash {
        let table = toml::Table::try_from(self)
            .expect("a spec serializes to a TOML table: durations and paths become strings");
        ConfigHash::of(&table)
    }
}

impl fmt::Debug for ToolsetSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolsetSpec")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &self.env.as_ref().map(|_| REDACTED))
            .field("fields", &self.fields)
            .field("url", &self.url)
            .field("auth", &self.auth.as_ref().map(|_| REDACTED))
            .field("insecure", &self.insecure)
            .field("deadline", &self.deadline)
            .field("idle_stop", &self.idle_stop)
            .field("parallel", &self.parallel)
            .field("skills", &self.skills)
            .field("sandbox", &self.sandbox)
            .field("unsandboxed", &self.unsandboxed)
            .finish()
    }
}

/// A duration as whole milliseconds (`"300000ms"`), so equal durations serialize alike however
/// they were spelled, and the result reads back as the same duration.
fn serialize_duration<S: Serializer>(
    duration: &Option<HumanDuration>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match duration {
        Some(HumanDuration(duration)) => {
            serializer.serialize_str(&format!("{}ms", duration.as_millis()))
        }
        None => serializer.serialize_none(),
    }
}

/// Paths as strings. TOML and JSON carry only UTF-8, so the lossy conversion changes only a path
/// built in code.
fn serialize_paths<S: Serializer>(
    paths: &Option<Vec<PathBuf>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match paths {
        Some(paths) => serializer.collect_seq(paths.iter().map(|path| path.to_string_lossy())),
        None => serializer.serialize_none(),
    }
}

/// What instance validation needs to know besides the raw table.
pub(crate) struct Ctx<'a> {
    pub file: &'a Path,
    pub root: &'a DataRoot,
    /// The local secret store's key file, which no grant may overlap.
    pub secret_key_file: &'a Path,
    pub builtins: &'a Builtins,
    pub resolver: &'a Resolver<'a>,
    /// What a credential that is a reference is for in the `auth` of a table or a spec:
    /// [`Purpose::Import`] for the `auth` of a remote plugin's table, which the first start
    /// imports, and [`Purpose::Ignored`] for the spec of a remote toolset, whose credentials are
    /// values.
    pub purpose: Purpose,
    /// The keys found in `auth` tables that nothing recognizes: ignored, and reported by the
    /// caller (the rest are found by serde, in `parse_toml_lenient`).
    pub unknown: RefCell<Vec<KeyPath>>,
    /// The `auth` of each remote plugin's table that has one, for the one-time import.
    pub legacy_auth: RefCell<BTreeMap<(Kind, InstanceName), LegacyAuth>>,
}

impl Ctx<'_> {
    fn err(&self, path: KeyPath, reason: impl Into<String>) -> ConfigError {
        ConfigError::at(self.file, path, reason)
    }

    /// Fails if `key` is set, saying why it doesn't apply.
    fn forbid(&self, path: &KeyPath, key: &str, set: bool, why: &str) -> Result<(), ConfigError> {
        if set {
            Err(self.err(path.key(key), format!("not allowed {why}")))
        } else {
            Ok(())
        }
    }

    /// The instance name (validated) and its path.
    fn name(&self, kind: Kind, name: &str) -> Result<(InstanceName, KeyPath), ConfigError> {
        let path = KeyPath::root().key(kind.as_str()).key(name);
        let name = InstanceName::new(name).map_err(|reason| self.err(path.clone(), reason))?;
        Ok((name, path))
    }

    /// The `component` key (default: the instance name), validated and resolved.
    fn component(
        &self,
        kind: Kind,
        path: &KeyPath,
        name: &InstanceName,
        component: Option<String>,
    ) -> Result<Component, ConfigError> {
        let component = component.unwrap_or_else(|| name.as_str().to_owned());
        if !is_valid_name(&component) {
            return Err(self.err(
                path.key("component"),
                invalid_name_reason("component", &component),
            ));
        }
        Ok(self.builtins.resolve(kind, &component))
    }

    fn config(
        &self,
        path: &KeyPath,
        config: Option<toml::Value>,
        purpose: Purpose,
    ) -> Result<PluginConfig, ConfigError> {
        PluginConfig::from_toml(
            self.file,
            &path.key("config"),
            config,
            self.resolver,
            purpose,
        )
    }

    pub fn provider(
        &self,
        name: &str,
        raw: RawProvider,
        config_hash: ConfigHash,
    ) -> Result<ProviderInstance, ConfigError> {
        let (name, path) = self.name(Kind::Provider, name)?;
        let component = self.component(Kind::Provider, &path, &name, raw.component)?;
        let no_config = || PluginConfig::from_settings(serde_json::json!({}), BTreeSet::default());
        let (runtime, config) = match (&component, raw.address) {
            (Component::BuiltIn { .. }, address) => {
                let why = "on a built-in provider";
                self.forbid(&path, "address", address.is_some(), why)?;
                self.forbid(&path, "auth", raw.auth.is_some(), why)?;
                self.forbid(&path, "insecure", raw.insecure.is_some(), why)?;
                self.forbid(&path, "sandbox", raw.sandbox.is_some(), why)?;
                self.forbid(&path, "unsandboxed", raw.unsandboxed.is_some(), why)?;
                self.forbid(&path, "deadline", raw.deadline.is_some(), why)?;
                self.forbid(&path, "concurrency", raw.concurrency.is_some(), why)?;
                let config = self.config(&path, raw.config, Purpose::Import)?;
                (ProviderRuntime::BuiltIn, config)
            }
            (Component::Plugin { .. }, Some(address)) => {
                let why = "on a remote provider (one with `address`)";
                self.forbid(&path, "sandbox", raw.sandbox.is_some(), why)?;
                self.forbid(&path, "unsandboxed", raw.unsandboxed.is_some(), why)?;
                self.forbid_plugin_keys(&path, &raw.config, &raw.auth)?;
                let address = self.address(&path, "address", &address, raw.insecure)?;
                (ProviderRuntime::Remote(address), no_config())
            }
            (Component::Plugin { binary, .. }, None) => {
                let why = "without `address`";
                self.forbid(&path, "insecure", raw.insecure.is_some(), why)?;
                self.forbid_plugin_keys(&path, &raw.config, &raw.auth)?;
                let launch = Launch {
                    binary: binary.clone(),
                    sandbox: self.sandbox(
                        Kind::Provider,
                        &path,
                        &name,
                        raw.sandbox,
                        raw.unsandboxed,
                    )?,
                };
                (ProviderRuntime::Plugin(launch), no_config())
            }
        };
        let deadline = raw.deadline.map_or(DEFAULT_COMPLETE_DEADLINE, |d| d.0);
        if deadline.is_zero() {
            return Err(self.err(path.key("deadline"), "must be longer than 0s"));
        }
        let concurrency = raw.concurrency.unwrap_or(DEFAULT_COMPLETE_CONCURRENCY);
        if concurrency == 0 {
            return Err(self.err(path.key("concurrency"), "must be at least 1"));
        }
        Ok(ProviderInstance {
            config,
            component: component.name().to_owned(),
            name,
            runtime,
            deadline,
            concurrency,
            config_hash,
        })
    }

    /// Refuses the keys a provider plugin's table can't have: its instances' settings are in the
    /// database, and its connection credentials are set in the web UI.
    fn forbid_plugin_keys(
        &self,
        path: &KeyPath,
        config: &Option<toml::Value>,
        auth: &Option<toml::Value>,
    ) -> Result<(), ConfigError> {
        self.forbid(
            path,
            "config",
            config.is_some(),
            "on a provider plugin: add an instance of it on the Model providers page, which \
             builds the form from the settings the plugin declares",
        )?;
        self.forbid(
            path,
            "auth",
            auth.is_some(),
            "on a provider plugin: an admin sets the credentials for a remote one on its page in \
             the web UI",
        )
    }

    pub fn channel(
        &self,
        name: &str,
        raw: RawChannel,
        config_hash: ConfigHash,
    ) -> Result<ChannelInstance, ConfigError> {
        let (name, path) = self.name(Kind::Channel, name)?;
        let component = self.component(Kind::Channel, &path, &name, raw.component)?;
        let runtime = match (&component, raw.address) {
            (Component::BuiltIn { .. }, address) => {
                let why = "on a built-in channel";
                self.forbid(&path, "address", address.is_some(), why)?;
                self.forbid(&path, "auth", raw.auth.is_some(), why)?;
                self.forbid(&path, "insecure", raw.insecure.is_some(), why)?;
                self.forbid(&path, "sandbox", raw.sandbox.is_some(), why)?;
                self.forbid(&path, "unsandboxed", raw.unsandboxed.is_some(), why)?;
                self.forbid(&path, "max_blob", raw.max_blob.is_some(), why)?;
                self.forbid(&path, "deadline", raw.deadline.is_some(), why)?;
                self.forbid(&path, "concurrency", raw.concurrency.is_some(), why)?;
                ChannelRuntime::BuiltIn
            }
            (Component::Plugin { .. }, Some(address)) => {
                let why = "on a remote channel (one with `address`)";
                self.forbid(&path, "sandbox", raw.sandbox.is_some(), why)?;
                self.forbid(&path, "unsandboxed", raw.unsandboxed.is_some(), why)?;
                let address = self.address(&path, "address", &address, raw.insecure)?;
                self.keep_legacy_auth(Kind::Channel, &name, &path, raw.auth);
                ChannelRuntime::Remote(address)
            }
            (Component::Plugin { binary, .. }, None) => {
                let why = "without `address`";
                self.forbid(&path, "auth", raw.auth.is_some(), why)?;
                self.forbid(&path, "insecure", raw.insecure.is_some(), why)?;
                ChannelRuntime::Plugin(Launch {
                    binary: binary.clone(),
                    sandbox: self.sandbox(
                        Kind::Channel,
                        &path,
                        &name,
                        raw.sandbox,
                        raw.unsandboxed,
                    )?,
                })
            }
        };
        let max_blob = raw.max_blob.map_or(DEFAULT_MAX_BLOB, |s| s.0);
        if max_blob == 0 {
            return Err(self.err(path.key("max_blob"), "must be more than 0 bytes"));
        }
        let deadline = raw.deadline.map_or(DEFAULT_SEND_DEADLINE, |d| d.0);
        if deadline.is_zero() {
            return Err(self.err(path.key("deadline"), "must be longer than 0s"));
        }
        let concurrency = raw.concurrency.unwrap_or(DEFAULT_SEND_CONCURRENCY);
        if concurrency == 0 {
            return Err(self.err(path.key("concurrency"), "must be at least 1"));
        }
        Ok(ChannelInstance {
            config: self.config(&path, raw.config, Purpose::Import)?,
            component: component.name().to_owned(),
            name,
            runtime,
            max_blob,
            deadline,
            concurrency,
            config_hash,
        })
    }

    pub fn environment(
        &self,
        name: &str,
        raw: RawEnvironment,
        config_hash: ConfigHash,
    ) -> Result<EnvironmentInstance, ConfigError> {
        let (name, path) = self.name(Kind::Environment, name)?;
        let (component, binary) =
            match self.component(Kind::Environment, &path, &name, raw.component)? {
                Component::Plugin { name, binary } => (name, binary),
                Component::BuiltIn { name } => {
                    return Err(self.err(
                        path.key("component"),
                        format!("no built-in environment {name:?}; environments are plugins"),
                    ));
                }
            };
        let runtime = match raw.address {
            Some(address) => {
                let why = "on a remote environment (one with `address`)";
                self.forbid(&path, "sandbox", raw.sandbox.is_some(), why)?;
                self.forbid(&path, "unsandboxed", raw.unsandboxed.is_some(), why)?;
                if raw.config.is_some() {
                    return Err(self.err(
                        path.key("config"),
                        "not allowed on a remote environment (one with `address`): its settings \
                         are in the configuration file of the plugin, on the host that runs it",
                    ));
                }
                let address = self.address(&path, "address", &address, raw.insecure)?;
                self.keep_legacy_auth(Kind::Environment, &name, &path, raw.auth);
                EnvironmentRuntime::Remote(address)
            }
            None => {
                let why = "without `address`";
                self.forbid(&path, "auth", raw.auth.is_some(), why)?;
                self.forbid(&path, "insecure", raw.insecure.is_some(), why)?;
                EnvironmentRuntime::Plugin(Launch {
                    binary,
                    sandbox: self.sandbox(
                        Kind::Environment,
                        &path,
                        &name,
                        raw.sandbox,
                        raw.unsandboxed,
                    )?,
                })
            }
        };
        let duration = |key: &str, value: Option<HumanDuration>, default: Duration| match value {
            Some(HumanDuration(d)) if d.is_zero() => {
                Err(self.err(path.key(key), "must be longer than 0s"))
            }
            Some(HumanDuration(d)) => Ok(d),
            None => Ok(default),
        };
        Ok(EnvironmentInstance {
            stop_after: duration("stop_after", raw.stop_after, DEFAULT_STOP_AFTER)?,
            delete_after: duration("delete_after", raw.delete_after, DEFAULT_DELETE_AFTER)?,
            // An environment's settings have no place in the secret store yet (issue #238), so its
            // references are resolved at every start.
            config: self.config(&path, raw.config, Purpose::Environment)?,
            description: raw.description.unwrap_or_default(),
            component,
            name,
            runtime,
            config_hash,
        })
    }

    /// A stdio `[toolset.<name>]` table as the plugin `<name>`.
    pub fn toolset_plugin(
        &self,
        name: &str,
        raw: ToolsetSpec,
        config_hash: ConfigHash,
    ) -> Result<ToolsetPlugin, ConfigError> {
        let (name, path) = self.name(Kind::Toolset, name)?;
        if name.as_str().eq_ignore_ascii_case(MCP_TOOLSET) {
            return Err(self.err(
                path,
                "`mcp` is the built-in plugin for remote MCP servers, so a stdio server can't \
                 have that name: rename the table, for example to `[toolset.mcp-server]`",
            ));
        }
        let why = "without `url`";
        self.forbid(
            &path,
            "url",
            raw.url.is_some(),
            "on a stdio toolset: a remote MCP server is an instance of the `mcp` plugin",
        )?;
        self.forbid(&path, "auth", raw.auth.is_some(), why)?;
        self.forbid(&path, "insecure", raw.insecure.is_some(), why)?;
        let Some(command) = raw.command else {
            return Err(self.err(
                path,
                "missing `command`: set it to the MCP server's program, an absolute path or a \
                 name to look up on $PATH",
            ));
        };
        let command = self.command(&path, command)?;
        let idle_stop = raw.idle_stop.map(|d| d.0);
        if idle_stop == Some(Duration::ZERO) {
            return Err(self.err(path.key("idle_stop"), "must be longer than 0s"));
        }
        let fields = self.fields(&path.key("fields"), raw.fields)?;
        let declared: BTreeSet<&str> = fields.iter().map(|field| field.key.as_str()).collect();
        let mut env = self.table_env(&path.key("env"), raw.env, &declared)?;
        let field_env: BTreeMap<String, TableEnv> = fields
            .iter()
            .filter_map(|field| Some((field.key.clone(), env.remove(&field.key)?)))
            .collect();
        // A reference that no field declares has nothing to be imported into, so nothing reads it.
        let server = StdioServer {
            command,
            args: raw.args.unwrap_or_default(),
            env: env
                .into_iter()
                .filter(|(_, entry)| !entry.reference)
                .filter_map(|(name, entry)| Some((name, entry.value.ok()?)))
                .collect(),
            idle_stop,
            sandbox: self.sandbox(Kind::Toolset, &path, &name, raw.sandbox, raw.unsandboxed)?,
        };
        let (deadline, skills) = self.limits(&path, raw.deadline, raw.skills)?;
        Ok(ToolsetPlugin {
            name,
            server,
            deadline,
            parallel: raw.parallel.unwrap_or(false),
            skills,
            fields,
            field_env,
            config_hash,
        })
    }

    /// A remote MCP server, an instance of the built-in `mcp` plugin, from the spec its settings
    /// make: credentials are values.
    pub fn remote_toolset(
        &self,
        id: InstanceId,
        name: &str,
        raw: ToolsetSpec,
        addresses: AddressPolicy,
        config_hash: ConfigHash,
    ) -> Result<ToolsetInstance, ConfigError> {
        let (name, path) = self.name(Kind::Toolset, name)?;
        let why = "on a remote toolset (one with `url`)";
        self.forbid(&path, "command", raw.command.is_some(), why)?;
        self.forbid(&path, "args", raw.args.is_some(), why)?;
        self.forbid(&path, "env", raw.env.is_some(), why)?;
        self.forbid(&path, "fields", raw.fields.is_some(), why)?;
        self.forbid(&path, "idle_stop", raw.idle_stop.is_some(), why)?;
        self.forbid(&path, "sandbox", raw.sandbox.is_some(), why)?;
        self.forbid(&path, "unsandboxed", raw.unsandboxed.is_some(), why)?;
        let Some(url) = raw.url else {
            return Err(self.err(
                path.key("url"),
                "missing `url`: the address of the MCP server",
            ));
        };
        let remote = self.remote(&path, "url", &url, raw.auth, raw.insecure)?;
        let (deadline, skills) = self.limits(&path, raw.deadline, raw.skills)?;
        Ok(ToolsetInstance {
            id,
            name,
            plugin: MCP_TOOLSET.to_owned(),
            transport: ToolsetTransport::Http(remote),
            deadline,
            parallel: raw.parallel.unwrap_or(false),
            skills,
            addresses,
            owner: None,
            config_hash,
        })
    }

    /// A stdio toolset's `fields` as the settings an instance has: each is a string setting named
    /// by an environment variable (valid, and not one Doozers sets), labelled by its name unless
    /// it says otherwise. A field is required unless it has a default or says `required = false`.
    fn fields(
        &self,
        path: &KeyPath,
        raw: Option<BTreeMap<String, ToolsetField>>,
    ) -> Result<Vec<InstanceField>, ConfigError> {
        let mut fields = Vec::new();
        for (name, field) in raw.unwrap_or_default() {
            let at = path.key(&name);
            let valid = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && !name.is_empty();
            if !valid {
                return Err(self.err(
                    at,
                    "must be an environment variable name: ASCII letters, digits, and `_`, not \
                     starting with a digit",
                ));
            }
            if DERIVED_ENV.contains(&name.as_str()) {
                return Err(self.err(
                    at,
                    format!("{name} is set by Doozers (the server's data directory or PATH)"),
                ));
            }
            let secret = field.secret.unwrap_or(false);
            let required = match (field.required, &field.default) {
                (Some(true), Some(_)) => {
                    return Err(self.err(at.key("default"), "a required field has no default"));
                }
                (required, default) => required.unwrap_or(default.is_none()),
            };
            if secret && field.default.is_some() {
                return Err(self.err(at.key("default"), "a secret has no default"));
            }
            let label = field.label.filter(|label| !label.trim().is_empty());
            let mut declared = InstanceField::string(&name)
                .label(label.unwrap_or_else(|| name.clone()))
                .help(field.help.unwrap_or_default());
            declared.required = required;
            declared.default = field.default.map(serde_json::Value::from);
            declared.secret = secret;
            fields.push(declared);
        }
        check_fields(&fields).map_err(|reason| self.err(path.clone(), reason))?;
        Ok(fields)
    }

    /// A stdio toolset table's `env`, by variable name: each value with whether the table gave it
    /// as a reference. A reference to a variable that a field declares (`declared`) is resolved
    /// for the import. Any other is ignored, and so is one that can't be resolved: neither is an
    /// error. A value that is neither a string nor a reference is one.
    fn table_env(
        &self,
        path: &KeyPath,
        env: Option<toml::Value>,
        declared: &BTreeSet<&str>,
    ) -> Result<BTreeMap<String, TableEnv>, ConfigError> {
        let Some(env) = env else {
            return Ok(BTreeMap::new());
        };
        let table = env.as_table().ok_or_else(|| {
            self.err(
                path.clone(),
                format!("must be a table, not {}", env.type_str()),
            )
        })?;
        let mut entries = BTreeMap::new();
        for (name, value) in table {
            let at = path.key(name);
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(self.err(at, "invalid environment variable name"));
            }
            if DERIVED_ENV.contains(&name.as_str()) {
                return Err(self.err(
                    at,
                    format!("{name} is set by Doozers (the server's data directory or PATH)"),
                ));
            }
            let entry = match Reference::of(value) {
                Some(found) => {
                    let purpose = if declared.contains(name.as_str()) {
                        Purpose::Import
                    } else {
                        Purpose::Ignored
                    };
                    let resolved = match found {
                        Ok(reference) => self.resolver.resolve(self.file, &at, reference, purpose),
                        Err(reason) => Err(self.err(at.clone(), reason)),
                    };
                    TableEnv {
                        value: resolved.map_err(|error| format!("{}: {}", error.key, error.reason)),
                        reference: true,
                    }
                }
                None => match value {
                    toml::Value::String(text) => TableEnv {
                        value: Ok(Secret::new(text.as_str())),
                        reference: false,
                    },
                    other => {
                        return Err(
                            self.err(at, format!("must be a string, not {}", other.type_str()))
                        );
                    }
                },
            };
            entries.insert(name.clone(), entry);
        }
        Ok(entries)
    }

    /// A toolset's `deadline` and `skills`.
    fn limits(
        &self,
        path: &KeyPath,
        deadline: Option<HumanDuration>,
        skills: Option<Vec<PathBuf>>,
    ) -> Result<(Duration, Vec<PathBuf>), ConfigError> {
        let deadline = deadline.map_or(DEFAULT_TOOL_DEADLINE, |d| d.0);
        if deadline.is_zero() {
            return Err(self.err(path.key("deadline"), "must be longer than 0s"));
        }
        let skills = skills.unwrap_or_default();
        for (i, dir) in skills.iter().enumerate() {
            if !dir.is_absolute() {
                return Err(self.err(path.key("skills").index(i), "must be an absolute path"));
            }
        }
        Ok((deadline, skills))
    }

    /// A launched instance's `sandbox` and `unsandboxed`. Grants may not overlap the data root
    /// except the instance's own data directory, nor the socket directory.
    fn sandbox(
        &self,
        kind: Kind,
        path: &KeyPath,
        name: &InstanceName,
        raw: Option<SandboxSpec>,
        unsandboxed: Option<bool>,
    ) -> Result<Sandbox, ConfigError> {
        let unsandboxed = unsandboxed.unwrap_or(false);
        if unsandboxed && raw.is_some() {
            return Err(self.err(
                path.key("sandbox"),
                "has no effect with `unsandboxed = true`",
            ));
        }
        let own = self
            .root
            .plugin_data_dir(kind, name.as_str())
            .map_err(|e| self.err(path.clone(), e.to_string()))?;
        let protected = Protected::new(
            self.root.root(),
            self.root.socket_dir(),
            self.secret_key_file,
            &own,
        );
        Ok(Sandbox {
            unsandboxed,
            grants: sandbox::grants(self.file, &path.key("sandbox"), raw, kind, &protected)?,
        })
    }

    /// A stdio toolset's `command`: an absolute path or a bare program name.
    fn command(&self, path: &KeyPath, command: String) -> Result<String, ConfigError> {
        let path = path.key("command");
        if command.is_empty() {
            return Err(self.err(path, "must not be empty"));
        }
        if command.contains('/') && !Path::new(&command).is_absolute() {
            return Err(self.err(
                path,
                "must be an absolute path or a program name to look up on $PATH",
            ));
        }
        Ok(command)
    }

    /// A remote plugin's `address`.
    fn address(
        &self,
        path: &KeyPath,
        key: &str,
        text: &str,
        insecure: Option<bool>,
    ) -> Result<RemoteAddress, ConfigError> {
        let insecure = insecure.unwrap_or(false);
        let url =
            parse_remote_url(text, insecure).map_err(|reason| self.err(path.key(key), reason))?;
        Ok(RemoteAddress { url, insecure })
    }

    /// Keeps the `auth` of a remote plugin's table, if it has one, for the import. It is read
    /// like any `auth` (so its unknown keys are reported), but a problem in it isn't an error here:
    /// it only matters if the import runs.
    fn keep_legacy_auth(
        &self,
        kind: Kind,
        name: &InstanceName,
        path: &KeyPath,
        auth: Option<toml::Value>,
    ) {
        let Some(auth) = auth else { return };
        let key = path.key("auth");
        let resolved = self.auth(&key, &auth, false).map_err(|e| e.to_string());
        self.legacy_auth.borrow_mut().insert(
            (kind, name.clone()),
            LegacyAuth {
                key,
                auth: resolved,
            },
        );
    }

    /// A remote toolset's `url`, and `auth` (each user's sign-in for `oauth`).
    fn remote(
        &self,
        path: &KeyPath,
        key: &str,
        text: &str,
        auth: Option<toml::Value>,
        insecure: Option<bool>,
    ) -> Result<Remote, ConfigError> {
        let RemoteAddress { url, insecure } = self.address(path, key, text, insecure)?;
        let auth = auth
            .map(|auth| self.auth(&path.key("auth"), &auth, true))
            .transpose()?;
        Ok(Remote {
            url,
            auth,
            insecure,
        })
    }

    /// `auth = { bearer = <credential> }` or `auth = { oauth = { ... } }`, and for a remote
    /// toolset (`toolset`) `auth = { basic = { username, password = <credential> } }`. The `oauth`
    /// table is `{ token_url, client_id, client_secret = <credential>, scopes }` for a remote
    /// plugin (client credentials), and `{ client_id, client_secret = <credential>, scopes }`, all
    /// optional, for a remote toolset (each user's sign-in).
    ///
    /// Exactly one method must be there: without one, ignoring the table would silently leave the
    /// remote unauthenticated. Other keys are unknown and ignored.
    fn auth(&self, path: &KeyPath, auth: &toml::Value, toolset: bool) -> Result<Auth, ConfigError> {
        let shape = if toolset {
            "must be { bearer = ... }, { basic = { ... } }, or { oauth = { ... } }"
        } else {
            "must be { bearer = ... } or { oauth = { ... } }"
        };
        let table = auth
            .as_table()
            .ok_or_else(|| self.err(path.clone(), shape))?;
        let mut methods = table.iter().filter(|(key, _)| match key.as_str() {
            "bearer" | "oauth" => true,
            "basic" => toolset,
            _ => false,
        });
        let (method, value) = match (methods.next(), methods.next()) {
            (Some(method), None) => method,
            (None, None) if table.len() == 1 => {
                let key = table.keys().next().expect("one entry");
                return Err(self.err(path.key(key), format!("unknown auth method; {shape}")));
            }
            _ => return Err(self.err(path.clone(), shape)),
        };
        self.unknown.borrow_mut().extend(
            table
                .keys()
                .filter(|key| *key != method)
                .map(|key| path.key(key)),
        );
        let at = path.key(method);
        match method.as_str() {
            "bearer" => Ok(Auth::Bearer(self.resolver.value(
                self.file,
                &at,
                value,
                self.purpose,
            )?)),
            "basic" => self.basic(&at, value),
            _ if toolset => Ok(Auth::UserOAuth(Box::new(self.user_oauth(&at, value)?))),
            _ => Ok(Auth::OAuth(Box::new(self.oauth(&at, value)?))),
        }
    }

    /// A remote toolset's `basic = { username, password = <credential> }`. The user name can't
    /// contain `:`, which ends it in the credentials HTTP sends.
    fn basic(&self, path: &KeyPath, value: &toml::Value) -> Result<Auth, ConfigError> {
        let table = value
            .as_table()
            .ok_or_else(|| self.err(path.clone(), "must be a table with username, password"))?;
        self.unknown.borrow_mut().extend(
            table
                .keys()
                .filter(|key| !matches!(key.as_str(), "username" | "password"))
                .map(|key| path.key(key)),
        );
        let username = match table.get("username") {
            Some(toml::Value::String(name)) if name.is_empty() => {
                return Err(self.err(path.key("username"), "must not be empty"));
            }
            Some(toml::Value::String(name)) if name.contains(':') => {
                return Err(self.err(path.key("username"), "must not contain `:`"));
            }
            Some(toml::Value::String(name)) => name.clone(),
            Some(_) => return Err(self.err(path.key("username"), "must be a string")),
            None => return Err(self.err(path.clone(), "missing field `username`")),
        };
        let password = table
            .get("password")
            .ok_or_else(|| self.err(path.clone(), "missing field `password`"))?;
        let password =
            self.resolver
                .value(self.file, &path.key("password"), password, self.purpose)?;
        Ok(Auth::Basic { username, password })
    }

    /// A remote toolset's `oauth = { client_id, client_secret, scopes }`, each optional.
    fn user_oauth(&self, path: &KeyPath, value: &toml::Value) -> Result<UserOAuth, ConfigError> {
        let table = value
            .as_table()
            .ok_or_else(|| self.err(path.clone(), "must be a table"))?;
        self.unknown.borrow_mut().extend(
            table
                .keys()
                .filter(|key| !matches!(key.as_str(), "client_id" | "client_secret" | "scopes"))
                .map(|key| path.key(key)),
        );
        let client_id = match table.get("client_id") {
            None => None,
            Some(toml::Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(_) => return Err(self.err(path.key("client_id"), "must be a non-empty string")),
        };
        let client_secret = table
            .get("client_secret")
            .map(|value| {
                self.resolver
                    .value(self.file, &path.key("client_secret"), value, self.purpose)
            })
            .transpose()?;
        if client_secret.is_some() && client_id.is_none() {
            return Err(self.err(
                path.key("client_secret"),
                "needs `client_id`: a client secret belongs to a registered client",
            ));
        }
        let scopes = self.scopes(path, table)?;
        Ok(UserOAuth {
            client_id,
            client_secret,
            scopes,
        })
    }

    /// `scopes`, an array of strings; empty if absent.
    fn scopes(&self, path: &KeyPath, table: &toml::Table) -> Result<Vec<String>, ConfigError> {
        match table.get("scopes") {
            None => Ok(Vec::new()),
            Some(toml::Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| self.err(path.key("scopes").index(i), "must be a string"))
                })
                .collect(),
            Some(_) => Err(self.err(path.key("scopes"), "must be an array of strings")),
        }
    }

    fn oauth(
        &self,
        path: &KeyPath,
        value: &toml::Value,
    ) -> Result<OAuthClientCredentials, ConfigError> {
        let table = value.as_table().ok_or_else(|| {
            self.err(
                path.clone(),
                "must be a table with token_url, client_id, client_secret",
            )
        })?;
        self.unknown.borrow_mut().extend(
            table
                .keys()
                .filter(|key| {
                    !matches!(
                        key.as_str(),
                        "token_url" | "client_id" | "client_secret" | "scopes"
                    )
                })
                .map(|key| path.key(key)),
        );
        let string = |key: &str| match table.get(key) {
            Some(toml::Value::String(s)) => Ok(s.clone()),
            Some(_) => Err(self.err(path.key(key), "must be a string")),
            None => Err(self.err(path.clone(), format!("missing field `{key}`"))),
        };
        let token_url = string("token_url")?;
        let token_url = parse_remote_url(&token_url, false)
            .map_err(|reason| self.err(path.key("token_url"), reason))?;
        let client_id = string("client_id")?;
        let client_secret = match table.get("client_secret") {
            Some(value) => {
                self.resolver
                    .value(self.file, &path.key("client_secret"), value, self.purpose)?
            }
            None => return Err(self.err(path.clone(), "missing field `client_secret`")),
        };
        let scopes = self.scopes(path, table)?;
        Ok(OAuthClientCredentials {
            token_url,
            client_id,
            client_secret,
            scopes,
        })
    }
}

/// Parses a remote component's URL: `http` or `https`, with a host, and no user name or password
/// (credentials go in `auth`). Plain `http` to a host other than loopback (`localhost`,
/// `127.0.0.0/8`, `::1`) requires `insecure` (PLAN section 7.6).
///
/// Errors never quote the URL, which might carry credentials; the key path locates it.
pub(crate) fn parse_remote_url(text: &str, insecure: bool) -> Result<Url, String> {
    let url = Url::parse(text).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("invalid URL: the scheme must be http or https".to_owned());
    }
    let Some(host) = url.host() else {
        return Err("invalid URL: no host".to_owned());
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the URL must not contain credentials; use `auth`".to_owned());
    }
    let loopback = match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    };
    if url.scheme() == "http" && !loopback && !insecure {
        return Err(format!(
            "plain-text http to {host} lets anyone on the path inject messages or tool results; \
             use https, or set `insecure = true`"
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_urls() {
        let ok = [
            ("https://example.com/mcp", false),
            ("https://example.com:8443", false),
            ("http://localhost:9000", false),
            ("http://LOCALHOST:9000", false),
            ("http://127.0.0.1:9000", false),
            ("http://127.8.9.10", false),
            ("http://[::1]:9000", false),
            ("http://example.com", true),
            ("http://10.0.0.5:9000", true),
        ];
        for (text, insecure) in ok {
            assert!(parse_remote_url(text, insecure).is_ok(), "{text}");
        }
        let bad = [
            ("example.com:443", "scheme"),
            ("ftp://example.com", "scheme"),
            ("grpc://example.com", "scheme"),
            ("not a url", "invalid URL"),
            ("http://example.com", "insecure = true"),
            ("http://10.0.0.5:9000", "insecure = true"),
            ("http://[::2]", "insecure = true"),
            ("http://localhost.example.com", "insecure = true"),
            ("https://user:pw@example.com", "credentials"),
            ("https://user@example.com", "credentials"),
        ];
        for (text, reason) in bad {
            let err = parse_remote_url(text, false).unwrap_err();
            assert!(err.contains(reason), "{text}: {err}");
        }
        // Credentials are never echoed, even when the URL is invalid.
        for text in [
            "https://user:hunter2@example.com",
            "user:hunter2@example.com",
            "https://user:hunter2@exa mple.com",
        ] {
            let err = parse_remote_url(text, false).unwrap_err();
            assert!(!err.contains("hunter2"), "{err}");
        }
    }
}

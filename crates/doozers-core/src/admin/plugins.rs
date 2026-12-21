//! Plugin instances for `Status` and `ListPlugins`: what the configuration says, plus what plugin
//! supervision reports through [`PluginControl`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use doozers_plugin_sdk::convert::{status_to_proto, timestamp_to_proto};
use doozers_proto::admin::v1 as pb;
use doozers_proto::plugin::v1::SandboxGrants;
use doozers_types::{ChannelStatus, Timestamp};

use crate::config::{
    ChannelRuntime, Config, EnvironmentRuntime, InstanceName, Kind, NetworkGrant, Sandbox,
    ToolsetTransport,
};
use crate::sandbox::HostReport;
use crate::sessions::ChannelStatusRecord;

/// Plugin supervision, as the admin service sees it: a snapshot of every supervised instance,
/// and a restart on request. The plugin host implements it; until it's wired,
/// `RestartPlugin` answers `UNAVAILABLE` and the lifecycle fields of `ListPlugins` stay unset.
pub trait PluginControl: Send + Sync {
    /// Every supervised instance, in any order.
    fn plugins(&self) -> Vec<PluginRuntime>;

    /// Relaunches (or reconnects) the `kind` instance named `instance` now, skipping its backoff
    /// or the wait for a new binary. `false` if it isn't supervised: an instance of another kind
    /// with the same name is not it.
    fn restart(&self, kind: Kind, instance: &str) -> bool;

    /// Relaunches (or reconnects) every instance of the plugin `plugin` of `kind` now: what a
    /// change to the plugin's connection credentials does. `false` if the control supervises none.
    /// For a kind whose instances are named like their plugin (environments, toolsets) it is
    /// [`restart`](Self::restart); a control for a kind with instances of its own overrides it.
    fn restart_plugin(&self, kind: Kind, plugin: &str) -> bool {
        self.restart(kind, plugin)
    }
}

/// Several [`PluginControl`]s as one: `serve` has a plugin host for channel and environment
/// plugins, a toolset host for toolsets, and the toolset instance host for the instances that are
/// disabled, and the admin service takes a single control.
///
/// `plugins()` is every control's instances, in the order of the controls (so `ListPlugins` gives a
/// configured instance the report of the first control that has one: a name can also be reported
/// by a later control, as a disabled toolset instance is).
/// `restart` goes to the first control that accepts the kind and instance: each control restarts
/// only the kind it supervises, so a same-named instance of another kind is left alone.
pub struct MergedControl {
    controls: Vec<Arc<dyn PluginControl>>,
}

impl MergedControl {
    /// Merges `controls`.
    pub fn new(controls: Vec<Arc<dyn PluginControl>>) -> Self {
        Self { controls }
    }
}

impl PluginControl for MergedControl {
    fn plugins(&self) -> Vec<PluginRuntime> {
        self.controls
            .iter()
            .flat_map(|control| control.plugins())
            .collect()
    }

    fn restart(&self, kind: Kind, instance: &str) -> bool {
        self.controls
            .iter()
            .any(|control| control.restart(kind, instance))
    }

    fn restart_plugin(&self, kind: Kind, plugin: &str) -> bool {
        // Every control restarts what it has: a plugin's instances may be in more than one.
        let mut restarted = false;
        for control in &self.controls {
            restarted |= control.restart_plugin(kind, plugin);
        }
        restarted
    }
}

/// What supervision knows about one instance.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginRuntime {
    /// The kind of the instance.
    pub kind: Kind,
    /// The instance.
    pub instance: InstanceName,
    /// The binary found for it (symlinks resolved), once looked up.
    pub binary: Option<PathBuf>,
    /// Where it is in its lifecycle.
    pub state: PluginRunState,
    /// Relaunches since the core started.
    pub restarts: u32,
    /// The last launch failure, crash, or failed health check.
    pub last_error: Option<String>,
    /// The version it reported (`Describe` or the MCP server info).
    pub version: Option<String>,
    /// The sandbox grants it asked for in `Describe`. Advisory only.
    pub requested_grants: Option<SandboxGrants>,
    /// The number of tools it offers to new sessions. Toolsets only.
    pub tool_count: Option<u32>,
}

/// Where a supervised instance is in its lifecycle (PLAN section 7.5).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginRunState {
    /// Being launched or connected.
    Starting,
    /// Up and healthy.
    Running {
        /// Its process id; `None` for a remote instance.
        pid: Option<u32>,
        /// When it came up.
        since: Timestamp,
    },
    /// A toolset stopped for idleness; the next call relaunches it.
    Idle,
    /// Down after a failure, relaunched at `until`.
    BackingOff {
        /// When the next attempt starts.
        until: Timestamp,
    },
    /// Down after a failure relaunching won't fix, until its binary changes or a restart is
    /// requested.
    Failed,
    /// Stopped because the core is shutting down.
    Stopped,
}

/// One configured instance that runs as a plugin, as the configuration describes it.
pub(super) struct Configured<'a> {
    pub(super) instance: &'a InstanceName,
    pub(super) kind: Kind,
    /// The channel's or environment's component; empty for a toolset, which has none.
    pub(super) component: &'a str,
    /// The program as configured, or the URL.
    pub(super) location: String,
    /// `None` for remote instances.
    pub(super) sandbox: Option<&'a Sandbox>,
}

/// Every configured instance that runs as a plugin, sorted by kind and then name. v1 providers are
/// all built in, and built-in channels run in the core, so neither is listed. A channel instance is
/// listed where its plugin's table says it runs, and not at all while that table is missing.
pub(super) fn configured(config: &Config) -> Vec<Configured<'_>> {
    let channels = config.channel_instances.values().filter_map(|instance| {
        let table = config.channels.get(&instance.plugin)?;
        let (location, sandbox) = match &table.runtime {
            ChannelRuntime::Plugin(launch) => (launch.binary.clone(), Some(&launch.sandbox)),
            ChannelRuntime::Remote(remote) => (remote.url.to_string(), None),
            ChannelRuntime::BuiltIn => return None,
        };
        Some(Configured {
            instance: &instance.name,
            kind: Kind::Channel,
            component: &instance.component,
            location,
            sandbox,
        })
    });
    let toolsets = config.toolsets.values().map(|t| {
        let (location, sandbox) = match &t.transport {
            ToolsetTransport::Stdio(stdio) => (stdio.command.clone(), Some(&stdio.sandbox)),
            ToolsetTransport::Http(remote) => (remote.url.to_string(), None),
        };
        Configured {
            instance: &t.name,
            kind: Kind::Toolset,
            component: "",
            location,
            sandbox,
        }
    });
    let environments = config.environments.values().map(|e| {
        let (location, sandbox) = match &e.runtime {
            EnvironmentRuntime::Plugin(launch) => (launch.binary.clone(), Some(&launch.sandbox)),
            EnvironmentRuntime::Remote(remote) => (remote.url.to_string(), None),
        };
        Configured {
            instance: &e.name,
            kind: Kind::Environment,
            component: &e.component,
            location,
            sandbox,
        }
    });
    channels.chain(environments).chain(toolsets).collect()
}

/// The `PluginInstance` of every configured plugin: the configuration, the host's sandbox, the
/// channel statuses recorded since startup, and what supervision reports in `runtimes`. A
/// configured instance takes the first report with its kind and name, so the report of the host
/// that supervises it comes before one a later control makes for the same name. What is left is a
/// report for an instance the configuration doesn't have, such as a toolset instance that is
/// disabled (`ToolsetInstanceHost`): it is listed after the configured instances as the kind the
/// report says (a toolset) with just what the report says.
pub(super) fn plugin_instances(
    config: &Config,
    host: &Result<HostReport, String>,
    statuses: &BTreeMap<InstanceName, ChannelStatusRecord>,
    runtimes: Vec<PluginRuntime>,
) -> Vec<pb::PluginInstance> {
    let mut runtimes: Vec<Option<PluginRuntime>> = runtimes.into_iter().map(Some).collect();
    let mut instances: Vec<pb::PluginInstance> = configured(config)
        .into_iter()
        .map(|c| {
            let mut instance = pb::PluginInstance {
                instance: c.instance.to_string(),
                kind: proto_kind(c.kind).into(),
                component: c.component.to_owned(),
                location: c.location,
                sandbox: c.sandbox.map(|sandbox| sandbox_status(sandbox, host)),
                ..pb::PluginInstance::default()
            };
            if c.kind == Kind::Channel {
                instance.channel_status = statuses.get(c.instance).and_then(|record| {
                    status_to_proto(listed_status(c.instance, record.status.clone())).ok()
                });
            }
            let first = runtimes.iter_mut().find(|r| {
                r.as_ref()
                    .is_some_and(|r| r.kind == c.kind && &r.instance == c.instance)
            });
            if let Some(runtime) = first.and_then(Option::take) {
                apply_runtime(&mut instance, runtime);
            }
            instance
        })
        .collect();
    let mut unconfigured: Vec<PluginRuntime> = runtimes.into_iter().flatten().collect();
    unconfigured.sort_by(|a, b| a.instance.cmp(&b.instance));
    instances.extend(unconfigured.into_iter().map(|runtime| {
        let mut instance = pb::PluginInstance {
            instance: runtime.instance.to_string(),
            kind: proto_kind(runtime.kind).into(),
            ..pb::PluginInstance::default()
        };
        apply_runtime(&mut instance, runtime);
        instance
    }));
    instances
}

/// A channel's status as `Status` and `ListPlugins` show it. The pair code, QR code or address of a
/// user's channel that needs linking are for its owner alone, so the operator is only told that the
/// owner must link it. What a user's channel reported when it failed can carry an address its owner
/// keeps private, so the operator is only told that it isn't working.
fn listed_status(instance: &InstanceName, status: ChannelStatus) -> ChannelStatus {
    match status {
        ChannelStatus::NeedsAuth { .. } if instance.is_owned() => ChannelStatus::Error {
            message: "waiting for its owner to link it".to_owned(),
        },
        ChannelStatus::Error { .. } if instance.is_owned() => ChannelStatus::Error {
            message: "not working; its owner can see why".to_owned(),
        },
        other => other,
    }
}

/// The kind as the admin protocol names it.
pub(super) fn proto_kind(kind: Kind) -> pb::InstanceKind {
    match kind {
        Kind::Provider => pb::InstanceKind::Provider,
        Kind::Channel => pb::InstanceKind::Channel,
        Kind::Toolset => pb::InstanceKind::Toolset,
        Kind::Environment => pb::InstanceKind::Environment,
    }
}

fn apply_runtime(instance: &mut pb::PluginInstance, runtime: PluginRuntime) {
    use pb::PluginState as S;
    let state = match runtime.state {
        PluginRunState::Starting => S::Starting,
        PluginRunState::Running { pid, since } => {
            instance.pid = pid;
            instance.started_at = Some(timestamp_to_proto(since));
            S::Running
        }
        PluginRunState::Idle => S::Idle,
        PluginRunState::BackingOff { until } => {
            instance.retry_at = Some(timestamp_to_proto(until));
            S::Backoff
        }
        PluginRunState::Failed => S::Failed,
        PluginRunState::Stopped => S::Stopped,
    };
    instance.state = state.into();
    if let Some(binary) = runtime.binary {
        instance.location = binary.display().to_string();
    }
    instance.restarts = runtime.restarts;
    // What a user's program or server said when it failed can carry an address its owner keeps
    // private, so the operator only sees the state.
    instance.last_error = runtime.last_error.filter(|_| !runtime.instance.is_owned());
    instance.version = runtime.version;
    instance.requested_grants = runtime.requested_grants;
    instance.tool_count = runtime.tool_count;
}

/// The sandbox an instance with `sandbox` gets on this host.
fn sandbox_status(sandbox: &Sandbox, host: &Result<HostReport, String>) -> pb::SandboxStatus {
    if sandbox.unsandboxed {
        return pb::SandboxStatus::default();
    }
    match host {
        Ok(report) => {
            let tcp_ports = matches!(sandbox.grants.network, NetworkGrant::TcpPorts(_));
            let unix = !sandbox.grants.unix.is_empty();
            pb::SandboxStatus {
                enabled: true,
                landlock_abi: landlock_abi(report),
                missing: report
                    .lacking(tcp_ports, unix)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            }
        }
        Err(error) => pb::SandboxStatus {
            enabled: true,
            landlock_abi: None,
            missing: vec![format!(
                "everything: this host can't sandbox plugins, so the plugin can't start: {error}"
            )],
        },
    }
}

/// The effective Landlock ABI, on Linux.
pub(super) fn landlock_abi(report: &HostReport) -> Option<u32> {
    match report {
        HostReport::Linux { landlock_abi } => Some(*landlock_abi),
        _ => None,
    }
}

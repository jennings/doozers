//! The toolset RPCs' side of the instance manager: the [`ToolsetAdmin`] seam, the proto messages
//! built from a [`ToolsetView`], and the status code of each [`InstanceError`] (see
//! `Docs/technical/admin.md`).
//!
//! A toolset instance is an instance of the built-in `mcp` plugin (a remote MCP server) or of a
//! stdio plugin of `doozers.toml`. The RPCs show and change the first kind as a spec, the keys of
//! a `[toolset.<name>]` table, and list the second without one: its settings are made in the web
//! UI.

use async_trait::async_trait;
use doozers_plugin_sdk::convert::timestamp_to_proto;
use doozers_proto::admin::v1 as pb;
use doozers_types::Timestamp;
use tonic::Status;
use tracing::error;

use crate::config::{MCP_TOOLSET, ToolsetSpec};
use crate::instances::{
    AgentRewritten, InstanceError, InstanceManager, InstanceStatus, InstanceView, ReferenceChange,
};
use crate::toolsets::{ToolsetInstanceHost, settings_of_spec, spec_of_view};

/// A toolset instance, as the toolset RPCs show it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolsetView {
    /// The instance's name, which is also the prefix of its tools.
    pub name: String,
    /// The plugin it is of.
    pub plugin: String,
    /// The spec of a remote server, with each credential as a reference to its stored secret.
    /// `None` for an instance of a stdio plugin.
    pub spec: Option<ToolsetSpec>,
    /// When it was last changed.
    pub updated_at: Timestamp,
    /// Why it isn't running, if it isn't.
    pub failure: Option<String>,
}

/// One agent whose `tools` or `ask` globs a rename rewrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGlobChange {
    /// The agent's id.
    pub agent: String,
    /// The globs that changed.
    pub globs: Vec<ReferenceChange>,
}

/// What a rename did.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolsetRenamed {
    /// The name before.
    pub from: String,
    /// The instance under its new name.
    pub view: ToolsetView,
    /// The agents whose globs were rewritten.
    pub agents: Vec<AgentGlobChange>,
}

/// What the toolset RPCs need of the toolset instances: the [`InstanceManager`] of the toolset
/// kind implements it. A seam so that tests can plug in a fake. Without one the RPCs answer
/// `UNAVAILABLE`.
#[async_trait]
pub trait ToolsetAdmin: Send + Sync {
    /// Every toolset instance, ordered by name ignoring case.
    async fn list(&self) -> Result<Vec<ToolsetView>, InstanceError>;

    /// The instance called `name`, ignoring ASCII case.
    async fn get(&self, name: &str) -> Result<ToolsetView, InstanceError>;

    /// Adds the remote server `name` with `spec`.
    async fn add(&self, name: &str, spec: &ToolsetSpec) -> Result<ToolsetView, InstanceError>;

    /// Replaces the spec of the remote server `name`.
    async fn update(
        &self,
        name: &str,
        spec: &ToolsetSpec,
        expected_updated_at: Option<Timestamp>,
    ) -> Result<ToolsetView, InstanceError>;

    /// Removes the instance `name`, returning its name as stored.
    async fn remove(&self, name: &str) -> Result<String, InstanceError>;

    /// Renames the instance `old`, with the globs of every agent that names it.
    async fn rename(&self, old: &str, new: &str) -> Result<ToolsetRenamed, InstanceError>;
}

/// `view` as the RPCs show it.
fn view_of(view: InstanceView) -> ToolsetView {
    let mcp = view.plugin.eq_ignore_ascii_case(MCP_TOOLSET);
    let mut failure = match &view.status {
        InstanceStatus::Disabled(reason) => Some(reason.clone()),
        _ => None,
    };
    let spec = mcp
        .then(|| match spec_of_view(&view) {
            Ok(spec) => Some(spec),
            Err(error) => {
                failure.get_or_insert_with(|| format!("the stored spec can't be read: {error}"));
                None
            }
        })
        .flatten();
    ToolsetView {
        name: view.name,
        plugin: view.plugin,
        spec,
        updated_at: view.updated_at,
        failure,
    }
}

fn agents_of(agents: Vec<AgentRewritten>) -> Vec<AgentGlobChange> {
    agents
        .into_iter()
        .map(|agent| AgentGlobChange {
            agent: agent.agent.to_string(),
            globs: agent.details,
        })
        .collect()
}

/// Settings for the instance `name` if it is a remote server, else the refusal.
fn only_remote(view: &InstanceView) -> Result<(), InstanceError> {
    if view.plugin.eq_ignore_ascii_case(MCP_TOOLSET) {
        Ok(())
    } else {
        Err(InstanceError::whole(format!(
            "`{}` is an instance of the plugin `{}`, whose settings are changed in the web UI",
            view.name, view.plugin
        )))
    }
}

fn invalid(error: crate::config::ToolsetError) -> InstanceError {
    InstanceError::Invalid {
        key: error.key.to_string(),
        reason: error.reason,
    }
}

#[async_trait]
impl ToolsetAdmin for InstanceManager<ToolsetInstanceHost> {
    async fn list(&self) -> Result<Vec<ToolsetView>, InstanceError> {
        Ok(InstanceManager::list(self)
            .await?
            .into_iter()
            .map(view_of)
            .collect())
    }

    async fn get(&self, name: &str) -> Result<ToolsetView, InstanceError> {
        Ok(view_of(InstanceManager::get(self, name).await?))
    }

    async fn add(&self, name: &str, spec: &ToolsetSpec) -> Result<ToolsetView, InstanceError> {
        let settings = settings_of_spec(spec, None).map_err(invalid)?;
        let view = InstanceManager::add(self, MCP_TOOLSET, name, settings).await?;
        Ok(view_of(view))
    }

    async fn update(
        &self,
        name: &str,
        spec: &ToolsetSpec,
        expected_updated_at: Option<Timestamp>,
    ) -> Result<ToolsetView, InstanceError> {
        let existing = InstanceManager::get(self, name).await?;
        only_remote(&existing)?;
        let settings = settings_of_spec(spec, Some(&existing)).map_err(invalid)?;
        let view =
            InstanceManager::update(self, &existing.name, settings, expected_updated_at).await?;
        Ok(view_of(view))
    }

    async fn remove(&self, name: &str) -> Result<String, InstanceError> {
        let view = InstanceManager::get(self, name).await?;
        InstanceManager::remove(self, &view.name).await?;
        Ok(view.name)
    }

    async fn rename(&self, old: &str, new: &str) -> Result<ToolsetRenamed, InstanceError> {
        let renamed = InstanceManager::rename(self, old, new).await?;
        Ok(ToolsetRenamed {
            from: renamed.from,
            view: view_of(renamed.view),
            agents: agents_of(renamed.agents),
        })
    }
}

/// The caller's status for a failed toolset call. `name` is the toolset the call was about. A
/// failed rename step and a database failure are the server's: they are logged with the RPC's
/// name and the caller gets `INTERNAL`.
pub(super) fn manager_status(rpc: &'static str, name: &str, err: InstanceError) -> Status {
    match err {
        InstanceError::Invalid { .. } | InstanceError::Refused { .. } => {
            Status::invalid_argument(err.to_string())
        }
        InstanceError::Exists => {
            Status::already_exists(format!("there is already a toolset called `{name}`"))
        }
        InstanceError::NotFound => {
            Status::not_found(format!("there is no toolset called `{name}`"))
        }
        InstanceError::Stale => Status::failed_precondition(format!(
            "toolset `{name}` was changed since it was read: read it again and redo the change"
        )),
        err => {
            error!(rpc, toolset = name, error = %err, "admin call failed");
            Status::internal(err.to_string())
        }
    }
}

/// The caller's status for a failed `RenameToolset`: [`manager_status`], about `new` when another
/// toolset has that name and about `old` for every other failure.
pub(super) fn rename_status(old: &str, new: &str, err: InstanceError) -> Status {
    let name = if matches!(err, InstanceError::Exists) {
        new
    } else {
        old
    };
    manager_status("RenameToolset", name, err)
}

/// What a rename did as the `RenameToolsetResponse` message.
pub(super) fn renamed_to_proto(renamed: ToolsetRenamed) -> pb::RenameToolsetResponse {
    pb::RenameToolsetResponse {
        toolset: Some(toolset_to_proto(renamed.view)),
        agents: renamed
            .agents
            .into_iter()
            .map(|agent| pb::AgentGlobChange {
                agent: agent.agent,
                globs: agent
                    .globs
                    .into_iter()
                    .map(|glob| pb::GlobChange {
                        key: glob.key,
                        from: glob.from,
                        to: glob.to,
                    })
                    .collect(),
            })
            .collect(),
        old: renamed.from,
    }
}

/// `view` as the `Toolset` message: its spec as TOML text with the references as written.
pub(super) fn toolset_to_proto(view: ToolsetView) -> pb::Toolset {
    let mut failure = view.failure;
    let spec_toml = view.spec.and_then(|spec| match spec.to_toml() {
        Ok(text) => Some(text),
        Err(err) => {
            if failure.is_none() {
                failure = Some(format!("the stored spec can't be shown as TOML: {err}"));
            }
            None
        }
    });
    pb::Toolset {
        name: view.name,
        source: pb::ToolsetSource::Stored.into(),
        spec_toml,
        updated_at: Some(timestamp_to_proto(view.updated_at)),
        failure,
    }
}

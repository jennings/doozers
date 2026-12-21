//! [`AgentManager`]: what the web UI's agent pages call to change the agents of the running core.
//! Creating, editing, and removing an agent run under the manager's one lock,
//! so they are serialized with each other. What each does is in its own module:
//! [`create`](super::create), [`edit`](super::edit), [`remove`](super::remove).

use std::sync::Arc;
use std::time::Duration;

use doozers_types::UserId;
use tracing::debug;

use doozers_store::Store;

use super::create::remove_stale_staging;
use super::references::{self, ReferenceProblem};
use super::remove::AgentActivity;
use crate::config::{AgentConfig, LiveConfig};
use crate::memory_dbs::MemoryDbs;
use crate::registry::Registry;
use crate::routes::Routes;
use crate::scheduler::JobChanges;

/// How long the form waits for each provider's model list.
const LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(5);

/// What an [`AgentManager`] works with.
#[derive(Debug, Clone)]
pub struct AgentManagerOptions {
    /// The data root and the running configuration the agents are in.
    pub registry: Arc<Registry>,
    /// The database: the runtime jobs of a removed agent.
    pub store: Store,
    /// The agents' memory databases: a removed agent's is closed before its directory moves.
    pub memory_dbs: MemoryDbs,
    /// The routes, which keep an agent from being removed while they name it.
    pub routes: Arc<Routes>,
    /// Tells the scheduler that runtime jobs were deleted.
    pub jobs: JobChanges,
    /// Whether an agent is being worked on, which keeps it from being removed.
    pub activity: Arc<dyn AgentActivity>,
    /// Held for a whole change to an agent's files. Build one and give it to the instance manager
    /// (`InstanceManagerOptions`) too: a provider or toolset rename rewrites agents' `agent.toml`
    /// files and has to wait for an edit of one, and the other way round.
    pub lock: Arc<tokio::sync::Mutex<()>>,
}

/// Manages the agents of the running core. Shared as `Arc<AgentManager>`.
#[derive(Debug)]
pub struct AgentManager {
    pub(super) registry: Arc<Registry>,
    pub(super) store: Store,
    pub(super) memory_dbs: MemoryDbs,
    pub(super) routes: Arc<Routes>,
    pub(super) jobs: JobChanges,
    pub(super) activity: Arc<dyn AgentActivity>,
    /// Held for a whole change, so changes to agents run one at a time. Shared with the toolset
    /// manager, whose rename rewrites agents' files.
    pub(super) lock: Arc<tokio::sync::Mutex<()>>,
}

impl AgentManager {
    /// Manages agents under the registry's data root and its running configuration. `doozers serve`
    /// builds one at startup, before it serves; building it removes the staging directories a
    /// creation cut off by a crash left in `agents/` (`.<agent>.creating/`). Blocking (a
    /// directory listing).
    pub fn new(options: AgentManagerOptions) -> Self {
        remove_stale_staging(&options.registry.root().agents_dir());
        Self {
            registry: options.registry,
            store: options.store,
            memory_dbs: options.memory_dbs,
            routes: options.routes,
            jobs: options.jobs,
            activity: options.activity,
            lock: options.lock,
        }
    }

    /// The agents' memory databases, shared with whatever else opens them.
    pub fn memory_dbs(&self) -> &MemoryDbs {
        &self.memory_dbs
    }

    /// The running configuration the agents are in.
    pub fn config(&self) -> &LiveConfig {
        self.registry.live_config()
    }

    /// What `agent` refers to that it can't use now, which its page flags and its turns fail
    /// with ([`references::problems`](super::references::problems)).
    pub fn reference_problems(&self, agent: &AgentConfig) -> Vec<ReferenceProblem> {
        references::problems(&self.registry, agent)
    }

    /// Every `<provider>/<model>` the providers an agent owned by `owner` may use list (`None`:
    /// a global agent's, which are the global providers; a user's also lists their own as
    /// `my:<provider>/<model>`), sorted, for the form to offer. A provider whose listing fails or
    /// takes longer than 5 seconds offers nothing (logged at `debug`, with secrets scrubbed); its
    /// models can still be typed.
    pub async fn known_models(&self, owner: Option<&UserId>) -> Vec<String> {
        let listings = self.registry.providers_for(owner).into_iter().map(|listed| {
            async move {
                let name = listed.reference;
                match tokio::time::timeout(LIST_MODELS_TIMEOUT, listed.provider.list_models())
                    .await
                {
                    Ok(Ok(models)) => models
                        .into_iter()
                        .map(|model| format!("{name}/{}", model.id))
                        .collect(),
                    Ok(Err(error)) => {
                        let error = error.to_string();
                        let error = match &listed.settings {
                            Some(instance) => instance.config.scrub(&error),
                            None => error,
                        };
                        debug!(provider = %name, %error, "cannot list the provider's models for the agent form");
                        Vec::new()
                    }
                    Err(_) => {
                        debug!(provider = %name, "listing the provider's models for the agent form timed out");
                        Vec::new()
                    }
                }
            }
        });
        let mut models: Vec<String> = futures::future::join_all(listings)
            .await
            .into_iter()
            .flatten()
            .collect();
        models.sort();
        models.dedup();
        models
    }
}

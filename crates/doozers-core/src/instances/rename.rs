//! Renaming a stored instance: [`InstanceManager::rename`] and
//! [`InstanceManager::rename_preview`].
//!
//! The name is how an agent's `models` (for a provider) or tool globs (for a toolset) refer to the
//! instance, and the rows that belong to the instance refer to its id, so a rename is one update of
//! the row and a rewrite of the agents' files that name it. It runs under the manager's lock and,
//! after that, the agent manager's (step 2 rewrites agents' files as an agent edit does, so the
//! two take turns):
//!
//! 1. The new name must be valid and free among the instances of the kind that have the same
//!    owner, as for a new instance. The old name is exempt, so an instance can be renamed to its
//!    own name in another case. Then every agent's `agent.toml` is read (a user's instance: the
//!    owner's agents' only), and the host rewrites what names the instance
//!    ([`InstanceHost::rewrite_references`]); a file it can't rewrite refuses the rename, and
//!    every rewritten agent must still load.
//! 2. The instance is stopped, so a turn on it fails until it runs under the new name.
//! 3. Each agent's `agent.toml` is rewritten, with the agent edit machinery (a temporary file
//!    renamed into place, only that file).
//! 4. The row is renamed. The rows that refer to the instance's id (usage history, messages) stay
//!    with it.
//! 5. Each rewritten agent replaces the old one in the running configuration, and the instance is
//!    started under the new name. One that doesn't start is disabled, and keeps its new name.
//!
//! A step that fails undoes the ones before it (the agents' files and the row are put back as they
//! were, the instance starts again under the old name), and the error says what couldn't be
//! undone.

use std::path::PathBuf;

use doozers_store::Instance;
use doozers_types::{AgentId, Timestamp, UserId};
use tracing::{info, warn};

use super::manager::{InstanceManager, check_name};
use super::{InstanceError, InstanceHost, InstanceView, ReferenceChange, Rewrite};
use crate::agents::EditError;
use crate::agents::edit::{read_agent_toml, replace_agent_toml};
use crate::config::{AgentConfig, InstanceName};

/// One agent whose `agent.toml` a rename rewrites, and how many references change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRewritten {
    /// The agent.
    pub agent: AgentId,
    /// How many references to the instance its file has.
    pub changes: usize,
    /// Each reference, if the host itemizes them ([`Rewrite::Rewritten::details`]).
    pub details: Vec<ReferenceChange>,
}

/// What a rename would change beyond the instance itself, as
/// [`rename_preview`](InstanceManager::rename_preview) reports it before the admin confirms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePreview {
    /// The agents whose files are rewritten, by id.
    pub agents: Vec<AgentRewritten>,
}

/// What [`rename`](InstanceManager::rename) did.
#[derive(Debug, Clone, PartialEq)]
pub struct Renamed {
    /// The name before.
    pub from: String,
    /// The instance now.
    pub view: InstanceView,
    /// The agents whose files were rewritten.
    pub agents: Vec<AgentRewritten>,
}

/// One agent's `agent.toml`, rewritten.
struct AgentRewrite {
    id: AgentId,
    dir: PathBuf,
    before: String,
    after: String,
    config: AgentConfig,
    changes: usize,
    details: Vec<ReferenceChange>,
}

/// Everything a rename will do, decided (and every check made) before anything changes.
struct Plan {
    row: Instance,
    /// The name the instance has now, if it can run under one (a name that isn't valid can't).
    old: Option<InstanceName>,
    new: InstanceName,
    agents: Vec<AgentRewrite>,
}

impl Plan {
    fn rewritten(&self) -> Vec<AgentRewritten> {
        self.agents
            .iter()
            .map(|agent| AgentRewritten {
                agent: agent.id.clone(),
                changes: agent.changes,
                details: agent.details.clone(),
            })
            .collect()
    }
}

/// A completed step of a rename, enough to take it back.
enum Step {
    Stopped,
    Wrote {
        dir: PathBuf,
        before: String,
        after: String,
    },
    Renamed,
}

impl<H: InstanceHost> InstanceManager<H> {
    /// What renaming the instance `old` of `owner` to `new` would change: runs every check of
    /// [`rename_in`](Self::rename_in) and changes nothing.
    pub(super) async fn rename_preview_in(
        &self,
        owner: Option<&UserId>,
        old: &str,
        new: &str,
    ) -> Result<RenamePreview, InstanceError> {
        let _changing = self.changing.lock().await;
        let plan = self.plan_rename(owner, old, new).await?;
        Ok(RenamePreview {
            agents: plan.rewritten(),
        })
    }

    /// Renames the instance `old` of `owner` (ignoring ASCII case) to `new`, and rewrites what
    /// refers to its name in the agents' files: see the module docs for the steps and their undo.
    /// A disabled instance is renamed too, and started if it runs now. A turn that starts while
    /// the rename runs fails, because the instance is stopped; every later turn reads its agent as
    /// the rename left it and uses the new name.
    pub(super) async fn rename_in(
        &self,
        owner: Option<&UserId>,
        old: &str,
        new: &str,
    ) -> Result<Renamed, InstanceError> {
        let _changing = self.changing.lock().await;
        // The agents' files are rewritten, so no agent edit may run meanwhile.
        let _agents = self.agent_lock.lock().await;
        let plan = self.plan_rename(owner, old, new).await?;
        let mut done = Vec::new();
        let renamed = match self.carry_out(&plan, &mut done).await {
            Ok(row) => row,
            Err((step, error)) => {
                let undo_errors = self.take_back(&plan, done).await;
                warn!(kind = %self.kind(), instance = %plan.row.name, %step, %error, "a rename failed");
                return Err(InstanceError::Failed {
                    step,
                    error,
                    undo_errors,
                });
            }
        };
        self.load(&renamed).await;
        info!(kind = %self.kind(), from = %plan.row.name, to = %renamed.name, "instance renamed");
        Ok(Renamed {
            from: plan.row.name.clone(),
            view: self.view_of(&renamed).await?,
            agents: plan.rewritten(),
        })
    }

    /// Makes every check of a rename and decides every step, changing nothing.
    async fn plan_rename(
        &self,
        owner: Option<&UserId>,
        old: &str,
        new: &str,
    ) -> Result<Plan, InstanceError> {
        let row = self.find(owner, old).await?;
        if let Some(reason) = self.host.locked(&row.plugin) {
            return Err(InstanceError::Refused { reason });
        }
        if row.name == new {
            return Err(InstanceError::whole("the instance already has that name"));
        }
        let new_name = check_name(new)?;
        // The store refuses a name that any live row has, so a row that only names an instance
        // (a removed instance's history) is refused here, before anything changes.
        let other = match owner {
            None => self.store.instance(self.kind(), new).await?,
            Some(owner) => self.store.instance_owned(self.kind(), owner, new).await?,
        };
        if let Some(other) = other
            && other.id != row.id
        {
            return Err(if other.plugin.is_empty() {
                InstanceError::Refused {
                    reason: format!(
                        "`{new}` is the name of an instance that no longer exists and still has \
                         history: a rename never merges two instances' history, so choose \
                         another name"
                    ),
                }
            } else {
                InstanceError::Exists
            });
        }
        let agents = self.plan_agents(owner, &row.name, new).await?;
        Ok(Plan {
            old: InstanceName::new(row.name.clone()).ok(),
            row,
            new: new_name,
            agents,
        })
    }

    /// The rewrite of every agent's `agent.toml` that names the instance `old` of `owner`: every
    /// agent's for a global instance, which a user's agent may use, and the owner's agents' for a
    /// user's instance. Reads the files as the agent edit form does, and refuses if the host can't
    /// rewrite one, or an agent would stop loading.
    async fn plan_agents(
        &self,
        owner: Option<&UserId>,
        old: &str,
        new: &str,
    ) -> Result<Vec<AgentRewrite>, InstanceError> {
        let config = self.config.get();
        let (old_reference, new_reference) = (
            self.host.reference_name(owner, old),
            self.host.reference_name(owner, new),
        );
        let dirs: Vec<(AgentId, PathBuf)> = config
            .agents
            .values()
            .filter(|agent| owner.is_none() || agent.owner.as_ref() == owner)
            .map(|agent| (agent.id.clone(), agent.dir.clone()))
            .collect();
        let texts = blocking(move || {
            dirs.into_iter()
                .map(|(id, dir)| {
                    let text = read_agent_toml(&dir).map_err(|error| match error {
                        EditError::Io { path, source } => {
                            (true, format!("cannot read {path}: {source}"))
                        }
                        other => (false, other.form_message()),
                    });
                    (id, dir, text)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| InstanceError::Failed {
            step: "reading the agents' files".to_owned(),
            error,
            undo_errors: Vec::new(),
        })?;

        let mut agents = Vec::new();
        for (id, dir, text) in texts {
            let before = match text {
                Ok(text) => text,
                Err((true, error)) => {
                    return Err(InstanceError::Failed {
                        step: format!("reading the agent `{id}`"),
                        error,
                        undo_errors: Vec::new(),
                    });
                }
                Err((false, error)) => {
                    return Err(InstanceError::Refused {
                        reason: format!(
                            "the agent `{id}` can't be checked for references to the instance: \
                             {error}"
                        ),
                    });
                }
            };
            let rewritten = self
                .host
                .rewrite_references(&before, &old_reference, &new_reference);
            let (after, changes, details) = match rewritten {
                Ok(Rewrite::Unchanged) => continue,
                Ok(Rewrite::Rewritten {
                    text,
                    changes,
                    details,
                }) => (text, changes, details),
                Err(reason) => {
                    return Err(InstanceError::Refused {
                        reason: format!("the agent `{id}` can't be rewritten: {reason}"),
                    });
                }
            };
            let loaded = config
                .validate_agent(&self.root, id.as_str(), &after)
                .map_err(|error| InstanceError::Refused {
                    reason: format!(
                        "the agent `{id}` would not load after its references are rewritten: {error}"
                    ),
                })?;
            agents.push(AgentRewrite {
                id,
                dir,
                before,
                after,
                config: loaded,
                changes,
                details,
            });
        }
        Ok(agents)
    }

    /// Does the steps of `plan`, recording each in `done` as it is taken. Returns the renamed row,
    /// or the step that failed and why.
    async fn carry_out(
        &self,
        plan: &Plan,
        done: &mut Vec<Step>,
    ) -> Result<Instance, (String, String)> {
        if let Some(old) = &plan.old {
            self.host
                .stop(plan.row.id, plan.row.owner.as_ref(), old)
                .await;
            done.push(Step::Stopped);
        }
        for agent in &plan.agents {
            let why = format!("rewriting {}", agent.dir.join("agent.toml").display());
            let (dir, before, after) =
                (agent.dir.clone(), agent.before.clone(), agent.after.clone());
            let (d, b, a) = (dir.clone(), before.clone(), after.clone());
            blocking(move || replace_agent_toml(&d, &b, &a).map_err(|error| edit_reason(&error)))
                .await
                .and_then(|result| result)
                .map_err(|error| (why, error))?;
            done.push(Step::Wrote { dir, before, after });
        }
        let why = "renaming the instance in the database";
        match &plan.row.owner {
            None => self
                .store
                .rename_instance(
                    self.kind(),
                    &plan.row.name,
                    plan.new.as_str(),
                    Timestamp::now(),
                    |_| Ok(()),
                )
                .await
                .map(drop),
            Some(_) => self
                .store
                .instance_rename_owned(plan.row.id, plan.new.as_str(), Timestamp::now())
                .await
                .map(drop),
        }
        .map_err(|error| (why.to_owned(), error.to_string()))?;
        done.push(Step::Renamed);
        let renamed = self
            .store
            .instance_by_id(plan.row.id)
            .await
            .map_err(|error| (why.to_owned(), error.to_string()))?
            .ok_or_else(|| (why.to_owned(), "the instance vanished".to_owned()))?;
        for agent in &plan.agents {
            if let Err(error) = self.config.replace_agent(agent.config.clone()) {
                warn!(agent = %agent.id, %error, "an agent rewritten by a rename is gone");
            }
        }
        Ok(renamed)
    }

    /// Takes the `done` steps of `plan` back, newest first. Returns what couldn't be undone.
    async fn take_back(&self, plan: &Plan, done: Vec<Step>) -> Vec<String> {
        let mut errors = Vec::new();
        for step in done.into_iter().rev() {
            match step {
                Step::Renamed => {
                    if let Err(error) = self.store.instance_restore(&plan.row).await {
                        errors.push(format!("put the instance's row back: {error}"));
                    }
                }
                Step::Wrote { dir, before, after } => {
                    let path = dir.join("agent.toml");
                    let back = blocking(move || {
                        replace_agent_toml(&dir, &after, &before)
                            .map_err(|error| edit_reason(&error))
                    })
                    .await
                    .and_then(|result| result);
                    if let Err(error) = back {
                        errors.push(format!("put {} back: {error}", path.display()));
                    }
                }
                Step::Stopped => self.load(&plan.row).await,
            }
        }
        errors
    }
}

/// Runs `work` where it may block, for the file system steps.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| error.to_string())
}

/// Why `agent.toml` couldn't be replaced, for the error of a step.
fn edit_reason(error: &EditError) -> String {
    match error {
        EditError::Stale => "the file changed while the rename ran".to_owned(),
        other => other.form_message(),
    }
}

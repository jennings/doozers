//! Forgetting a user (PLAN section 11.4): the operation behind **Remove** on the user pages of the
//! web UI. Design: `Docs/technical/storage.md#forgetting-a-user`.
//!
//! [`Forgetter::forget`] deletes everything Doozers keeps about a user, then the user. The order
//! is chosen so that a crash or a failure at any step leaves a user who is disabled, so unusable,
//! and who can be removed again: every step does nothing when its work is already done.
//!
//! 1. **Refuses** the admin's own removal ([`ForgetError::Yourself`]), and while the user is being
//!    worked for ([`ForgetError::Busy`]): a turn they asked for is running, a session of theirs
//!    has a turn running, a holder (a job's turn or reply), or queued messages, or the same is
//!    found in the database ([`UserActivity`]: the session manager, and the scheduler for a run of
//!    a job they made, an isolated run's turn included). Doozers does not stop the
//!    turn: the page tells the admin to have the user `/stop` it, or to wait, which is also what
//!    removing an agent or deleting a chat does. Nothing has changed when it is refused.
//! 2. **Disables** the user ([`Users::set_state`]), which is where the last-active-admin guard
//!    applies ([`ForgetError::LastAdmin`], nothing changed). A disabled user can't sign in and
//!    their messages are dropped, so no new work starts. Work that began before the change took
//!    effect is looked for once more; if it is found, the user is made active again if they were
//!    and the removal is refused.
//! 3. **Deletes their rows** in one transaction ([`Store::user_data_forget`]): direct and job
//!    sessions with their summaries, inbox and outbox rows, runtime jobs, web sessions, link codes,
//!    invites, password, passkeys, and OpenID Connect connections, SSH key rows; in group sessions
//!    their messages become tombstones and the summaries covering them are deleted for
//!    compaction to write again; usage rows keep their token counts without the user. Then it
//!    **denies their pending approvals** ([`ApprovalBoard::forget_user`]) and **tells the
//!    scheduler** their jobs are gone, which stops them.
//! 4. **Deletes their workspaces** through the environments' plugins
//!    ([`Workspaces::delete`]: a direct conversation's and a job run's), then removes the rows
//!    that name them. A plugin that can't be reached leaves the workspace `deleting` for the
//!    sweep, and the row, now without the user, stays until then.
//! 5. **Removes the instances they own**, each kind through its manager
//!    ([`ForgetOptions::instances`]): the toolset instances of their own MCP servers, and the
//!    instances of any other kind a user can own except the model providers, which step 7 does.
//!    Each is stopped and removed as its owner would remove it, which deletes its secrets and
//!    data, and then [`Store::instances_forget_user`] tombstones what is left of their rows of
//!    that kind and clears the owner, so the history that names an instance (usage) outlives the
//!    user without them. An instance of a locked plugin can't be removed this way: it is logged
//!    and skipped, and doesn't keep the user from being removed.
//! 6. **Deletes their secrets**, everything under `users/<user>/` in the secret store (their SSH
//!    keys among them).
//! 7. **Removes their model providers**, the instances they own, through the provider manager: each
//!    is stopped and withdrawn from the registry, and its row becomes a tombstone (its secrets are
//!    already gone with step 6). The rows then lose their owner and keep a name no live provider
//!    can have (`my:<name>`), so the usage history stays without the user
//!    ([`Store::instances_forget_user`], for the kind of provider only: another kind's step finds
//!    its rows still owned). They are taken out of the access list of every global
//!    provider that names them ([`InstanceManager::forget_access`]); a list they were alone on
//!    stays a list of no one. Doing it again finds nothing to do.
//! 8. **Deletes the agents they own** ([`AgentConfig::owner`](crate::config::AgentConfig)), under
//!    the agent manager's lock: each is taken out of the running configuration, its memory
//!    database is closed, its runtime jobs are deleted, and its directory, with `agent.toml`,
//!    `SOUL.md`, skills, and `memory.db`, shared memories included, is renamed atomically to
//!    `agents/.<agent>.deleting` (which config loading skips) and then deleted. Nothing is moved to
//!    the trash, since the agent's memories are the user's data. If the jobs or the rename fail,
//!    the agent is put back untouched and the removal fails; removing the user again retries it.
//!    If deleting the renamed directory fails, that is logged and the startup sweep finishes it.
//! 9. **Deletes their private memories** in the `memory.db` of every other agent. A shared memory
//!    they wrote stays for everyone, without an author.
//! 10. **Removes `users/<user>/`** (`USER.md` and anything else in it).
//! 11. **Deletes the user** ([`Users::remove`]), whose row cascades to their identities.
//! 12. **Writes the summaries of group sessions again** ([`GroupSummaries`]). Summaries are
//!     cumulative, so deleting the ones that covered the user's messages (step 3) dropped a long
//!     group's whole compacted history, which may not fit a model's context. The agent loop
//!     compacts those sessions as a turn would, with the agent's compaction model, from the
//!     tombstoned messages. It starts right after step 3, because only that call knows which
//!     sessions lost summaries, and runs in the background: the admin doesn't wait for the model,
//!     and the removal's lock is released. It is best effort: a provider that can't be reached is
//!     logged, and the session's next turn compacts what is left.
//!
//! # What stays
//!
//! Blobs that only deleted messages referenced are left to the blob sweep, which finds them by
//! scanning the tables for references, so a message that is gone no longer keeps one. The
//! `trash/agents/` directories of agents removed earlier are not read by Doozers and are not
//! touched. An in-flight environment command or MCP connection of the user's, if one is left
//! after their turn ended, ends when it does.

use std::io;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use doozers_store::{
    DeleteReason, SessionId, Store, UserData, UserDataDeletion, UserState, WorkspaceOwner,
    WorkspaceRecord,
};
use doozers_types::{AgentId, ConversationId, Kind, UserId};
use tokio::sync::Mutex;
use tokio_util::task::TaskTracker;
use tracing::{error, info, warn};

use crate::agent_loop::AgentLoop;
use crate::agents::create::deleting_name;
use crate::approvals::ApprovalBoard;
use crate::instances::{InstanceError, InstanceManager, UserInstances};
use crate::memory_dbs::MemoryDbs;
use crate::paths::DataRoot;
use crate::providers::ProviderHost;
use crate::registry::Registry;
use crate::scheduler::{JobChanges, Scheduler};
use crate::secrets::{SecretError, SecretPath, SecretProvider};
use crate::sessions::{Clock, Sessions};
use crate::users::{User, UserError, Users};
use crate::workspaces::{WorkspaceError, Workspaces};

#[cfg(test)]
mod tests;

/// Tells whether a user is being worked for. The daemon's is the session manager.
#[async_trait]
pub trait UserActivity: Send + Sync + std::fmt::Debug {
    /// Whether a turn is running for `user`, in a session of theirs or at their request, or
    /// messages of theirs are queued.
    async fn is_busy(&self, user: &UserId) -> bool;
}

/// The daemon's [`UserActivity`]: a user is busy while the session manager has work for them (a
/// turn, a hold, queued messages) or the scheduler has a run of a job they made going, an
/// isolated run's turn included, which the session manager doesn't know.
#[derive(Debug, Clone)]
pub struct DaemonUserActivity {
    /// The session manager.
    pub sessions: Sessions,
    /// The scheduler.
    pub scheduler: Scheduler,
}

#[async_trait]
impl UserActivity for DaemonUserActivity {
    async fn is_busy(&self, user: &UserId) -> bool {
        self.scheduler.user_busy(user) || self.sessions.user_busy(user).await
    }
}

/// Writes the summaries of a group session again. The daemon's is the agent loop, which compacts
/// as a turn does.
#[async_trait]
pub trait GroupSummaries: Send + Sync {
    /// Compacts group session `session`, whose summaries were deleted, until its history fits the
    /// model's context again. Failures are the implementation's to log: the next turn compacts
    /// what is left.
    async fn regenerate(&self, session: SessionId);
}

#[async_trait]
impl GroupSummaries for AgentLoop {
    async fn regenerate(&self, session: SessionId) {
        self.recompact_session(session).await;
    }
}

/// What [`Forgetter::new`] works with.
#[derive(Clone)]
pub struct ForgetOptions {
    /// The database.
    pub store: Store,
    /// The users: disabled first and removed last.
    pub users: Arc<Users>,
    /// The data root: the agents' `memory.db` files and `users/<user>/`.
    pub root: DataRoot,
    /// The agents' memory databases.
    pub memory_dbs: MemoryDbs,
    /// The registry, whose running configuration the agents a user owns are taken out of.
    pub registry: Arc<Registry>,
    /// The agent manager's lock, held while a user's agents are deleted so that no agent is
    /// created or edited meanwhile.
    pub agent_lock: Arc<Mutex<()>>,
    /// The secret store, from which everything under `users/<user>/` is deleted.
    pub secrets: Arc<dyn SecretProvider>,
    /// The model providers: the ones a user owns are removed, and the user is taken off the
    /// access list of every global one.
    pub providers: Arc<InstanceManager<ProviderHost>>,
    /// The workspaces, deleted through their environments.
    pub workspaces: Workspaces,
    /// The pending approvals, which are denied.
    pub approvals: Arc<ApprovalBoard>,
    /// Tells the scheduler that runtime jobs were deleted.
    pub jobs: JobChanges,
    /// The kinds of instance a user can own, each through its manager: toolsets for a user's own
    /// MCP servers, and any other kind whose instances users create. Their instances are stopped
    /// and removed when the user is forgotten.
    pub instances: Vec<Arc<dyn UserInstances>>,
    /// Whether a user is being worked for, which keeps them from being removed.
    pub activity: Arc<dyn UserActivity>,
    /// Writes the summaries of group sessions again.
    pub summaries: Arc<dyn GroupSummaries>,
    /// The time source.
    pub clock: Arc<dyn Clock>,
}

/// Forgets users. Cheap to clone; the clones share one lock, so only one removal runs at a time.
#[derive(Clone)]
pub struct Forgetter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Forgetter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forgetter").finish_non_exhaustive()
    }
}

struct Inner {
    options: ForgetOptions,
    /// The summaries being written again in the background.
    regenerating: TaskTracker,
    /// Held across a whole removal and its preview's reads of what a removal changes.
    one_at_a_time: Mutex<()>,
}

/// Why a removal is refused, which the confirmation page says before the admin presses the
/// button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The user is the admin asking.
    Yourself,
    /// The user is the last active admin.
    LastAdmin,
}

impl Refusal {
    /// The reason, in a sentence.
    pub fn message(self) -> &'static str {
        match self {
            Self::Yourself => {
                "You can't remove yourself. Ask another admin to remove your account."
            }
            Self::LastAdmin => {
                "This is the last active admin. Make another user an admin first: the last active \
                 admin can't be removed."
            }
        }
    }
}

/// The private memories of a user in one agent's `memory.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMemories {
    /// The agent.
    pub agent: AgentId,
    /// How many private memories the user has with it.
    pub memories: u64,
}

/// An instance a user owns, as the confirmation page lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedInstance {
    /// The kind of instance.
    pub kind: Kind,
    /// Its name.
    pub name: String,
}

/// What removing a user would delete now, for the confirmation page.
#[derive(Debug, Clone, PartialEq)]
pub struct ForgetPreview {
    /// The user.
    pub user: User,
    /// What they have in the database.
    pub data: UserData,
    /// Their private memories, in each agent that has some. Agents they own aren't in the list:
    /// they are deleted whole.
    pub memories: Vec<AgentMemories>,
    /// The agents they own, which are deleted with all that is in them.
    pub agents: Vec<AgentId>,
    /// The instances they own, which are stopped and removed with their secrets and data.
    pub instances: Vec<OwnedInstance>,
    /// How many secrets are in their space of the secret store, SSH keys included.
    pub secrets: usize,
    /// The names of the model providers they own, which are removed.
    pub providers: Vec<String>,
    /// The global providers whose access list names them, which they are taken off.
    pub access_lists: Vec<String>,
    /// Whether `users/<user>/` exists.
    pub profile: bool,
    /// The workspaces that would be deleted, with the environments that hold them.
    pub workspaces: Vec<WorkspaceRecord>,
    /// How many approvals wait for their answer.
    pub approvals: usize,
    /// Whether they are being worked for now. While they are, removal is refused.
    pub busy: bool,
    /// Why removal would be refused, if it would be.
    pub refusal: Option<Refusal>,
}

impl ForgetPreview {
    /// Whether removal would be refused now.
    pub fn is_blocked(&self) -> bool {
        self.busy || self.refusal.is_some()
    }
}

/// What forgetting a user did.
#[derive(Debug, Clone, PartialEq)]
pub struct Forgotten {
    /// The user as they were.
    pub user: User,
    /// The rows changed in the database.
    pub data: UserData,
    /// The conversations of their deleted direct sessions, as (channel instance, conversation id):
    /// what a channel keeps live for one (the web channel's chat state) is the channel's to drop.
    pub conversations: Vec<(String, ConversationId)>,
    /// Private memories deleted, in agents they didn't own.
    pub memories: u64,
    /// Shared memories that stay, now without an author.
    pub shared_memories: u64,
    /// The agents they owned, deleted.
    pub agents: Vec<AgentId>,
    /// Secrets deleted.
    pub secrets: usize,
    /// Instances they owned of the kinds that have a manager, removed.
    pub instances: usize,
    /// Model providers they owned, removed.
    pub providers: usize,
    /// Global providers whose access list they were taken off.
    pub access_lists: usize,
    /// Live workspaces deleted.
    pub workspaces: usize,
    /// Pending approvals denied.
    pub approvals: usize,
    /// Whether `users/<user>/` was removed.
    pub profile: bool,
    /// The group sessions whose summaries were written again, as far as the model allowed.
    pub group_sessions: usize,
}

/// Why a user wasn't forgotten (or not completely: a failure after the first change leaves the
/// user disabled, and removing them again finishes the job).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ForgetError {
    /// There is no such user.
    #[error("there is no user `{0}`")]
    NoSuchUser(UserId),
    /// The admin asked to remove themselves.
    #[error("{}", Refusal::Yourself.message())]
    Yourself,
    /// The user is the last active admin.
    #[error("{}", Refusal::LastAdmin.message())]
    LastAdmin,
    /// The user is being worked for. Nothing was removed, and the user is as they were.
    #[error(
        "the user has a chat or a scheduled job running, or messages waiting; have them stop it \
         (`/stop` in the chat) or wait until it's done"
    )]
    Busy,
    /// The database failed.
    #[error("database error: {0}")]
    Store(#[from] doozers_store::Error),
    /// A workspace couldn't be deleted.
    #[error("cannot delete a workspace: {0}")]
    Workspaces(#[from] WorkspaceError),
    /// The secret store failed.
    #[error("the secret store failed: {0}")]
    Secrets(#[from] SecretError),
    /// A directory couldn't be read or removed.
    #[error("cannot remove {path}: {source}")]
    Io {
        /// What was being read or removed.
        path: String,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// A workspace was created for the user while they were being removed. The removal didn't
    /// finish: removing the user again does.
    #[error("a workspace of the user appeared while they were being removed; remove them again")]
    WorkspaceAppeared,
    /// An instance the user owns, a model provider among them, couldn't be removed, or an access
    /// list couldn't be read. The user is disabled; removing them again retries it.
    #[error("cannot remove an instance of the user: {0}")]
    Instances(#[from] InstanceError),
    /// Disabling or deleting the user failed.
    #[error("cannot change the user: {0}")]
    User(UserError),
}

impl ForgetError {
    /// Whether the admin can act on it (the page shows it as a refusal, not a failure): the user
    /// doesn't exist, it's the admin or the last admin, or the user is busy.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::NoSuchUser(_) | Self::Yourself | Self::LastAdmin | Self::Busy
        )
    }

    fn user(error: UserError) -> Self {
        match error {
            UserError::NoSuchUser(user) => Self::NoSuchUser(user),
            UserError::LastAdmin => Self::LastAdmin,
            other => Self::User(other),
        }
    }
}

impl Forgetter {
    /// A forgetter over `options`.
    pub fn new(options: ForgetOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                options,
                regenerating: TaskTracker::new(),
                one_at_a_time: Mutex::new(()),
            }),
        }
    }

    fn options(&self) -> &ForgetOptions {
        &self.inner.options
    }

    fn find(&self, user: &UserId) -> Result<User, ForgetError> {
        self.options()
            .users
            .list()
            .get()
            .user(user)
            .cloned()
            .ok_or_else(|| ForgetError::NoSuchUser(user.clone()))
    }

    /// Why `acting` can't remove `user`, if they can't.
    fn refusal(&self, acting: &UserId, user: &User) -> Option<Refusal> {
        if &user.id == acting {
            return Some(Refusal::Yourself);
        }
        let directory = self.options().users.list().get();
        let last = user.is_admin()
            && !directory
                .users()
                .iter()
                .any(|other| other.id != user.id && other.is_admin());
        last.then_some(Refusal::LastAdmin)
    }

    /// The agents that have a `memory.db`, by id.
    async fn memory_agents(&self) -> Result<Vec<AgentId>, ForgetError> {
        let dir = self.options().root.agents_dir();
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(ForgetError::Io {
                    path: dir.display().to_string(),
                    source,
                });
            }
        };
        let mut agents = Vec::new();
        loop {
            let entry = entries
                .next_entry()
                .await
                .map_err(|source| ForgetError::Io {
                    path: dir.display().to_string(),
                    source,
                })?;
            let Some(entry) = entry else { break };
            let Some(agent) = entry
                .file_name()
                .to_str()
                .and_then(|name| AgentId::new(name).ok())
            else {
                continue;
            };
            if tokio::fs::try_exists(entry.path().join("memory.db"))
                .await
                .unwrap_or(false)
            {
                agents.push(agent);
            }
        }
        agents.sort();
        Ok(agents)
    }

    /// The secrets in `user`'s space of the secret store.
    async fn user_secrets(&self, user: &UserId) -> Result<Vec<SecretPath>, ForgetError> {
        Ok(self
            .options()
            .secrets
            .list(None)
            .await?
            .into_iter()
            .map(|secret| secret.path)
            .filter(|path| path.owner() == Some(user.as_str()))
            .collect())
    }

    /// `users/<user>/`, if the id is a valid directory name.
    fn profile_dir(&self, user: &UserId) -> Option<std::path::PathBuf> {
        self.options().root.user_dir(user.as_str()).ok()
    }

    /// What removing `user` would delete, for the confirmation page, and why it would be refused.
    ///
    /// # Errors
    ///
    /// [`ForgetError::NoSuchUser`], or the error of reading what the page lists.
    pub async fn preview(
        &self,
        acting: &UserId,
        user: &UserId,
    ) -> Result<ForgetPreview, ForgetError> {
        let options = self.options();
        let found = self.find(user)?;
        let agents = self.owned_agents(user);
        let instances = self.owned_instances(user).await?;
        let mut memories = Vec::new();
        for agent in self.memory_agents().await? {
            if agents.contains(&agent) {
                continue;
            }
            let count = options
                .memory_dbs
                .get(&agent)
                .await?
                .user_memories(user)
                .await?;
            if count > 0 {
                memories.push(AgentMemories {
                    agent,
                    memories: count,
                });
            }
        }
        let profile = match self.profile_dir(user) {
            Some(dir) => tokio::fs::try_exists(&dir).await.unwrap_or(false),
            None => false,
        };
        Ok(ForgetPreview {
            refusal: self.refusal(acting, &found),
            data: options.store.user_data(user).await?,
            memories,
            agents,
            instances,
            secrets: self.user_secrets(user).await?.len(),
            providers: options
                .providers
                .owned_rows(user)
                .await?
                .into_iter()
                .map(|row| row.name)
                .collect(),
            access_lists: options.providers.access_lists_of(user).await?,
            profile,
            workspaces: options.store.user_workspaces(user).await?,
            approvals: options.approvals.pending_for(user),
            busy: options.activity.is_busy(user).await,
            user: found,
        })
    }

    /// Forgets `user`, for the admin `acting` (see the [module docs](self)).
    ///
    /// # Errors
    ///
    /// [`ForgetError::NoSuchUser`], [`Yourself`](ForgetError::Yourself),
    /// [`LastAdmin`](ForgetError::LastAdmin), and [`Busy`](ForgetError::Busy) change nothing. Any
    /// other error leaves the user disabled with some of their data deleted: removing them again
    /// finishes it.
    pub async fn forget(&self, acting: &UserId, user: &UserId) -> Result<Forgotten, ForgetError> {
        let options = self.options();
        let _one_at_a_time = self.inner.one_at_a_time.lock().await;
        let found = self.find(user)?;
        if &found.id == acting {
            return Err(ForgetError::Yourself);
        }
        if options.activity.is_busy(user).await {
            return Err(ForgetError::Busy);
        }
        // The last-admin guard is the disable: a user who is disabled already isn't an active
        // admin, and a removal that failed halfway is finished.
        let was_active = found.is_active();
        if was_active {
            options
                .users
                .set_state(user, UserState::Disabled, options.clock.now())
                .await
                .map_err(ForgetError::user)?;
        }
        if options.activity.is_busy(user).await {
            self.reactivate(user, was_active).await;
            return Err(ForgetError::Busy);
        }

        let sessions = options.store.user_session_ids(user).await?;
        let (data, conversations, group_sessions) =
            match options.store.user_data_forget(user).await? {
                UserDataDeletion::Done {
                    data,
                    conversations,
                    group_sessions,
                } => (*data, conversations, group_sessions),
                UserDataDeletion::Busy => {
                    self.reactivate(user, was_active).await;
                    return Err(ForgetError::Busy);
                }
            };
        // Started now and not at the end, so a failure further on doesn't lose them: the sessions
        // are known only from this call, since a retry's finds no summaries left to delete. They
        // run in the background, so the admin doesn't wait for the model, and without the lock.
        for session in &group_sessions {
            let (summaries, session) = (options.summaries.clone(), *session);
            self.inner
                .regenerating
                .spawn(async move { summaries.regenerate(session).await });
        }
        let approvals = options.approvals.forget_user(user, &sessions);
        options.jobs.notify();

        let workspaces = self.delete_workspaces(user).await?;
        let instances = self.delete_instances(user).await?;
        let secrets = self.delete_secrets(user).await?;
        let (providers, access_lists) = self.delete_providers(user).await?;
        let agents = self.delete_agents(user).await?;
        let (memories, shared_memories) = self.delete_memories(user).await?;
        let profile = self.delete_profile(user).await?;
        let removed = options
            .users
            .remove(user)
            .await
            .map_err(ForgetError::user)?;
        info!(
            %user,
            by = %acting,
            sessions = data.direct_sessions + data.job_sessions,
            agents = agents.len(),
            memories,
            secrets,
            instances,
            providers,
            access_lists,
            workspaces,
            "user forgotten"
        );
        Ok(Forgotten {
            user: removed,
            data,
            conversations,
            memories,
            shared_memories,
            agents,
            secrets,
            instances,
            providers,
            access_lists,
            workspaces,
            approvals,
            profile,
            group_sessions: group_sessions.len(),
        })
    }

    /// Waits until the summaries being written again in the background are done. For tests and
    /// for shutdown.
    pub async fn settled(&self) {
        let tracker = &self.inner.regenerating;
        tracker.close();
        tracker.wait().await;
        tracker.reopen();
    }

    /// Makes `user` active again after a removal was refused as busy, if they were active.
    async fn reactivate(&self, user: &UserId, was_active: bool) {
        if !was_active {
            return;
        }
        let options = self.options();
        if let Err(error) = options
            .users
            .set_state(user, UserState::Active, options.clock.now())
            .await
        {
            warn!(%user, %error, "cannot make a user active again after a refused removal");
        }
    }

    /// Deletes the live workspaces of `user` through their plugins and removes the rows. Returns
    /// how many it deleted.
    async fn delete_workspaces(&self, user: &UserId) -> Result<usize, ForgetError> {
        let options = self.options();
        let live = options.store.user_workspaces(user).await?;
        let mut deleted = 0;
        for record in live {
            let reason = match record.owner {
                WorkspaceOwner::Conversation { .. } => DeleteReason::ChatDeleted,
                WorkspaceOwner::Job { .. } => DeleteReason::JobRunEnded,
            };
            if options
                .workspaces
                .delete(&record.owner, reason)
                .await?
                .is_some()
            {
                deleted += 1;
            }
        }
        match options.store.workspaces_forget_user(user).await {
            Ok(_) => Ok(deleted),
            // One was created after the list was read. Data is deleted already, so this is a
            // failure that removing the user again finishes, not a refusal.
            Err(doozers_store::Error::Conflict(_)) => Err(ForgetError::WorkspaceAppeared),
            Err(error) => Err(error.into()),
        }
    }

    /// The instances `user` owns, of every kind that has a manager, by kind and name.
    async fn owned_instances(&self, user: &UserId) -> Result<Vec<OwnedInstance>, ForgetError> {
        let mut owned = Vec::new();
        for manager in &self.options().instances {
            for name in manager.names_owned_by(user).await? {
                owned.push(OwnedInstance {
                    kind: manager.kind(),
                    name,
                });
            }
        }
        Ok(owned)
    }

    /// Stops and removes the instances `user` owns, each through its manager (which deletes its
    /// secrets and data), then tombstones what is left of their rows of that manager's kind and
    /// clears the owner ([`Store::instances_forget_user`]). Returns how many instances it
    /// removed. Running it again finds none.
    ///
    /// An instance of a locked plugin (part of the core) can't be removed by its manager. It is
    /// logged and skipped, so it can't keep the user from being removed, and its row loses its
    /// owner with the rest.
    async fn delete_instances(&self, user: &UserId) -> Result<usize, ForgetError> {
        let options = self.options();
        let mut removed = 0;
        for manager in &options.instances {
            for name in manager.names_owned_by(user).await? {
                match manager.remove_owned_by(user, &name).await {
                    Ok(()) => {
                        info!(%user, kind = ?manager.kind(), instance = %name, "instance deleted with its owner");
                        removed += 1;
                    }
                    // Removed meanwhile, by the user or by the earlier try of this removal.
                    Err(InstanceError::NotFound) => {}
                    Err(InstanceError::Refused { reason }) => {
                        warn!(
                            %user,
                            kind = ?manager.kind(),
                            instance = %name,
                            %reason,
                            "instance of a user who is being removed can't be removed with them, so it is left"
                        );
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            removed += options
                .store
                .instances_forget_user(user, manager.kind(), options.clock.now())
                .await?;
        }
        Ok(removed)
    }

    /// Deletes every secret in the user's space. Returns how many.
    async fn delete_secrets(&self, user: &UserId) -> Result<usize, ForgetError> {
        let mut deleted = 0;
        for path in self.user_secrets(user).await? {
            if self.options().secrets.delete(&path).await? {
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Removes the model providers `user` owns and takes them off the access list of every global
    /// provider. Returns how many providers were removed and how many lists they were on. Needs
    /// nothing from the other steps, and does nothing when it has run before.
    async fn delete_providers(&self, user: &UserId) -> Result<(usize, usize), ForgetError> {
        let options = self.options();
        let providers = options.providers.owned_by(user);
        let mut removed = 0;
        for row in options.providers.owned_rows(user).await? {
            match providers.remove(&row.name).await {
                Ok(()) => removed += 1,
                // Removed meanwhile: what the step is for.
                Err(InstanceError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        // Last, since a failure above must leave the rows owned, for the next attempt to find.
        options
            .store
            .instances_forget_user(user, options.providers.kind(), options.clock.now())
            .await?;
        let lists = options.providers.forget_access(user).await?;
        Ok((removed, lists.len()))
    }

    /// The agents `user` owns, by id.
    fn owned_agents(&self, user: &UserId) -> Vec<AgentId> {
        let mut agents: Vec<AgentId> = self
            .options()
            .registry
            .config()
            .agents
            .values()
            .filter(|agent| agent.owner.as_ref() == Some(user))
            .map(|agent| agent.id.clone())
            .collect();
        agents.sort();
        agents
    }

    /// Deletes the agents `user` owns, one after the other, under the agent manager's lock.
    /// Returns their ids. An agent whose files can't be deleted is put back in the configuration,
    /// and the removal stops with the error.
    async fn delete_agents(&self, user: &UserId) -> Result<Vec<AgentId>, ForgetError> {
        let options = self.options();
        let _agents = options.agent_lock.lock().await;
        let live = options.registry.live_config();
        let mut deleted = Vec::new();
        for id in self.owned_agents(user) {
            let Some(agent) = live.remove_agent(&id) else {
                continue;
            };
            // Closed first, so a turn or a tool call that began before the take-out can't keep
            // the database open while its directory is deleted: none can start for an agent that
            // is out of the configuration.
            options.memory_dbs.close(&id).await;
            let gone = self.delete_agent_files(&id, &agent.dir).await;
            options.jobs.notify();
            if let Err(error) = gone {
                if let Err(put_back) = live.add_agent(agent) {
                    error!(agent = %id, error = %put_back, "cannot put the agent back");
                }
                return Err(error);
            }
            info!(agent = %id, %user, "agent deleted with its owner");
            deleted.push(id);
        }
        Ok(deleted)
    }

    /// Deletes `id`'s runtime jobs and its directory `dir`. The directory is first renamed
    /// atomically to `agents/.<id>.deleting` (config loading skips dot names), so a failure can
    /// never leave a half-deleted `agents/<id>/` that would stop the next start, then deleted. An
    /// error means the agent is as it was; a deletion of the renamed directory that fails is
    /// logged and left for the sweep at startup.
    async fn delete_agent_files(&self, id: &AgentId, dir: &Path) -> Result<(), ForgetError> {
        self.options().store.agent_jobs_delete(id.clone()).await?;
        let io_error = |path: &Path, source| ForgetError::Io {
            path: path.display().to_string(),
            source,
        };
        let Some(parent) = dir.parent() else {
            return Ok(());
        };
        let staging = parent.join(deleting_name(id.as_str()));
        // What an earlier deletion of an agent with this id left, if it did.
        match tokio::fs::remove_dir_all(&staging).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(dir = %staging.display(), %error, "cannot clear an earlier deletion")
            }
        }
        match tokio::fs::rename(dir, &staging).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(io_error(dir, source)),
        }
        if let Err(error) = tokio::fs::remove_dir_all(&staging).await {
            warn!(
                dir = %staging.display(), %error,
                "cannot finish deleting an agent's directory; it is removed at the next start"
            );
        }
        Ok(())
    }

    /// Deletes the user's private memories in every agent's `memory.db`. Returns how many it
    /// deleted and how many shared memories lost their author.
    async fn delete_memories(&self, user: &UserId) -> Result<(u64, u64), ForgetError> {
        let (mut deleted, mut detached) = (0, 0);
        for agent in self.memory_agents().await? {
            let store = self.options().memory_dbs.get(&agent).await?;
            let (gone, kept) = store.forget_user(user).await?;
            deleted += gone;
            detached += kept;
        }
        Ok((deleted, detached))
    }

    /// Removes `users/<user>/`. Returns whether it was there.
    async fn delete_profile(&self, user: &UserId) -> Result<bool, ForgetError> {
        let Some(dir) = self.profile_dir(user) else {
            return Ok(false);
        };
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(ForgetError::Io {
                path: dir.display().to_string(),
                source,
            }),
        }
    }
}

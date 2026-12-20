//! Sessions and turns: the inbound pipeline from channel events to turns (PLAN sections 4.5,
//! 6.2, 6.3, 8.5). Design: `Docs/technical/sessions.md`.
//!
//! [`Sessions`] consumes every attached channel's event stream, classifies each message with the
//! [`Router`], stores it in the `inbox` (deduplicated on instance and event id) and only then
//! acks it, and runs at most one turn per session through a [`TurnRunner`]. Messages that arrive
//! while a turn runs stay `queued` in the inbox and start the next turn. At startup it recovers
//! from a restart: empty tool-result slots get `interrupted`, rows of turns that were running
//! become `unknown`, and each requester is told.

mod driver;
mod hold;
mod inbound;
mod recovery;
mod turn;

#[cfg(test)]
mod tests;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use doozers_store::{Session, SessionId, SessionKey, Store};
use doozers_types::{AgentId, Channel, ConversationId, Timestamp, UserId};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::commands::{ApprovalReply, NoPendingApprovals};
use crate::config::{AgentConfig, BusyMode, InstanceName, LiveConfig};
use crate::registry::Registry;
use crate::router::{LinkRequest, Routed, Router};
use crate::workspaces::{DeleteReason, Recreation, WorkspaceOwner, Workspaces};

pub use hold::HeldRunner;
pub use inbound::ChannelStatusRecord;
pub use turn::{JobTurn, Reply, Steering, Turn, TurnMessage, TurnOutcome, TurnRunner};

/// How long inbox rows are kept as dedupe keys after they were received (PLAN section 8.5).
pub const DEDUPE_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How often dedupe keys older than [`DEDUPE_RETENTION`] are pruned. The first prune runs at
/// startup.
pub const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The synthetic result startup recovery puts in every empty tool-result slot (PLAN section 6.3).
pub const INTERRUPTED_RESULT: &str = "interrupted";

/// What startup recovery tells the requester of each turn a restart cut off (PLAN section 6.3).
pub const INTERRUPTED_NOTICE: &str = "Interrupted by a restart; resend if needed.";

/// How long [`Sessions::detach_channel`] waits for the pump to finish its event.
pub const DETACH_TIMEOUT: Duration = Duration::from_secs(10);

/// The current time. [`SystemClock`] in the daemon; tests drive their own.
pub trait Clock: Send + Sync {
    /// Now.
    fn now(&self) -> Timestamp;
}

/// The system's wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

/// Finds the channel registered for an instance. Implemented by [`Registry`]. Looked up at each
/// use, so a channel a plugin restart replaced is picked up.
pub trait ChannelLookup: Send + Sync {
    /// The channel registered for instance `instance`, if any.
    fn channel(&self, instance: &str) -> Option<Arc<dyn Channel>>;
}

impl ChannelLookup for Registry {
    fn channel(&self, instance: &str) -> Option<Arc<dyn Channel>> {
        Registry::channel(self, instance)
    }
}

/// The approvals code, as the inbound pipeline sees it: whether a `yes`/`no` is an approval
/// reply, and where a reply goes. The daemon's is [`ApprovalBoard`](crate::approvals::ApprovalBoard);
/// [`NoPendingApprovals`] has nothing pending, ever.
#[async_trait]
pub trait Approvals: Send + Sync {
    /// Whether `to.user` has an approval pending in session `to.session`; with `code`, one with
    /// that short code. See [`PendingApprovals`](crate::commands::PendingApprovals).
    fn is_pending(&self, to: &Routed, code: Option<&str>) -> bool;

    /// Delivers a reply. Called only after the reply's event is recorded and acked, once per
    /// event (redeliveries are deduplicated).
    async fn answer(&self, to: Routed, reply: ApprovalReply);
}

#[async_trait]
impl Approvals for NoPendingApprovals {
    fn is_pending(&self, _: &Routed, _: Option<&str>) -> bool {
        false
    }

    async fn answer(&self, to: Routed, _: ApprovalReply) {
        // Unreachable through `classify`, which returns approval replies only while pending.
        tracing::warn!(
            agent = %to.session.agent,
            channel = to.session.channel,
            "approval reply with no approval pending; ignored"
        );
    }
}

/// What `/env reset` did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnvReset {
    /// The conversation had a workspace: it was deleted and a new one created in the same
    /// environment with the same options.
    Done,
    /// The conversation has no workspace.
    NoWorkspace,
    /// The reset failed or only half worked; the message is for the user.
    Failed(String),
}

/// The workspaces code, as the inbound pipeline sees it: what `/env reset` does. The daemon's is
/// [`Workspaces`]; [`NoEnvResets`] has no workspaces.
#[async_trait]
pub trait EnvResets: Send + Sync {
    /// Deletes the workspace of the conversation `key` that belongs to `user` (who asked) and
    /// creates it again with the same environment and options. Called only after the command's
    /// event is recorded and acked, once per event.
    async fn reset(&self, key: &SessionKey, user: &UserId) -> EnvReset;
}

#[async_trait]
impl EnvResets for Workspaces {
    async fn reset(&self, key: &SessionKey, user: &UserId) -> EnvReset {
        let owner = WorkspaceOwner::Conversation {
            agent: key.agent.clone(),
            channel: key.channel.clone(),
            conversation: key.conversation.clone(),
            user: Some(user.clone()),
        };
        match self.recreate(&owner, DeleteReason::UserReset).await {
            Ok(None) => EnvReset::NoWorkspace,
            Ok(Some(Recreation { created: Ok(_), .. })) => EnvReset::Done,
            Ok(Some(Recreation {
                created: Err(error),
                ..
            })) => EnvReset::Failed(format!(
                "The workspace was deleted, but creating a new one failed: {error}. Ask the agent \
                 to create one."
            )),
            Err(error) => EnvReset::Failed(format!("The workspace was not reset: {error}")),
        }
    }
}

/// [`EnvResets`] for a core with no workspaces: every conversation has none.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEnvResets;

#[async_trait]
impl EnvResets for NoEnvResets {
    async fn reset(&self, _: &SessionKey, _: &UserId) -> EnvReset {
        EnvReset::NoWorkspace
    }
}

/// The identity links, as the inbound pipeline sees them: what to do with a `/link` message. The
/// daemon's is [`Links`](crate::links::Links); [`NoLinks`] links nothing.
#[async_trait]
pub trait Linker: Send + Sync {
    /// Handles `request`, which arrived at `now`: links the sender's identity if its code is right
    /// and counts a wrong one. Returns the answer to send to the sender, or `None` to send
    /// nothing (a sender that is locked out). Called once per event, and before the event is acked,
    /// so an `Err` (the database failed) leaves it for the channel to resend.
    async fn link(
        &self,
        request: &LinkRequest,
        now: Timestamp,
    ) -> Result<Option<String>, doozers_store::Error>;
}

/// [`Linker`] for a core with no users to link to: every `/link` is refused.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoLinks;

#[async_trait]
impl Linker for NoLinks {
    async fn link(
        &self,
        _: &LinkRequest,
        _: Timestamp,
    ) -> Result<Option<String>, doozers_store::Error> {
        Ok(Some("Linking an identity isn't available.".to_owned()))
    }
}

/// The per-agent settings the session code uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentPolicy {
    /// What happens to the requester's new messages while a turn runs.
    pub busy_mode: BusyMode,
    /// End a session that has been quiet this long when the next message arrives.
    pub idle_reset: Option<Duration>,
    /// The user the agent belongs to, who is the only one who uses it; `None` for a global agent.
    pub owner: Option<UserId>,
    /// Whether an admin disabled the agent: the router drops what is meant for it.
    pub disabled: bool,
}

impl AgentPolicy {
    /// The policy `agent.toml` sets.
    pub fn of(agent: &AgentConfig) -> Self {
        Self {
            busy_mode: agent.busy_mode,
            idle_reset: agent.idle_reset,
            owner: agent.owner.clone(),
            disabled: agent.disabled,
        }
    }

    /// Whether `user` may use the agent: see [`AgentConfig::usable_by`].
    pub fn usable_by(&self, user: &UserId) -> bool {
        self.owner.as_ref().is_none_or(|owner| owner == user)
    }
}

/// Where the session manager looks up each agent's [`AgentPolicy`] when it needs it, so agents
/// added while the core runs get theirs.
pub trait AgentPolicies: Send + Sync {
    /// `agent`'s policy, or `None` if no such agent is configured now.
    fn policy(&self, agent: &AgentId) -> Option<AgentPolicy>;
}

/// The daemon's: every agent in the running configuration.
impl AgentPolicies for LiveConfig {
    fn policy(&self, agent: &AgentId) -> Option<AgentPolicy> {
        self.get().agents.get(agent).map(AgentPolicy::of)
    }
}

/// A fixed set, for tests.
impl AgentPolicies for HashMap<AgentId, AgentPolicy> {
    fn policy(&self, agent: &AgentId) -> Option<AgentPolicy> {
        self.get(agent).cloned()
    }
}

/// What [`Sessions::start`] needs.
pub struct SessionsOptions {
    /// The database.
    pub store: Store,
    /// Classifies inbound messages.
    pub router: Router,
    /// Per-agent settings. An agent missing there (a session left over from an agent that was
    /// removed from the configuration) gets the defaults.
    pub agents: Arc<dyn AgentPolicies>,
    /// Where replies and restart notices are sent.
    pub channels: Arc<dyn ChannelLookup>,
    /// Runs turns: the agent loop.
    pub runner: Arc<dyn TurnRunner>,
    /// Pending approvals and where replies go.
    pub approvals: Arc<dyn Approvals>,
    /// What `/env reset` does.
    pub env_resets: Arc<dyn EnvResets>,
    /// What `/link` does.
    pub links: Arc<dyn Linker>,
    /// The time source.
    pub clock: Arc<dyn Clock>,
}

impl fmt::Debug for SessionsOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionsOptions")
            .field("store", &self.store)
            .field("router", &self.router)
            .finish_non_exhaustive()
    }
}

/// The session manager: channel event pumps, the per-session turn queue, `/new` and `/stop`,
/// startup recovery, dedupe-key pruning, and the latest status of each channel. Cheap to clone.
#[derive(Clone)]
pub struct Sessions {
    inner: Arc<Inner>,
}

impl fmt::Debug for Sessions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sessions")
            .field("live", &lock(&self.inner.live).len())
            .field(
                "channels",
                &lock(&self.inner.pumps).keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl Sessions {
    /// Runs startup recovery (PLAN section 6.3), resumes every session with queued inbox rows,
    /// and starts pruning dedupe keys. Attach channels afterwards with
    /// [`attach_channel`](Self::attach_channel). Everything stops when `shutdown` is cancelled:
    /// running turns are cancelled and their inbox rows stay `started`, so the next start
    /// reports them as interrupted.
    ///
    /// # Errors
    ///
    /// A database error during recovery.
    pub async fn start(
        options: SessionsOptions,
        shutdown: CancellationToken,
    ) -> Result<Self, doozers_store::Error> {
        let inner = Arc::new(Inner {
            store: options.store,
            router: options.router,
            agents: options.agents,
            channels: options.channels,
            runner: options.runner,
            approvals: options.approvals,
            env_resets: options.env_resets,
            links: options.links,
            clock: options.clock,
            shutdown,
            live: Mutex::default(),
            notices: Mutex::default(),
            pumps: Mutex::default(),
            statuses: Mutex::default(),
            retired: Notify::new(),
            tasks: TaskTracker::new(),
        });
        recovery::recover(&inner).await?;
        recovery::resume(&inner).await?;
        inner.tasks.spawn(recovery::prune_loop(inner.clone()));
        Ok(Self { inner })
    }

    /// Starts consuming `channel`'s events as instance `instance` of component `component`
    /// (the namespace check in [`Router::classify`] needs it), and sends the restart notices
    /// recovery couldn't deliver to that instance. Attaching an instance again (a restarted
    /// plugin) stops the earlier stream after its current event. The stream is reopened with
    /// backoff whenever it fails or ends; resending unacked events is the channel's job (PLAN
    /// section 8.5).
    pub fn attach_channel(
        &self,
        instance: InstanceName,
        component: String,
        channel: Arc<dyn Channel>,
    ) {
        let stop = self.inner.shutdown.child_token();
        let finished = CancellationToken::new();
        let pump = Pump {
            stop: stop.clone(),
            finished: finished.clone(),
        };
        if let Some(old) = lock(&self.inner.pumps).insert(instance.clone(), pump) {
            old.stop.cancel();
        }
        recovery::send_pending_notices(&self.inner, instance.as_str(), channel.clone());
        let (inner, pump) = (self.inner.clone(), stop);
        self.inner.tasks.spawn(async move {
            inbound::pump(inner, instance, component, channel, pump).await;
            finished.cancel();
        });
    }

    /// Stops consuming the events of the channel instance `instance` and forgets its status: the
    /// instance was removed, renamed, or disabled, or its plugin is about to be closed and opened
    /// again with other settings. Returns once the pump has stopped, which is after the event it
    /// was handling, so nothing is left stored and unacked by a pump that is still running when
    /// the plugin goes away; a pump that doesn't stop within [`DETACH_TIMEOUT`] is left to stop by
    /// itself (its channel call is hung). Does nothing for an instance that isn't attached.
    pub async fn detach_channel(&self, instance: &str) {
        let pump = {
            let mut pumps = lock(&self.inner.pumps);
            let key = pumps.keys().find(|name| name.as_str() == instance).cloned();
            key.and_then(|key| pumps.remove(&key))
        };
        lock(&self.inner.statuses).retain(|name, _| name.as_str() != instance);
        let Some(pump) = pump else {
            return;
        };
        pump.stop.cancel();
        let finished = tokio::time::timeout(DETACH_TIMEOUT, pump.finished.cancelled()).await;
        if finished.is_err() {
            tracing::warn!(
                instance,
                "a channel's event pump didn't stop within {DETACH_TIMEOUT:?}"
            );
        }
    }

    /// The latest status event of channel instance `instance`, if it sent one since startup.
    pub fn channel_status(&self, instance: &str) -> Option<ChannelStatusRecord> {
        lock(&self.inner.statuses).get(instance).cloned()
    }

    /// The latest status event of every channel that sent one since startup.
    pub fn channel_statuses(&self) -> BTreeMap<InstanceName, ChannelStatusRecord> {
        lock(&self.inner.statuses).clone()
    }

    /// `/stop`: cancels the turn running for `key`, in its open session or one `/new` or an idle
    /// reset ended while the turn ran. Returns whether a turn was running.
    pub fn stop(&self, key: &SessionKey) -> bool {
        self.inner.stop(key)
    }

    /// Whether a turn is running in `session`.
    pub fn is_running(&self, session: SessionId) -> bool {
        lock(&self.inner.live)
            .get(&session)
            .is_some_and(|live| live.turn.is_some())
    }

    /// Waits until no turn runs in `session` and the rows queued in it before now have had
    /// their turns, then holds it ([`SessionHold`]): rows queued later wait until the hold is
    /// dropped. The scheduler runs a `dm` job's turn this way, as its own turn in the DM
    /// session, and appends a job's reply to a DM (PLAN section 6.11). `None` at shutdown, or if
    /// the session can't be loaded.
    pub async fn hold(&self, session: SessionId) -> Option<SessionHold> {
        let (handoff, handed) = oneshot::channel();
        let waiter = HoldWaiter {
            at: self.inner.clock.now(),
            handoff,
        };
        if !self.inner.hold(session, waiter) {
            return None;
        }
        let handoff = handed.await.ok()?;
        Some(SessionHold {
            session: handoff.session,
            cancel: handoff.cancel,
            _release: handoff.release,
        })
    }

    /// Whether some session of `agent` is being worked on: a turn is running in it, someone holds
    /// it, or messages are queued for it. A session whose driver has just started and hasn't
    /// loaded its session yet is looked up in the database. For the web UI, which won't remove an
    /// agent in the middle of its work.
    pub async fn agent_busy(&self, agent: &AgentId) -> bool {
        let live: Vec<(SessionId, Option<AgentId>)> = lock(&self.inner.live)
            .iter()
            .map(|(id, live)| (*id, live.key.as_ref().map(|key| key.agent.clone())))
            .collect();
        for (id, known) in live {
            let owner = match known {
                Some(owner) => Some(owner),
                None => match self.inner.store.session(id).await {
                    Ok(session) => session.map(|session| session.agent),
                    // A session that can't be read can't be worked on either.
                    Err(_) => None,
                },
            };
            if owner.as_ref() == Some(agent) {
                return true;
            }
        }
        false
    }

    /// Whether some session of the conversation `conversation` on channel instance `channel` is
    /// being worked on, with any agent: a turn is running in it, someone holds it (a job's turn
    /// or reply), or messages are queued for it. A session whose driver hasn't loaded it yet is
    /// looked up in the database. For the web UI, which won't archive or delete a chat in the
    /// middle of its work.
    pub async fn conversation_busy(&self, channel: &str, conversation: &ConversationId) -> bool {
        let live: Vec<(SessionId, Option<SessionKey>)> = lock(&self.inner.live)
            .iter()
            .map(|(id, live)| (*id, live.key.clone()))
            .collect();
        for (id, known) in live {
            let key = match known {
                Some(key) => Some(key),
                None => match self.inner.store.session(id).await {
                    Ok(session) => session.and_then(|session| session.key()),
                    // A session that can't be read can't be worked on either.
                    Err(_) => None,
                },
            };
            if key.is_some_and(|key| key.channel == channel && &key.conversation == conversation) {
                return true;
            }
        }
        false
    }

    /// Whether `user` is being worked for: a turn they asked for is running, or a session of
    /// theirs has a turn running, a holder (a job's turn or reply), or messages queued for it. A
    /// session whose driver hasn't loaded it yet is looked up in the database. For the web UI,
    /// which won't forget a user in the middle of their work.
    pub async fn user_busy(&self, user: &UserId) -> bool {
        let live: Vec<(SessionId, bool)> = lock(&self.inner.live)
            .iter()
            .map(|(id, live)| {
                let asked = live
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.requester.as_ref() == Some(user));
                (*id, asked)
            })
            .collect();
        for (id, asked) in live {
            if asked {
                return true;
            }
            // A session that can't be read can't be worked on either.
            if let Ok(Some(session)) = self.inner.store.session(id).await
                && session.user.as_ref() == Some(user)
            {
                return true;
            }
        }
        false
    }

    /// Waits until `session` has no running turn, no hold, and nothing queued (a job's
    /// `idle_only`, PLAN section 6.11), or until shutdown.
    pub async fn wait_idle(&self, session: SessionId) {
        loop {
            let retired = self.inner.retired.notified();
            tokio::pin!(retired);
            retired.as_mut().enable();
            if !self.inner.is_live(session) {
                return;
            }
            tokio::select! {
                () = retired => {}
                () = self.inner.shutdown.cancelled() => return,
            }
        }
    }

    /// The open direct session for `key`, owned by `user`, opened if there is none: the same
    /// session an inbound message from `user` would land in, including ending a session the
    /// agent's `idle_reset` has expired. Where a job finds the DM it runs in or appends its
    /// reply to (PLAN section 6.11).
    ///
    /// A session is never handed to a user it doesn't belong to: if another user holds the
    /// conversation (an IRC nickname's, say), the caller gets an error rather than a turn in the
    /// holder's transcript, workspace, and SSH keys, as the inbound pipeline drops a message that
    /// names it.
    ///
    /// # Errors
    ///
    /// [`doozers_store::Error::Conflict`] if the open session belongs to another user (or to
    /// none); a database error.
    pub async fn open_direct(
        &self,
        key: SessionKey,
        user: UserId,
    ) -> Result<Session, doozers_store::Error> {
        let to = Routed { session: key, user };
        let id = inbound::session_for(&self.inner, &to, self.inner.clock.now()).await?;
        let session = self
            .inner
            .store
            .session(id)
            .await?
            .ok_or_else(|| doozers_store::Error::NotFound(format!("session {id}")))?;
        if session.user.as_ref() != Some(&to.user) {
            return Err(doozers_store::Error::Conflict(format!(
                "the open session {id} of this conversation belongs to another user"
            )));
        }
        Ok(session)
    }

    /// Waits until every task of the session manager has stopped: channel pumps, drivers, turns,
    /// and the prune task. Call it after cancelling the shutdown token; it waits as long as a
    /// runner ignores [`Turn::cancel`].
    pub async fn closed(&self) {
        self.inner.tasks.close();
        self.inner.tasks.wait().await;
    }
}

/// Locks a std mutex, ignoring poisoning: the guarded maps stay consistent across a panic
/// because every update is a single insert or remove.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An attached channel's event pump.
struct Pump {
    /// Cancelled to stop it, which takes effect between events.
    stop: CancellationToken,
    /// Cancelled when the pump has returned.
    finished: CancellationToken,
}

struct Inner {
    store: Store,
    router: Router,
    agents: Arc<dyn AgentPolicies>,
    channels: Arc<dyn ChannelLookup>,
    runner: Arc<dyn TurnRunner>,
    approvals: Arc<dyn Approvals>,
    env_resets: Arc<dyn EnvResets>,
    links: Arc<dyn Linker>,
    clock: Arc<dyn Clock>,
    shutdown: CancellationToken,
    /// Sessions with a driver task: one is running a turn or about to look for queued rows.
    live: Mutex<HashMap<SessionId, Live>>,
    /// Restart notices not delivered yet, by channel instance: sent when it's attached.
    notices: Mutex<HashMap<String, Vec<recovery::Notice>>>,
    /// The pump of each attached channel.
    pumps: Mutex<HashMap<InstanceName, Pump>>,
    statuses: Mutex<BTreeMap<InstanceName, ChannelStatusRecord>>,
    /// Notified whenever a session leaves `live`.
    retired: Notify,
    /// Every task spawned, so shutdown can wait for them.
    tasks: TaskTracker,
}

/// A session with a driver task.
#[derive(Default)]
struct Live {
    /// Set by [`Inner::wake`]; the driver clears it before reading the queue and exits only if
    /// it's still clear when the queue is empty, so no wake is lost.
    dirty: bool,
    /// The session's key (unset for job sessions, and until the driver has loaded the session).
    key: Option<SessionKey>,
    /// The running turn, or the holder's.
    turn: Option<LiveTurn>,
    /// Callers of [`Sessions::hold`] waiting for their turn, oldest first.
    holds: VecDeque<HoldWaiter>,
}

struct LiveTurn {
    cancel: CancellationToken,
    requester: Option<UserId>,
    /// Woken when the requester sends a message during the turn.
    steer: Arc<Notify>,
}

/// A caller waiting in [`Sessions::hold`].
struct HoldWaiter {
    /// When it asked: rows received up to then have their turns first.
    at: Timestamp,
    handoff: oneshot::Sender<Handoff>,
}

/// What the driver gives a holder: the session, the cancel token `/stop` and shutdown cancel,
/// and the sender whose drop gives the session back.
struct Handoff {
    session: Session,
    cancel: CancellationToken,
    release: oneshot::Sender<()>,
}

/// Exclusive use of a session between its turns, from [`Sessions::hold`]: no turn starts in it
/// until this is dropped. Meanwhile [`Sessions::is_running`] is `true` for it, and `/stop` in
/// its conversation and shutdown cancel [`cancel`](Self::cancel); a turn run while holding it
/// must stop when that fires.
pub struct SessionHold {
    session: Session,
    cancel: CancellationToken,
    _release: oneshot::Sender<()>,
}

impl fmt::Debug for SessionHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHold")
            .field("session", &self.session.id)
            .finish_non_exhaustive()
    }
}

impl SessionHold {
    /// The session, as loaded when the hold began.
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Cancelled by `/stop` in the session's conversation and at shutdown.
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }
}

impl Inner {
    fn policy(&self, agent: &AgentId) -> AgentPolicy {
        self.agents.policy(agent).unwrap_or_default()
    }

    /// A row was queued for `session` (by `from`, if known): start a driver unless one is live,
    /// and tell a running turn of its requester's new message.
    fn wake(self: &Arc<Self>, session: SessionId, from: Option<&UserId>) {
        self.enliven(session, |live| {
            if let Some(turn) = &live.turn
                && from.is_some()
                && turn.requester.as_ref() == from
            {
                turn.steer.notify_one();
            }
        });
    }

    /// Queues `waiter` for a hold on `session` and makes sure a driver hands it over. `false` at
    /// shutdown.
    fn hold(self: &Arc<Self>, session: SessionId, waiter: HoldWaiter) -> bool {
        let mut waiter = Some(waiter);
        self.enliven(session, |live| live.holds.extend(waiter.take()));
        waiter.is_none()
    }

    /// Marks `session` dirty and applies `update` to it, starting a driver unless one is live.
    /// Nothing at shutdown.
    fn enliven(self: &Arc<Self>, session: SessionId, update: impl FnOnce(&mut Live)) {
        if self.shutdown.is_cancelled() {
            return;
        }
        match lock(&self.live).entry(session) {
            Entry::Occupied(mut entry) => {
                let live = entry.get_mut();
                live.dirty = true;
                update(live);
            }
            Entry::Vacant(entry) => {
                update(entry.insert(Live {
                    dirty: true,
                    ..Live::default()
                }));
                self.tasks.spawn(driver::drive(self.clone(), session));
            }
        }
    }

    /// Whether `session` has a driver (a running turn, a holder, or queued rows or holders
    /// about to get their turn).
    fn is_live(&self, session: SessionId) -> bool {
        lock(&self.live).contains_key(&session)
    }

    /// The driver of `session` stopped: forgets it (dropping waiting holders, who get `None`)
    /// and wakes [`Sessions::wait_idle`].
    fn retire(&self, session: SessionId) {
        lock(&self.live).remove(&session);
        self.retired.notify_waiters();
    }

    fn stop(&self, key: &SessionKey) -> bool {
        let mut stopped = false;
        for live in lock(&self.live).values() {
            if live.key.as_ref() == Some(key)
                && let Some(turn) = &live.turn
            {
                turn.cancel.cancel();
                stopped = true;
            }
        }
        stopped
    }
}

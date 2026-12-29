//! The session manager against a temporary store, a fake channel, and a fake turn runner. Tokio
//! time is paused: the clock is a fixed base plus Tokio's elapsed time, and waiting for a short
//! sleep means every task has run as far as it can (blocking store calls hold the clock).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use doozers_store::{InboxId, InboxState, NewInboxEvent, SessionId, SessionKind, Store};
use doozers_types::{
    AgentId, Block, ChannelEvent, ChannelInfo, ChannelStatus, ConversationId, ConversationKind,
    ConversationRef, Error, EventId, InboundMessage, Message, MessageId, MessageMeta, NativeId,
    OutboundMessage, OutputMode, Result, Role, SendTarget, Timestamp, UserId,
};
use futures::channel::mpsc as fmpsc;
use futures::stream::{self, BoxStream, StreamExt};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::inbound::Backoff;
use super::*;
use crate::commands::{Answer, ApprovalReply};
use crate::identity;
use crate::routes::{Route, RouteList};
use crate::users::{User, UserList};

const INSTANCE: &str = "fake";
const OWNER: &str = "owner";
/// Long enough that only a hang reaches it (paused time jumps straight there).
const WAIT: Duration = Duration::from_secs(3600);

fn base() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
}

/// [`base`] plus the Tokio time elapsed since the test started.
struct TestClock {
    start: Instant,
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        base().checked_add(self.start.elapsed()).unwrap()
    }
}

fn agent() -> AgentId {
    AgentId::new("jeeves").unwrap()
}

fn key() -> SessionKey {
    SessionKey {
        agent: agent(),
        channel: INSTANCE.to_owned(),
        conversation: ConversationId::new(OWNER).unwrap(),
    }
}

fn inbound(sender: &str, kind: ConversationKind, text: &str) -> InboundMessage {
    InboundMessage {
        conversation: ConversationRef {
            id: ConversationId::new(sender).unwrap(),
            kind,
            title: None,
        },
        sender: NativeId::new(sender).unwrap(),
        sender_aliases: Vec::new(),
        sender_authenticated: true,
        sender_display_name: None,
        text: text.to_owned(),
        attachments: Vec::new(),
        message_id: None,
        reply_to: None,
        sent_at: None,
    }
}

fn event(id: &str, message: InboundMessage) -> ChannelEvent {
    ChannelEvent::Message {
        id: EventId::new(id).unwrap(),
        message,
    }
}

/// A direct message from the owner.
fn message(id: &str, text: &str) -> ChannelEvent {
    event(id, inbound(OWNER, ConversationKind::Direct, text))
}

/// What the store held when an event was acked.
#[derive(Debug)]
struct Ack {
    event: String,
    /// Event ids of every queued inbox row.
    queued: Vec<String>,
    /// Every open session.
    open: Vec<SessionId>,
}

type EventSender = fmpsc::UnboundedSender<Result<ChannelEvent>>;

/// Each `events()` call takes the next prepared result; with none left, a stream that never
/// yields.
struct FakeChannel {
    info: ChannelInfo,
    store: Store,
    streams: Mutex<VecDeque<Option<fmpsc::UnboundedReceiver<Result<ChannelEvent>>>>>,
    opened: Mutex<Vec<Instant>>,
    acks: mpsc::UnboundedSender<Ack>,
    sent: mpsc::UnboundedSender<OutboundMessage>,
}

impl FakeChannel {
    /// Prepares a stream for the next `events()` call and returns its sender.
    fn push_stream(&self) -> EventSender {
        let (tx, rx) = fmpsc::unbounded();
        self.streams.lock().unwrap().push_back(Some(rx));
        tx
    }

    /// Makes the next `events()` call fail.
    fn push_failure(&self) {
        self.streams.lock().unwrap().push_back(None);
    }
}

#[async_trait]
impl Channel for FakeChannel {
    fn info(&self) -> &ChannelInfo {
        &self.info
    }

    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
        self.opened.lock().unwrap().push(Instant::now());
        let next = self.streams.lock().unwrap().pop_front();
        match next {
            Some(Some(rx)) => Ok(rx.boxed()),
            Some(None) => Err(Error::unavailable("down")),
            None => Ok(stream::pending().boxed()),
        }
    }

    async fn ack(&self, event: &EventId) -> Result<()> {
        let mut queued = Vec::new();
        for session in self.store.inbox_sessions_with_queued().await.unwrap() {
            for row in self.store.inbox_queued(session).await.unwrap() {
                queued.push(row.event_id.to_string());
            }
        }
        let open = self
            .store
            .open_sessions()
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        self.acks
            .send(Ack {
                event: event.to_string(),
                queued,
                open,
            })
            .unwrap();
        Ok(())
    }

    async fn send(&self, msg: OutboundMessage) -> Result<MessageId> {
        self.sent.send(msg).unwrap();
        Ok(MessageId::new("sent").unwrap())
    }
}

/// Only [`INSTANCE`] has a channel, and only if `registered` (a built-in, registered before
/// startup recovery; a plugin channel isn't).
struct Lookup {
    channel: Arc<FakeChannel>,
    registered: bool,
}

impl ChannelLookup for Lookup {
    fn channel(&self, instance: &str) -> Option<Arc<dyn Channel>> {
        (self.registered && instance == INSTANCE).then(|| self.channel.clone() as Arc<dyn Channel>)
    }
}

/// A turn the fake runner started; the test ends it through `done` (or `/stop` does).
struct Started {
    session: SessionId,
    requester: Option<UserId>,
    texts: Vec<String>,
    rows: Vec<InboxId>,
    steering: Steering,
    reply: Option<Reply>,
    done: oneshot::Sender<TurnOutcome>,
}

impl Started {
    fn complete(self) {
        self.done.send(TurnOutcome::Completed).unwrap();
    }
}

struct FakeRunner {
    turns: mpsc::UnboundedSender<Started>,
}

#[async_trait]
impl TurnRunner for FakeRunner {
    async fn run_turn(&self, turn: Turn) -> TurnOutcome {
        let (done, outcome) = oneshot::channel();
        let cancel = turn.cancel.clone();
        self.turns
            .send(Started {
                session: turn.session.id,
                requester: turn.requester,
                texts: turn
                    .messages
                    .iter()
                    .map(|m| m.message.text.clone())
                    .collect(),
                rows: turn.messages.iter().map(|m| m.inbox).collect(),
                steering: turn.steering,
                reply: turn.reply,
                done,
            })
            .unwrap();
        // `biased`: a turn completed just as shutdown starts reports `Completed`.
        tokio::select! {
            biased;
            outcome = outcome => outcome.unwrap_or(TurnOutcome::Completed),
            () = cancel.cancelled() => TurnOutcome::Cancelled,
        }
    }
}

/// Approvals with a switchable "something is pending" and a log of answers.
#[derive(Default)]
struct FakeApprovals {
    pending: AtomicBool,
    answers: Mutex<Vec<ApprovalReply>>,
}

#[async_trait]
impl Approvals for FakeApprovals {
    fn is_pending(&self, _: &Routed, _: Option<&str>) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    async fn answer(&self, _: Routed, reply: ApprovalReply) {
        self.answers.lock().unwrap().push(reply);
    }
}

/// What `/env reset` does: answers with a switchable outcome and logs the conversations it was
/// asked about.
struct FakeEnvResets {
    outcome: Mutex<EnvReset>,
    asked: Mutex<Vec<SessionKey>>,
    /// The users who asked, in the same order.
    askers: Mutex<Vec<UserId>>,
}

impl Default for FakeEnvResets {
    fn default() -> Self {
        Self {
            outcome: Mutex::new(EnvReset::Done),
            asked: Mutex::default(),
            askers: Mutex::default(),
        }
    }
}

#[async_trait]
impl EnvResets for FakeEnvResets {
    async fn reset(&self, key: &SessionKey, user: &UserId) -> EnvReset {
        self.asked.lock().unwrap().push(key.clone());
        self.askers.lock().unwrap().push(user.clone());
        self.outcome.lock().unwrap().clone()
    }
}

/// A store and a channel, before the session manager starts.
struct Setup {
    dir: TempDir,
    store: Store,
    channel: Arc<FakeChannel>,
    clock: Arc<TestClock>,
    policy: AgentPolicy,
    /// The users the router knows: the owner, who has the identity `fake:owner`.
    users: UserList,
    /// What the channel is called to the session manager: `fake`, or a user's `<owner>:fake`.
    instance: InstanceName,
    /// The routes: one catch-all to the agent.
    routes: Vec<Route>,
    /// Whether the channel is registered for recovery (it's attached by `start` either way).
    registered: bool,
    /// Whether the runner holds its turns until it is opened ([`HeldRunner`]).
    hold: bool,
    approvals: Arc<FakeApprovals>,
    env_resets: Arc<FakeEnvResets>,
    acks: mpsc::UnboundedReceiver<Ack>,
    sent: mpsc::UnboundedReceiver<OutboundMessage>,
}

impl Setup {
    async fn new(policy: AgentPolicy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("doozers.db")).await.unwrap();
        let (acks_tx, acks) = mpsc::unbounded_channel();
        let (sent_tx, sent) = mpsc::unbounded_channel();
        let channel = Arc::new(FakeChannel {
            info: ChannelInfo {
                identity_namespace: INSTANCE.to_owned(),
                output: OutputMode::Blocks,
                can_initiate: false,
            },
            store: store.clone(),
            streams: Mutex::default(),
            opened: Mutex::default(),
            acks: acks_tx,
            sent: sent_tx,
        });
        Self {
            dir,
            store,
            channel,
            clock: Arc::new(TestClock {
                start: Instant::now(),
            }),
            policy,
            users: UserList::owner(&[&format!("{INSTANCE}:{OWNER}")], None),
            instance: InstanceName::new(INSTANCE).unwrap(),
            routes: vec![Route {
                channel: None,
                kind: None,
                conversation: None,
                agent: agent(),
            }],
            registered: true,
            hold: false,
            approvals: Arc::default(),
            env_resets: Arc::default(),
            acks,
            sent,
        }
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Starts the session manager and attaches the channel.
    async fn start(self) -> Harness {
        let (turns_tx, turns) = mpsc::unbounded_channel();
        let agents: Arc<dyn AgentPolicies> =
            Arc::new(HashMap::from([(agent(), self.policy.clone())]));
        let router = Router::new(
            self.users.clone(),
            RouteList::new(self.routes.clone()),
            agents.clone(),
        );
        let shutdown = CancellationToken::new();
        let fake = Arc::new(FakeRunner { turns: turns_tx });
        let (runner, gate): (Arc<dyn TurnRunner>, _) = if self.hold {
            let held = Arc::new(HeldRunner::new(fake));
            (held.clone(), Some(held))
        } else {
            (fake, None)
        };
        let sessions = Sessions::start(
            SessionsOptions {
                store: self.store.clone(),
                router,
                agents,
                channels: Arc::new(Lookup {
                    channel: self.channel.clone(),
                    registered: self.registered,
                }),
                runner,
                approvals: self.approvals.clone(),
                env_resets: self.env_resets.clone(),
                links: Arc::new(NoLinks),
                clock: self.clock.clone(),
            },
            shutdown.clone(),
        )
        .await
        .unwrap();
        sessions.attach_channel(
            self.instance.clone(),
            INSTANCE.to_owned(),
            self.channel.clone(),
        );
        Harness {
            setup: self,
            sessions,
            shutdown,
            turns,
            gate,
        }
    }
}

struct Harness {
    setup: Setup,
    sessions: Sessions,
    shutdown: CancellationToken,
    turns: mpsc::UnboundedReceiver<Started>,
    /// The runner's gate, if the setup held its turns.
    gate: Option<Arc<HeldRunner>>,
}

impl Harness {
    /// Started with one live event stream, whose sender is returned.
    async fn new(policy: AgentPolicy) -> (Self, EventSender) {
        let setup = Setup::new(policy).await;
        let events = setup.channel.push_stream();
        (setup.start().await, events)
    }

    fn store(&self) -> &Store {
        &self.setup.store
    }

    async fn ack(&mut self) -> Ack {
        tokio::time::timeout(WAIT, self.setup.acks.recv())
            .await
            .expect("no ack")
            .unwrap()
    }

    async fn turn(&mut self) -> Started {
        tokio::time::timeout(WAIT, self.turns.recv())
            .await
            .expect("no turn started")
            .unwrap()
    }

    /// Lets every task run until all are waiting.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn assert_no_turn(&mut self) {
        self.settle().await;
        if let Ok(turn) = self.turns.try_recv() {
            panic!("unexpected turn: {:?}", turn.texts);
        }
    }

    async fn state(&self, row: InboxId) -> InboxState {
        self.store().inbox_entry(row).await.unwrap().unwrap().state
    }

    /// Whether (`INSTANCE`, `event`) is free as a dedupe key: inserts a `done` row to find out.
    async fn key_is_free(&self, event: &str) -> bool {
        self.store()
            .inbox_insert(done_row(event, self.setup.now()))
            .await
            .unwrap()
            .is_some()
    }
}

fn done_row(event: &str, received_at: Timestamp) -> NewInboxEvent {
    NewInboxEvent {
        instance: INSTANCE.to_owned(),
        event_id: EventId::new(event).unwrap(),
        session: None,
        user: None,
        payload: json!(null),
        state: InboxState::Done,
        received_at,
    }
}

fn queue() -> AgentPolicy {
    AgentPolicy {
        busy_mode: BusyMode::Queue,
        idle_reset: None,
        owner: None,
        disabled: false,
    }
}

fn steer() -> AgentPolicy {
    AgentPolicy {
        busy_mode: BusyMode::Steer,
        idle_reset: None,
        owner: None,
        disabled: false,
    }
}

fn send(events: &EventSender, event: ChannelEvent) {
    events.unbounded_send(Ok(event)).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_message_is_stored_before_its_ack_and_runs_as_a_turn() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "hello"));

    let ack = h.ack().await;
    assert_eq!(ack.event, "e1");
    assert_eq!(ack.queued, ["e1"], "acked before it was stored");
    assert_eq!(ack.open.len(), 1);

    let turn = h.turn().await;
    assert_eq!(turn.texts, ["hello"]);
    assert_eq!(turn.requester, Some(identity::owner()));
    assert_eq!(turn.session, ack.open[0]);
    let session = h.store().session(turn.session).await.unwrap().unwrap();
    assert_eq!(session.key(), Some(key()));
    assert_eq!(session.kind, SessionKind::Direct);
    assert_eq!(session.user, Some(identity::owner()));
    let reply = turn.reply.as_ref().unwrap();
    assert_eq!(
        (reply.instance(), reply.conversation().as_str()),
        (INSTANCE, OWNER)
    );
    let row = turn.rows[0];
    assert_eq!(h.state(row).await, InboxState::Started);
    assert!(h.sessions.is_running(turn.session));

    turn.complete();
    h.settle().await;
    assert_eq!(h.state(row).await, InboxState::Done);
    assert!(!h.sessions.is_running(session.id));
}

#[tokio::test(start_paused = true)]
async fn a_redelivered_message_is_acked_and_ignored() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "hello"));
    h.ack().await;
    let turn = h.turn().await;

    // Again while the turn runs, and again after it ended.
    send(&events, message("e1", "hello"));
    assert_eq!(h.ack().await.event, "e1");
    turn.complete();
    h.settle().await;
    send(&events, message("e1", "hello"));
    let ack = h.ack().await;
    assert_eq!(ack.event, "e1");
    assert!(ack.queued.is_empty());
    h.assert_no_turn().await;
}

#[tokio::test(start_paused = true)]
async fn dropped_messages_are_acked_and_not_stored() {
    let (mut h, events) = Harness::new(queue()).await;
    let mut unauthenticated = inbound(OWNER, ConversationKind::Direct, "hi");
    unauthenticated.sender_authenticated = false;
    let drops = [
        event("g1", inbound(OWNER, ConversationKind::Group, "hi all")),
        event("u1", inbound("stranger", ConversationKind::Direct, "hi")),
        event("a1", unauthenticated),
    ];
    for drop in drops {
        send(&events, drop);
        let ack = h.ack().await;
        assert!(ack.queued.is_empty() && ack.open.is_empty(), "{ack:?}");
    }
    h.assert_no_turn().await;
    for id in ["g1", "u1", "a1"] {
        assert!(h.key_is_free(id).await, "{id} was stored");
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_is_busy_while_a_turn_runs_or_messages_are_queued_for_it() {
    let (mut h, events) = Harness::new(queue()).await;
    let other = AgentId::new("bunter").unwrap();
    assert!(!h.sessions.agent_busy(&agent()).await);

    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    assert!(h.sessions.agent_busy(&agent()).await);
    assert!(
        !h.sessions.agent_busy(&other).await,
        "another agent's work isn't this one's"
    );

    // Still busy while a message waits behind the running turn, and until it has had its turn.
    send(&events, message("e2", "two"));
    h.ack().await;
    turn.complete();
    let second = h.turn().await;
    assert!(h.sessions.agent_busy(&agent()).await);
    second.complete();
    h.settle().await;
    assert!(!h.sessions.agent_busy(&agent()).await);
}

#[tokio::test(start_paused = true)]
async fn a_conversation_is_busy_while_a_turn_runs_in_it() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    let key = h
        .store()
        .session(turn.session)
        .await
        .unwrap()
        .unwrap()
        .key()
        .unwrap();
    let elsewhere = ConversationId::new("elsewhere").unwrap();
    assert!(
        h.sessions
            .conversation_busy(&key.channel, &key.conversation)
            .await
    );
    assert!(
        !h.sessions
            .conversation_busy("nowhere", &key.conversation)
            .await
    );
    assert!(!h.sessions.conversation_busy(&key.channel, &elsewhere).await);

    turn.complete();
    h.settle().await;
    assert!(
        !h.sessions
            .conversation_busy(&key.channel, &key.conversation)
            .await
    );
}

#[tokio::test(start_paused = true)]
async fn a_user_is_busy_while_a_turn_runs_in_a_session_of_theirs() {
    let (mut h, events) = Harness::new(queue()).await;
    let owner = UserId::new(OWNER).unwrap();
    let someone = UserId::new("someone").unwrap();
    assert!(!h.sessions.user_busy(&owner).await);

    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    assert!(h.sessions.user_busy(&owner).await);
    assert!(!h.sessions.user_busy(&someone).await);

    turn.complete();
    h.settle().await;
    assert!(!h.sessions.user_busy(&owner).await);
}

#[tokio::test(start_paused = true)]
async fn one_turn_at_a_time_and_the_queue_runs_next_as_one_batch() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let first = h.turn().await;

    send(&events, message("e2", "two"));
    send(&events, message("e3", "three"));
    assert_eq!(h.ack().await.queued, ["e2"]);
    assert_eq!(h.ack().await.queued, ["e2", "e3"]);
    h.assert_no_turn().await;
    // Queue mode still wakes the running turn (it may be waiting on an approval); this one
    // doesn't take them, so they run next.
    tokio::time::timeout(WAIT, first.steering.changed())
        .await
        .expect("steering not woken");

    let session = first.session;
    first.complete();
    let second = h.turn().await;
    assert_eq!(second.texts, ["two", "three"]);
    assert_eq!(second.session, session);
    second.complete();
    h.assert_no_turn().await;
}

#[tokio::test(start_paused = true)]
async fn other_senders_wait_for_their_own_turn() {
    // v1 routes only the owner, so the rows of a second person are inserted directly.
    let setup = Setup::new(queue()).await;
    let now = setup.now();
    let (session, _) = setup
        .store
        .open_session(key(), SessionKind::Direct, Some(identity::owner()), now)
        .await
        .unwrap();
    for (id, user, text) in [
        ("e1", "ann", "a1"),
        ("e2", "bob", "b1"),
        ("e3", "ann", "a2"),
    ] {
        setup
            .store
            .inbox_insert(NewInboxEvent {
                instance: INSTANCE.to_owned(),
                event_id: EventId::new(id).unwrap(),
                session: Some(session.id),
                user: Some(UserId::new(user).unwrap()),
                payload: serde_json::to_value(message(id, text)).unwrap(),
                state: InboxState::Queued,
                received_at: now,
            })
            .await
            .unwrap();
    }
    let mut h = setup.start().await;

    let first = h.turn().await;
    assert_eq!(first.requester, Some(UserId::new("ann").unwrap()));
    assert_eq!(first.texts, ["a1", "a2"]);
    h.assert_no_turn().await;
    first.complete();
    let second = h.turn().await;
    assert_eq!(second.requester, Some(UserId::new("bob").unwrap()));
    assert_eq!(second.texts, ["b1"]);
    second.complete();
    h.assert_no_turn().await;
}

#[tokio::test(start_paused = true)]
async fn steering_hands_the_requesters_new_messages_to_the_running_turn() {
    let (mut h, events) = Harness::new(steer()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let first = h.turn().await;
    assert!(first.steering.take().await.unwrap().is_empty());

    send(&events, message("e2", "two"));
    h.ack().await;
    tokio::time::timeout(WAIT, first.steering.changed())
        .await
        .expect("steering not woken");
    let taken = first.steering.take().await.unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].message.text, "two");
    assert_eq!(h.state(taken[0].inbox).await, InboxState::Started);

    // Not taken: it starts the next turn.
    send(&events, message("e3", "three"));
    h.ack().await;
    h.assert_no_turn().await;
    let steering = first.steering;
    first.done.send(TurnOutcome::Completed).unwrap();
    let second = h.turn().await;
    assert_eq!(second.texts, ["three"]);
    assert_eq!(h.state(taken[0].inbox).await, InboxState::Done);
    // A finished turn's steering takes nothing.
    send(&events, message("e4", "four"));
    h.ack().await;
    assert!(steering.take().await.unwrap().is_empty());
    second.complete();
    assert_eq!(h.turn().await.texts, ["four"]);
}

#[tokio::test(start_paused = true)]
async fn new_ends_the_session_once_after_its_ack() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let first = h.turn().await;
    let old = first.session;
    first.complete();

    send(&events, message("n1", "/new"));
    let ack = h.ack().await;
    assert_eq!(ack.open, [old], "acted before the ack");
    h.settle().await;
    let ended = h.store().session(old).await.unwrap().unwrap();
    assert!(ended.ended_at.is_some());
    assert!(!h.key_is_free("n1").await, "/new left no dedupe key");

    send(&events, message("e2", "two"));
    h.ack().await;
    let second = h.turn().await;
    let new = second.session;
    assert_ne!(new, old);
    second.complete();

    // A redelivered `/new` doesn't end the new session.
    send(&events, message("n1", "/new"));
    h.ack().await;
    h.settle().await;
    let open = h.store().find_open_session(key()).await.unwrap().unwrap();
    assert_eq!(open.id, new);
    h.assert_no_turn().await;
}

impl Harness {
    /// The next message the manager sent through the channel.
    async fn sent(&mut self) -> OutboundMessage {
        tokio::time::timeout(WAIT, self.setup.sent.recv())
            .await
            .expect("nothing sent")
            .unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn env_reset_resets_the_workspace_tells_the_user_and_acts_once() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("r1", "/env reset"));
    h.ack().await;
    let reply = h.sent().await;
    assert_eq!(
        reply.target,
        SendTarget::Conversation(ConversationId::new(OWNER).unwrap())
    );
    assert!(
        reply.markdown.contains("new, empty one"),
        "{}",
        reply.markdown
    );
    assert_eq!(*h.setup.env_resets.asked.lock().unwrap(), [key()]);
    // The reset is for the user who sent it.
    assert_eq!(
        *h.setup.env_resets.askers.lock().unwrap(),
        [identity::owner()]
    );
    // A command is no message: no session, no turn, and the event is a dedupe key.
    h.assert_no_turn().await;
    assert!(h.store().find_open_session(key()).await.unwrap().is_none());
    assert!(!h.key_is_free("r1").await);

    // A redelivered command doesn't reset again.
    send(&events, message("r1", "/env reset"));
    h.ack().await;
    h.settle().await;
    assert_eq!(h.setup.env_resets.asked.lock().unwrap().len(), 1);
    assert!(h.setup.sent.try_recv().is_err());

    // The words are case-insensitive, and `/env reset` with more text is a message.
    send(&events, message("r2", " /ENV Reset "));
    h.ack().await;
    h.sent().await;
    assert_eq!(h.setup.env_resets.asked.lock().unwrap().len(), 2);
    send(&events, message("m1", "/env reset please"));
    h.ack().await;
    assert_eq!(h.turn().await.texts, ["/env reset please"]);
    assert_eq!(h.setup.env_resets.asked.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn env_reset_says_when_there_is_no_workspace_or_it_failed() {
    let (mut h, events) = Harness::new(queue()).await;
    *h.setup.env_resets.outcome.lock().unwrap() = EnvReset::NoWorkspace;
    send(&events, message("r1", "/env reset"));
    h.ack().await;
    assert_eq!(
        h.sent().await.markdown,
        "This conversation has no workspace."
    );

    *h.setup.env_resets.outcome.lock().unwrap() =
        EnvReset::Failed("The workspace was not reset: the engine is down".to_owned());
    send(&events, message("r2", "/env reset"));
    h.ack().await;
    assert_eq!(
        h.sent().await.markdown,
        "The workspace was not reset: the engine is down"
    );
}

#[tokio::test(start_paused = true)]
async fn env_reset_leaves_the_running_turn_and_new_leaves_the_workspace() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    send(&events, message("r1", "/env reset"));
    h.ack().await;
    h.sent().await;
    assert!(!turn.done.is_closed(), "the turn was cancelled");
    turn.complete();

    // `/new` ends the session and leaves the workspace alone.
    send(&events, message("n1", "/new"));
    h.ack().await;
    h.settle().await;
    assert_eq!(h.setup.env_resets.asked.lock().unwrap().len(), 1);
    assert!(h.setup.sent.try_recv().is_err(), "/new says nothing");
}

#[tokio::test(start_paused = true)]
async fn stop_cancels_the_running_turn() {
    let (mut h, events) = Harness::new(queue()).await;
    // Nothing running: acked, nothing happens.
    send(&events, message("s0", "/stop"));
    h.ack().await;
    h.assert_no_turn().await;

    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    send(&events, message("s1", "/stop"));
    h.ack().await;
    h.settle().await;
    assert!(turn.done.is_closed(), "the runner is still waiting");
    assert_eq!(h.state(turn.rows[0]).await, InboxState::Done);
    assert!(!h.sessions.stop(&key()));
}

#[tokio::test(start_paused = true)]
async fn approval_replies_go_to_the_hook_once() {
    let (mut h, events) = Harness::new(queue()).await;
    h.setup.approvals.pending.store(true, Ordering::SeqCst);
    send(&events, message("y1", "yes 4821"));
    h.ack().await;
    send(&events, message("y1", "yes 4821"));
    h.ack().await;
    h.settle().await;
    let answers = h.setup.approvals.answers.lock().unwrap().clone();
    assert_eq!(
        answers,
        [ApprovalReply {
            answer: Answer::Yes,
            code: Some("4821".to_owned()),
        }]
    );
    h.assert_no_turn().await;

    // Nothing pending: an ordinary message.
    h.setup.approvals.pending.store(false, Ordering::SeqCst);
    send(&events, message("y2", "yes"));
    h.ack().await;
    assert_eq!(h.turn().await.texts, ["yes"]);
}

#[tokio::test(start_paused = true)]
async fn idle_reset_ends_a_quiet_session_at_the_boundary() {
    let idle = Duration::from_secs(3600);
    let (mut h, events) = Harness::new(AgentPolicy {
        busy_mode: BusyMode::Queue,
        idle_reset: Some(idle),
        owner: None,
        disabled: false,
    })
    .await;
    let user_message = |at| Message {
        role: Role::User,
        content: vec![Block::text("hi")],
        meta: MessageMeta::new(at),
    };

    send(&events, message("e1", "one"));
    h.ack().await;
    let first = h.turn().await;
    let session = first.session;
    let last = h.setup.now();
    h.store()
        .append_messages(session, vec![user_message(last)])
        .await
        .unwrap();
    first.complete();
    h.settle().await;

    // Quiet for a second less than `idle_reset`: the same session.
    let target = last.checked_add(idle - Duration::from_secs(1)).unwrap();
    tokio::time::advance(target.duration_since(h.setup.now()).unsigned_abs()).await;
    send(&events, message("e2", "two"));
    h.ack().await;
    let second = h.turn().await;
    assert_eq!(second.session, session);

    // Quiet for longer than `idle_reset` while that turn runs: still the same session.
    tokio::time::advance(idle * 2).await;
    send(&events, message("e3", "three"));
    h.ack().await;
    second.complete();
    let third = h.turn().await;
    assert_eq!(third.session, session);
    let last = h.setup.now();
    h.store()
        .append_messages(session, vec![user_message(last)])
        .await
        .unwrap();
    third.complete();
    h.settle().await;

    // Quiet for exactly `idle_reset`: a fresh session.
    let target = last.checked_add(idle).unwrap();
    tokio::time::advance(target.duration_since(h.setup.now()).unsigned_abs()).await;
    send(&events, message("e4", "four"));
    h.ack().await;
    let fourth = h.turn().await;
    assert_ne!(fourth.session, session);
    let old = h.store().session(session).await.unwrap().unwrap();
    assert!(old.ended_at.is_some());
}

/// Asks for a hold on `session` in a task; the receiver yields it once granted.
fn ask_hold(h: &Harness, session: SessionId) -> oneshot::Receiver<Option<SessionHold>> {
    let (tx, rx) = oneshot::channel();
    let sessions = h.sessions.clone();
    tokio::spawn(async move {
        let _ = tx.send(sessions.hold(session).await);
    });
    rx
}

#[test]
fn holder_order_rows_received_up_to_the_hold_go_first() {
    let at = |s| base().checked_add(Duration::from_secs(s)).unwrap();
    assert!(!driver::holder_first(Some(at(1)), None));
    assert!(driver::holder_first(None, Some(at(1))));
    assert!(driver::holder_first(Some(at(2)), Some(at(1))));
    assert!(!driver::holder_first(Some(at(1)), Some(at(1))));
    assert!(!driver::holder_first(Some(at(1)), Some(at(2))));
}

#[tokio::test(start_paused = true)]
async fn a_hold_waits_its_turn_and_holds_back_later_rows() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let first = h.turn().await;
    let session = first.session;
    // Queued before the hold: it runs first.
    send(&events, message("e2", "two"));
    h.ack().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    let mut held = ask_hold(&h, session);
    h.settle().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    // Queued after the hold asked: it waits for the hold.
    send(&events, message("e3", "three"));
    h.ack().await;
    h.settle().await;
    assert!(held.try_recv().is_err(), "held while a turn runs");

    first.complete();
    let second = h.turn().await;
    assert_eq!(second.texts, ["two"]);
    h.settle().await;
    assert!(held.try_recv().is_err(), "held before an earlier row ran");
    second.complete();

    let hold = tokio::time::timeout(WAIT, held)
        .await
        .expect("no hold")
        .unwrap()
        .expect("hold refused");
    assert_eq!(hold.session().id, session);
    assert_eq!(hold.session().key(), Some(key()));
    assert!(h.sessions.is_running(session));
    h.assert_no_turn().await;

    // `/stop` in the conversation cancels the holder's work, not the hold.
    send(&events, message("s1", "/stop"));
    h.ack().await;
    h.settle().await;
    assert!(hold.cancel().is_cancelled());
    h.assert_no_turn().await;

    drop(hold);
    let third = h.turn().await;
    assert_eq!(third.texts, ["three"]);
    third.complete();
    h.settle().await;
    assert!(!h.sessions.is_running(session));
}

#[tokio::test(start_paused = true)]
async fn an_idle_session_is_held_at_once_and_wait_idle_waits_for_quiet() {
    let (mut h, events) = Harness::new(queue()).await;
    let now = h.setup.now();
    let (session, _) = h
        .store()
        .open_session(key(), SessionKind::Direct, Some(identity::owner()), now)
        .await
        .unwrap();
    // Nothing running: wait_idle returns, and the hold comes at once.
    tokio::time::timeout(WAIT, h.sessions.wait_idle(session.id))
        .await
        .expect("waited on an idle session");
    let hold = tokio::time::timeout(WAIT, h.sessions.hold(session.id))
        .await
        .expect("no hold")
        .expect("hold refused");

    // Held, then a message waits behind the hold: not idle until both are done.
    send(&events, message("e1", "one"));
    h.ack().await;
    let sessions = h.sessions.clone();
    let mut idle = tokio::spawn(async move { sessions.wait_idle(session.id).await });
    h.settle().await;
    assert!(!idle.is_finished());
    drop(hold);
    let turn = h.turn().await;
    h.settle().await;
    assert!(!idle.is_finished(), "idle while a turn runs");
    turn.complete();
    tokio::time::timeout(WAIT, &mut idle)
        .await
        .expect("still waiting after the session went quiet")
        .unwrap();

    // A hold for a session that doesn't exist is refused.
    assert!(h.sessions.hold(SessionId::new(999)).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn holds_are_refused_at_shutdown_and_waiting_holders_get_none() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    let session = turn.session;
    let held = ask_hold(&h, session);
    h.settle().await;
    h.shutdown.cancel();
    let waited = tokio::time::timeout(WAIT, held).await.expect("no answer");
    assert!(waited.unwrap().is_none());
    assert!(h.sessions.hold(session).await.is_none());
    // wait_idle returns at shutdown.
    tokio::time::timeout(WAIT, h.sessions.wait_idle(session))
        .await
        .expect("wait_idle hung at shutdown");
}

#[tokio::test(start_paused = true)]
async fn open_direct_opens_the_dm_like_an_inbound_message() {
    let idle = Duration::from_secs(3600);
    let (mut h, events) = Harness::new(AgentPolicy {
        busy_mode: BusyMode::Queue,
        idle_reset: Some(idle),
        owner: None,
        disabled: false,
    })
    .await;
    let opened = h
        .sessions
        .open_direct(key(), identity::owner())
        .await
        .unwrap();
    assert_eq!(opened.key(), Some(key()));
    assert_eq!(opened.kind, SessionKind::Direct);
    assert_eq!(opened.user, Some(identity::owner()));
    // The owner's next message lands in it.
    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    assert_eq!(turn.session, opened.id);
    turn.complete();
    h.settle().await;
    let again = h
        .sessions
        .open_direct(key(), identity::owner())
        .await
        .unwrap();
    assert_eq!(again.id, opened.id);

    // Quiet for `idle_reset`: a fresh session, the old one ended.
    tokio::time::advance(idle).await;
    let fresh = h
        .sessions
        .open_direct(key(), identity::owner())
        .await
        .unwrap();
    assert_ne!(fresh.id, opened.id);
    let old = h.store().session(opened.id).await.unwrap().unwrap();
    assert!(old.ended_at.is_some());
}

#[tokio::test(start_paused = true)]
async fn open_direct_never_hands_a_user_another_users_open_session() {
    let (h, _events) = Harness::new(AgentPolicy::default()).await;
    let alice = UserId::new("alice").unwrap();
    let owners = h
        .sessions
        .open_direct(key(), identity::owner())
        .await
        .unwrap();

    // Alice, say a job of hers, names the owner's conversation id: refused, and nothing changes.
    let err = h
        .sessions
        .open_direct(key(), alice.clone())
        .await
        .unwrap_err();
    assert!(matches!(err, doozers_store::Error::Conflict(_)), "{err}");
    let open = h.store().find_open_session(key()).await.unwrap().unwrap();
    assert_eq!(open.id, owners.id);
    assert_eq!(open.user, Some(identity::owner()));
    assert_eq!(h.store().open_sessions().await.unwrap().len(), 1);

    // Once the owner's session has ended, the conversation is anyone's: Alice gets one of her own.
    h.store()
        .end_session(owners.id, h.setup.now())
        .await
        .unwrap();
    let hers = h.sessions.open_direct(key(), alice.clone()).await.unwrap();
    assert_ne!(hers.id, owners.id);
    assert_eq!(hers.user, Some(alice));
    let err = h
        .sessions
        .open_direct(key(), identity::owner())
        .await
        .unwrap_err();
    assert!(matches!(err, doozers_store::Error::Conflict(_)), "{err}");
}

/// The state a restart leaves behind: a turn on the fake channel was running (two started rows
/// and a tool call without a result) with one more message queued behind it, and a turn on a
/// channel that never comes back was running. Returns the rows: e1, e2, e3 started, e4 queued.
async fn seed_interrupted(setup: &Setup) -> Vec<InboxId> {
    let now = setup.now();
    let store = &setup.store;
    // A turn on the fake channel was running: one started row, a tool call without a result,
    // and one more message queued behind it.
    let (running, _) = store
        .open_session(key(), SessionKind::Direct, Some(identity::owner()), now)
        .await
        .unwrap();
    let tool_use = Message {
        role: Role::Assistant,
        content: vec![Block::ToolUse {
            id: "t1".to_owned(),
            name: "memory".to_owned(),
            input: json!({}),
        }],
        meta: MessageMeta::new(now),
    };
    store
        .append_messages(running.id, vec![tool_use])
        .await
        .unwrap();
    // A turn on a channel that is never attached: logged only.
    let elsewhere = SessionKey {
        channel: "gone".to_owned(),
        ..key()
    };
    let (gone, _) = store
        .open_session(elsewhere, SessionKind::Direct, Some(identity::owner()), now)
        .await
        .unwrap();
    let mut rows = Vec::new();
    for (id, session, text) in [
        ("e1", running.id, "one"),
        ("e2", running.id, "two"),
        ("e3", gone.id, "three"),
        ("e4", running.id, "four"),
    ] {
        let row = store
            .inbox_insert(NewInboxEvent {
                instance: INSTANCE.to_owned(),
                event_id: EventId::new(id).unwrap(),
                session: Some(session),
                user: Some(identity::owner()),
                payload: serde_json::to_value(message(id, text)).unwrap(),
                state: InboxState::Queued,
                received_at: now,
            })
            .await
            .unwrap()
            .unwrap();
        rows.push(row);
    }
    store
        .inbox_start(vec![rows[0], rows[1], rows[2]])
        .await
        .unwrap();
    rows
}

fn assert_notice(notice: &OutboundMessage) {
    assert_eq!(notice.markdown, INTERRUPTED_NOTICE);
    assert_eq!(
        notice.target,
        SendTarget::Conversation(ConversationId::new(OWNER).unwrap())
    );
}

#[tokio::test(start_paused = true)]
async fn startup_recovery_marks_interrupted_turns_and_tells_the_requester() {
    let setup = Setup::new(queue()).await;
    let rows = seed_interrupted(&setup).await;

    let mut h = setup.start().await;
    let notice = h.setup.sent.try_recv().expect("no notice sent");
    assert_notice(&notice);
    h.settle().await;
    assert!(h.setup.sent.try_recv().is_err(), "one notice per session");
    for row in &rows[..3] {
        assert_eq!(h.state(*row).await, InboxState::Unknown);
    }
    let unfilled = h
        .store()
        .fill_all_empty_slots("again", h.setup.now())
        .await
        .unwrap();
    assert!(unfilled.is_empty(), "slots left empty: {unfilled:?}");

    // The queued message resumes; nothing is replayed.
    let turn = h.turn().await;
    assert_eq!(turn.texts, ["four"]);
    turn.complete();
    h.assert_no_turn().await;
}

#[tokio::test(start_paused = true)]
async fn a_held_runner_holds_the_resumed_turn_until_it_is_opened() {
    let mut setup = Setup::new(queue()).await;
    setup.hold = true;
    let rows = seed_interrupted(&setup).await;
    let events = setup.channel.push_stream();

    // The queued message resumes as the sessions start, and waits, still queued. A message that
    // arrives meanwhile joins its turn.
    let mut h = setup.start().await;
    h.assert_no_turn().await;
    assert_eq!(h.state(rows[3]).await, InboxState::Queued);
    send(&events, message("e5", "five"));
    h.ack().await;
    h.assert_no_turn().await;
    h.gate.as_ref().expect("held").open();
    let turn = h.turn().await;
    assert_eq!(turn.texts, ["four", "five"]);
    turn.complete();
    h.assert_no_turn().await;
}

#[tokio::test(start_paused = true)]
async fn a_turn_held_at_shutdown_runs_at_the_next_start() {
    let mut setup = Setup::new(queue()).await;
    setup.hold = true;
    let rows = seed_interrupted(&setup).await;

    let mut h = setup.start().await;
    assert_notice(&h.setup.sent.try_recv().expect("no notice sent"));
    h.assert_no_turn().await;
    h.shutdown.cancel();
    tokio::time::timeout(WAIT, h.sessions.closed())
        .await
        .expect("tasks still running after shutdown");
    h.assert_no_turn().await;
    assert_eq!(h.state(rows[3]).await, InboxState::Queued);

    // The next start runs it, and has no interrupted turn to tell anyone about.
    let Harness { mut setup, .. } = h;
    setup.hold = false;
    let mut h = setup.start().await;
    let turn = h.turn().await;
    assert_eq!(turn.texts, ["four"]);
    turn.complete();
    h.assert_no_turn().await;
    assert!(
        h.setup.sent.try_recv().is_err(),
        "a notice for a turn that never ran"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_turns_and_leaves_their_rows_for_recovery() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    h.shutdown.cancel();
    tokio::time::timeout(WAIT, h.sessions.closed())
        .await
        .expect("tasks still running after shutdown");
    assert!(turn.done.is_closed());
    assert_eq!(h.state(turn.rows[0]).await, InboxState::Started);
}

#[tokio::test(start_paused = true)]
async fn a_restart_notice_waits_for_its_channel_to_be_attached() {
    let mut setup = Setup::new(queue()).await;
    setup.registered = false;
    seed_interrupted(&setup).await;

    // `start` attaches the channel after recovery, which sends the kept notice.
    let mut h = setup.start().await;
    h.settle().await;
    let notice = h.setup.sent.try_recv().expect("no notice sent on attach");
    assert_notice(&notice);
    assert!(h.setup.sent.try_recv().is_err(), "one notice per session");

    // Attaching again sends nothing more.
    h.sessions.attach_channel(
        InstanceName::new(INSTANCE).unwrap(),
        INSTANCE.to_owned(),
        h.setup.channel.clone(),
    );
    h.settle().await;
    assert!(h.setup.sent.try_recv().is_err(), "notice sent twice");
    h.turn().await.complete();
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_completes_as_shutdown_starts_is_finished() {
    let (mut h, events) = Harness::new(queue()).await;
    send(&events, message("e1", "one"));
    h.ack().await;
    let turn = h.turn().await;
    let row = turn.rows[0];
    turn.complete();
    h.shutdown.cancel();
    h.settle().await;
    assert_eq!(h.state(row).await, InboxState::Done);
}

#[tokio::test(start_paused = true)]
async fn a_database_failure_leaves_the_event_unacked_and_reopens_the_stream() {
    let setup = Setup::new(queue()).await;
    let first = setup.channel.push_stream();
    let second = setup.channel.push_stream();
    let channel = setup.channel.clone();
    // A second connection makes every inbox insert fail.
    let db = rusqlite::Connection::open(setup.dir.path().join("doozers.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_inbox BEFORE INSERT ON inbox
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .unwrap();
    let start = Instant::now();
    let mut h = setup.start().await;

    send(&first, message("e1", "one"));
    h.settle().await;
    assert!(
        h.setup.acks.try_recv().is_err(),
        "acked an event it didn't store"
    );
    h.assert_no_turn().await;
    assert_eq!(channel.opened.lock().unwrap().len(), 1);
    tokio::time::sleep(Backoff::INITIAL).await;
    let reopened = channel.opened.lock().unwrap()[1];
    assert_eq!(reopened.duration_since(start), Backoff::INITIAL);

    // The channel resends it on the new stream; now it's stored and acked once.
    db.execute_batch("DROP TRIGGER fail_inbox").unwrap();
    send(&second, message("e1", "one"));
    let ack = h.ack().await;
    assert_eq!(
        (ack.event.as_str(), ack.queued.as_slice()),
        ("e1", ["e1".to_owned()].as_slice())
    );
    assert_eq!(h.turn().await.texts, ["one"]);
    h.settle().await;
    assert!(h.setup.acks.try_recv().is_err(), "acked twice");
}

#[tokio::test(start_paused = true)]
async fn dedupe_keys_are_pruned_after_thirty_days() {
    let setup = Setup::new(queue()).await;
    let now = setup.now();
    let day = Duration::from_secs(24 * 3600);
    for (id, age) in [("old", 31), ("recent", 29)] {
        let at = now.checked_sub(day * age).unwrap();
        setup.store.inbox_insert(done_row(id, at)).await.unwrap();
    }
    let h = setup.start().await;
    h.settle().await;
    assert!(h.key_is_free("old").await, "not pruned at startup");
    assert!(!h.key_is_free("recent").await, "pruned too early");

    // Two days later, an hourly prune has removed it.
    tokio::time::advance(day * 2).await;
    h.settle().await;
    assert!(h.key_is_free("recent").await, "not pruned later");
}

#[tokio::test(start_paused = true)]
async fn the_event_stream_is_reopened_with_backoff() {
    let setup = Setup::new(queue()).await;
    setup.channel.push_failure();
    drop(setup.channel.push_stream()); // ends at once, having delivered nothing
    let live = setup.channel.push_stream();
    let channel = setup.channel.clone();
    let start = Instant::now();
    let mut h = setup.start().await;
    let opened_at = |n: usize| {
        let opened = channel.opened.lock().unwrap();
        opened.get(n).map(|at| at.duration_since(start))
    };

    send(&live, message("e1", "one"));
    h.ack().await;
    assert_eq!(opened_at(0), Some(Duration::ZERO));
    assert_eq!(opened_at(1), Some(Duration::from_secs(1)));
    assert_eq!(opened_at(2), Some(Duration::from_secs(3)));

    // A status event is recorded and acked.
    live.unbounded_send(Ok(ChannelEvent::Status {
        id: EventId::new("st1").unwrap(),
        status: ChannelStatus::Connected,
    }))
    .unwrap();
    assert_eq!(h.ack().await.event, "st1");
    let status = h.sessions.channel_status(INSTANCE).unwrap();
    assert_eq!(status.status, ChannelStatus::Connected);
    assert!(h.sessions.channel_statuses().contains_key(INSTANCE));

    // A stream that delivered events resets the backoff; a stream error reopens too.
    let ended = Instant::now();
    live.unbounded_send(Err(Error::unavailable("lost")))
        .unwrap();
    tokio::time::sleep(Duration::from_secs(10)).await;
    let reopened = channel.opened.lock().unwrap()[3];
    assert_eq!(reopened.duration_since(ended), Backoff::INITIAL);
    h.turn().await.complete();
}

/// The owner and a member `mia`, who has the identity `fake:mia`.
fn two_users() -> UserList {
    UserList::new(vec![
        User::admin(OWNER, &[&format!("{INSTANCE}:{OWNER}")]),
        User::member("mia", &[&format!("{INSTANCE}:mia")]),
    ])
}

/// A direct message from `sender` into the conversation `conversation`.
fn message_into(id: &str, sender: &str, conversation: &str, text: &str) -> ChannelEvent {
    let mut message = inbound(sender, ConversationKind::Direct, text);
    message.conversation.id = ConversationId::new(conversation).unwrap();
    event(id, message)
}

#[tokio::test(start_paused = true)]
async fn a_conversation_belongs_to_the_user_who_started_it() {
    let mut setup = Setup::new(queue()).await;
    setup.users = two_users();
    let events = setup.channel.push_stream();
    let mut h = setup.start().await;

    send(&events, message("o1", "owner's message"));
    h.ack().await;
    let first = h.turn().await;
    let owners = first.session;
    assert_eq!(first.requester, Some(identity::owner()));
    first.complete();
    h.settle().await;

    // Mia names the owner's conversation: her message, her `/new`, `/stop`, `/env reset`, and
    // a `yes` that would answer an approval are all dropped (and acked), and nothing of the
    // owner's changes.
    h.setup.approvals.pending.store(true, Ordering::SeqCst);
    let attempts = [
        ("m1", "hello"),
        ("m2", "/new"),
        ("m3", "/stop"),
        ("m4", "/env reset"),
        ("m5", "yes 4821"),
    ];
    for (id, text) in attempts {
        send(&events, message_into(id, "mia", OWNER, text));
        assert_eq!(h.ack().await.event, id);
    }
    h.assert_no_turn().await;
    h.setup.approvals.pending.store(false, Ordering::SeqCst);
    assert!(h.setup.approvals.answers.lock().unwrap().is_empty());
    assert!(h.setup.env_resets.asked.lock().unwrap().is_empty());
    let open = h.store().find_open_session(key()).await.unwrap().unwrap();
    assert_eq!(open.id, owners, "the owner's session is still open");
    assert_eq!(open.user, Some(identity::owner()));
    for (id, _) in attempts {
        assert!(h.key_is_free(id).await, "{id} left a row behind");
    }

    // Each user's own conversation still works.
    send(&events, message("o2", "again"));
    h.ack().await;
    let again = h.turn().await;
    assert_eq!(again.session, owners);
    assert_eq!(again.texts, ["again"]);
    again.complete();
    send(&events, message_into("m6", "mia", "mia", "my own chat"));
    h.ack().await;
    let hers = h.turn().await;
    let mias = hers.session;
    assert_ne!(mias, owners);
    assert_eq!(hers.requester, Some(UserId::new("mia").unwrap()));
    assert_eq!(hers.texts, ["my own chat"]);
    hers.complete();

    // The owner can't act in Mia's conversation either.
    send(&events, message_into("o3", OWNER, "mia", "/new"));
    h.ack().await;
    let mia_key = SessionKey {
        conversation: ConversationId::new("mia").unwrap(),
        ..key()
    };
    let session = h.store().find_open_session(mia_key).await.unwrap().unwrap();
    assert_eq!(session.id, mias);
    assert!(h.key_is_free("o3").await);
}

#[tokio::test(start_paused = true)]
async fn a_conversation_id_passes_to_the_next_user_once_the_session_holding_it_ends() {
    // A direct conversation id can follow whoever holds it, like an IRC nickname: here the owner
    // and Mia both send from the conversation `owner`, one after the other.
    let idle = Duration::from_secs(3600);
    let mut setup = Setup::new(AgentPolicy {
        busy_mode: BusyMode::Queue,
        idle_reset: Some(idle),
        owner: None,
        disabled: false,
    })
    .await;
    setup.users = two_users();
    let events = setup.channel.push_stream();
    let mut h = setup.start().await;
    let mia = || Some(UserId::new("mia").unwrap());

    send(&events, message("o1", "owner's message"));
    h.ack().await;
    let first = h.turn().await;
    let owners = first.session;
    h.store()
        .append_messages(
            owners,
            vec![Message {
                role: Role::User,
                content: vec![Block::text("hi")],
                meta: MessageMeta::new(h.setup.now()),
            }],
        )
        .await
        .unwrap();
    first.complete();
    h.settle().await;

    // While the owner's session is open, Mia's message is dropped.
    send(&events, message_into("m1", "mia", OWNER, "hello"));
    h.ack().await;
    h.assert_no_turn().await;

    // After `/new` the conversation is free: Mia's message starts a session of her own, with her
    // as the requester, and the owner's older messages stay the owner's.
    send(&events, message("o2", "/new"));
    h.ack().await;
    h.settle().await;
    send(&events, message_into("m2", "mia", OWNER, "hello again"));
    h.ack().await;
    let hers = h.turn().await;
    let mias = hers.session;
    assert_ne!(mias, owners);
    assert_eq!(hers.requester, mia());
    assert_eq!(hers.texts, ["hello again"]);
    let session = h.store().session(hers.session).await.unwrap().unwrap();
    assert_eq!(session.user, mia());
    let old = h.store().session(owners).await.unwrap().unwrap();
    assert_eq!(old.user, Some(identity::owner()));
    h.store()
        .append_messages(
            hers.session,
            vec![Message {
                role: Role::User,
                content: vec![Block::text("hello again")],
                meta: MessageMeta::new(h.setup.now()),
            }],
        )
        .await
        .unwrap();
    hers.complete();
    h.settle().await;

    // Now the owner is the one kept out, until Mia's session has been quiet for `idle_reset`.
    send(&events, message("o3", "back again"));
    h.ack().await;
    h.assert_no_turn().await;
    tokio::time::advance(idle).await;
    send(&events, message("o4", "still me"));
    h.ack().await;
    let back = h.turn().await;
    assert_eq!(back.requester, Some(identity::owner()));
    assert_ne!(back.session, mias);
    assert_ne!(back.session, owners);
}

#[tokio::test(start_paused = true)]
async fn queued_messages_of_a_disabled_user_are_dropped_and_never_run() {
    let mut setup = Setup::new(queue()).await;
    let mut users = two_users().get().users().to_vec();
    users[1].state = doozers_store::UserState::Disabled;
    setup.users = UserList::new(users);
    let now = setup.now();
    let (session, _) = setup
        .store
        .open_session(key(), SessionKind::Direct, Some(identity::owner()), now)
        .await
        .unwrap();
    // Messages that were queued before mia was disabled, either side of the owner's.
    let mut rows = Vec::new();
    for (id, sender, text) in [
        ("e1", "mia", "hi"),
        ("e2", OWNER, "owner here"),
        ("e3", "mia", "hi again"),
    ] {
        let row = setup
            .store
            .inbox_insert(NewInboxEvent {
                instance: INSTANCE.to_owned(),
                event_id: EventId::new(id).unwrap(),
                session: Some(session.id),
                user: Some(doozers_types::UserId::new(sender).unwrap()),
                payload: serde_json::to_value(message(id, text)).unwrap(),
                state: InboxState::Queued,
                received_at: now,
            })
            .await
            .unwrap()
            .unwrap();
        rows.push(row);
    }

    // The restart resumes the session: only the owner's message starts a turn.
    let mut h = setup.start().await;
    let turn = h.turn().await;
    assert_eq!(turn.texts, ["owner here"]);
    turn.complete();
    h.assert_no_turn().await;
    for row in &rows {
        assert_eq!(h.state(*row).await, InboxState::Done);
    }
}

/// A user's channel serves its owner alone: the owner's message becomes a turn of the agent on
/// the channel called `<owner>:<name>`, and another user's, or a stranger's, is acked and stored
/// nowhere.
#[tokio::test(start_paused = true)]
async fn a_users_channel_runs_the_owners_messages_and_drops_everyone_elses() {
    let mut setup = Setup::new(queue()).await;
    let alice = UserId::new("alice").unwrap();
    setup
        .store
        .instance_create_owned(
            doozers_types::Kind::Channel,
            &alice,
            INSTANCE,
            "fake",
            &json!({}),
            base(),
        )
        .await
        .unwrap();
    setup.instance = InstanceName::owned(&alice, &InstanceName::new(INSTANCE).unwrap());
    setup.users = UserList::new(vec![
        User::member("alice", &["fake:alice"]),
        User::member("bob", &["fake:bob"]),
    ]);
    // Only the owner's own route serves the channel; the global catch-all never would.
    setup.routes = vec![
        Route {
            channel: Some(setup.instance.clone()),
            kind: None,
            conversation: None,
            agent: agent(),
        },
        Route {
            channel: None,
            kind: None,
            conversation: None,
            agent: AgentId::new("other").unwrap(),
        },
    ];
    let events = setup.channel.push_stream();
    let mut h = setup.start().await;

    send(
        &events,
        event("e1", inbound("alice", ConversationKind::Direct, "hello")),
    );
    let ack = h.ack().await;
    assert_eq!((ack.event.as_str(), ack.queued.len()), ("e1", 1));
    let turn = h.turn().await;
    assert_eq!(turn.texts, ["hello"]);
    assert_eq!(turn.requester, Some(alice.clone()));
    let session = h.store().session(turn.session).await.unwrap().unwrap();
    assert_eq!(
        session.key(),
        Some(SessionKey {
            agent: agent(),
            channel: "alice:fake".to_owned(),
            conversation: ConversationId::new("alice").unwrap(),
        })
    );

    // Another user, and someone who is nobody: acked, never stored, no turn.
    for (id, sender) in [("e2", "bob"), ("e3", "stranger")] {
        send(
            &events,
            event(id, inbound(sender, ConversationKind::Direct, "hi")),
        );
        let ack = h.ack().await;
        assert_eq!(ack.event, id);
        assert_eq!(ack.open.len(), 1, "{ack:?}");
    }
    h.assert_no_turn().await;
    turn.complete();
    h.settle().await;
    h.assert_no_turn().await;
}

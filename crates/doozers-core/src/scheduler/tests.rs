//! The scheduler against a temporary data root and store, the real session manager, a fake
//! runner that answers job turns from a script, and a fake delivery. Tokio time is paused: the
//! clock is a fixed base plus Tokio's elapsed time, so sleeping until a job's time is instant.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use doozers_store::{JobKey, OutboxId, Session, SessionKey, SessionKind, Store};
use doozers_types::{
    AgentId, Block, Channel, ChannelEvent, ChannelInfo, ConversationId, EventId, JobRun, Message,
    MessageId, MessageMeta, OutboundMessage, OutputMode, Role, Timestamp, UserId,
};
use futures::stream::{self, BoxStream, StreamExt};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::approvals::ApprovalTarget;
use crate::commands::NoPendingApprovals;
use crate::config::{Config, InstanceName, LoadOptions};
use crate::identity::owner;
use crate::paths::DataRoot;
use crate::router::Router;
use crate::routes::RouteList;
use crate::sessions::{SessionsOptions, Turn, TurnOutcome};
use crate::workspaces::fake::Fake;
use crate::workspaces::{DeleteReason, WorkspaceOwner, WorkspaceState};

const AGENT: &str = "jeeves";
/// Long enough that only a hang reaches it (paused time jumps straight there).
const WAIT: Duration = Duration::from_secs(400 * 24 * 3600);

/// 07:00 in Los Angeles (PDT), the owner's time zone.
fn base() -> Timestamp {
    "2026-10-22T14:00:00Z".parse().unwrap()
}

fn ts(text: &str) -> Timestamp {
    text.parse().unwrap()
}

struct TestClock {
    start: Instant,
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        base().checked_add(self.start.elapsed()).unwrap()
    }
}

struct FakeChannel {
    info: ChannelInfo,
}

#[async_trait]
impl Channel for FakeChannel {
    fn info(&self) -> &ChannelInfo {
        &self.info
    }

    async fn events(
        &self,
    ) -> doozers_types::Result<BoxStream<'static, doozers_types::Result<ChannelEvent>>> {
        Ok(stream::pending().boxed())
    }

    async fn ack(&self, _event: &EventId) -> doozers_types::Result<()> {
        Ok(())
    }

    async fn send(&self, _msg: OutboundMessage) -> doozers_types::Result<MessageId> {
        panic!("jobs send through the delivery, never into a conversation");
    }
}

/// A job turn the fake runner ran.
#[derive(Debug)]
struct Ran {
    session: Session,
    requester: Option<UserId>,
    prompt: String,
    /// The job marker on the stored prompt message.
    marker: Option<JobRun>,
    model: Option<String>,
    approvals: Option<ApprovalTarget>,
    at: Timestamp,
}

/// Answers each job turn with the next scripted reply (default `Report.`), storing the prompt
/// and the reply as the agent loop would.
struct FakeRunner {
    store: Store,
    clock: Arc<TestClock>,
    replies: Mutex<VecDeque<&'static str>>,
    ran: mpsc::UnboundedSender<Ran>,
    /// The next turn deletes this job (and tells the scheduler) before it answers.
    cancel_own: Mutex<Option<doozers_store::RuntimeJobId>>,
    changes: JobChanges,
    /// While set, a turn waits for it to be notified before it answers.
    gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// While set, a turn creates a workspace for its session in the environment `box`, as a
    /// workspace tool would.
    workspaces: Mutex<Option<Workspaces>>,
    /// While set, the runner isn't ready until it is cancelled.
    ready: Mutex<Option<CancellationToken>>,
}

#[async_trait]
impl TurnRunner for FakeRunner {
    async fn ready(&self) {
        let ready = self.ready.lock().unwrap().clone();
        if let Some(ready) = ready {
            ready.cancelled().await;
        }
    }

    async fn run_turn(&self, turn: Turn) -> TurnOutcome {
        let job = turn.job.expect("only job turns in these tests");
        assert!(turn.reply.is_none());
        assert!(turn.messages.is_empty());
        // Like the model calling `schedule cancel` on its own job mid-turn; a turn that sees
        // its cancel token fire ends `Cancelled`, as the agent loop would.
        let gate = self.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let workspaces = self.workspaces.lock().unwrap().clone();
        if let Some(workspaces) = workspaces {
            workspaces
                .create(
                    &WorkspaceOwner::of_session(&turn.session),
                    "box",
                    json!({}),
                    None,
                )
                .await
                .unwrap();
        }
        let cancel_own = self.cancel_own.lock().unwrap().take();
        if let Some(id) = cancel_own {
            self.store.job_delete(id).await.unwrap();
            self.changes.notify();
            tokio::time::sleep(Duration::from_millis(1)).await;
            if turn.cancel.is_cancelled() {
                return TurnOutcome::Cancelled;
            }
        }
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or("Report.");
        let Block::Text { text: prompt } = &job.prompt.content[0] else {
            panic!("the prompt isn't text");
        };
        self.store
            .append_messages(
                turn.session.id,
                vec![
                    job.prompt.clone(),
                    Message {
                        role: Role::Assistant,
                        content: vec![Block::text(reply)],
                        meta: MessageMeta::new(self.clock.now()),
                    },
                ],
            )
            .await
            .unwrap();
        self.ran
            .send(Ran {
                session: turn.session,
                requester: turn.requester,
                prompt: prompt.clone(),
                marker: job.prompt.meta.job.clone(),
                model: job.model.map(|m| m.to_string()),
                approvals: job.approvals,
                at: self.clock.now(),
            })
            .unwrap();
        TurnOutcome::Completed
    }
}

#[derive(Default)]
struct FakeDelivery {
    queued: Mutex<Vec<(OutboxId, Delivery)>>,
    removed: Mutex<Vec<OutboxId>>,
    sent: tokio::sync::Notify,
}

#[async_trait]
impl JobDelivery for FakeDelivery {
    async fn enqueue(&self, delivery: Delivery) -> Result<OutboxId, String> {
        let mut queued = self.queued.lock().unwrap();
        let id = OutboxId::new(i64::try_from(queued.len()).unwrap() + 1);
        queued.push((id, delivery));
        self.sent.notify_one();
        Ok(id)
    }

    async fn remove(&self, id: OutboxId) {
        self.removed.lock().unwrap().push(id);
    }
}

struct Harness {
    _dir: TempDir,
    store: Store,
    registry: Arc<Registry>,
    clock: Arc<TestClock>,
    sessions: Sessions,
    delivery: Arc<FakeDelivery>,
    changes: JobChanges,
    replies: Arc<FakeRunner>,
    ran: mpsc::UnboundedReceiver<Ran>,
    shutdown: CancellationToken,
    scheduler: Option<Scheduler>,
    workspaces: Workspaces,
    /// The environment `box` is connected to.
    environment: Arc<Fake>,
}

impl Harness {
    /// A data root whose agent has `jobs` (TOML `[[jobs]]` tables), with `files` in its directory.
    async fn new(jobs: &str, files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        let write = |relative: &str, contents: &str| {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        write(
            "doozers.toml",
            "[owner]\nidentities = [\"fake:owner\"]\ntimezone = \"America/Los_Angeles\"\n\
             [provider.anthropic]\n[provider.ollama]\ncomponent = \"openai\"\n[channel.fake]\n\
             [channel.other]\n\
             [environment.box]\ncomponent = \"docker\"\naddress = \"http://127.0.0.1:9000\"\n",
        );
        for (name, contents) in files {
            write(&format!("agents/{AGENT}/{name}"), contents);
        }
        write(
            &format!("agents/{AGENT}/agent.toml"),
            &format!("models = [\"anthropic/test-model\"]\n{jobs}"),
        );
        let config = Config::load_with(
            &root,
            &LoadOptions {
                env: &|_| None,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let config = Arc::new(config);
        let registry = Arc::new(Registry::new(root, config.clone()));
        registry
            .users()
            .set(crate::users::legacy_owner_users(&config));
        registry
            .register_channel(
                &InstanceName::new("fake").unwrap(),
                Arc::new(FakeChannel {
                    info: ChannelInfo {
                        identity_namespace: "fake".to_owned(),
                        output: OutputMode::Blocks,
                        can_initiate: true,
                    },
                }),
            )
            .unwrap();
        let store = Store::open(dir.path().join("doozers.db")).await.unwrap();
        let clock = Arc::new(TestClock {
            start: Instant::now(),
        });
        let ssh_keys =
            crate::ssh::SshKeys::for_tests(store.clone(), dir.path(), clock.clone()).await;
        let workspaces = Workspaces::new(store.clone(), registry.clone(), clock.clone(), ssh_keys);
        let environment = Fake::new(crate::workspaces::fake::TestClock::new());
        registry
            .register_environment(
                &InstanceName::new("box").unwrap(),
                environment.clone(),
                doozers_types::EnvironmentInfo {
                    options_schema: json!({}),
                },
                crate::registry::EnvironmentCapabilities::default(),
            )
            .unwrap();
        let (ran_tx, ran) = mpsc::unbounded_channel();
        let changes = JobChanges::default();
        let runner = Arc::new(FakeRunner {
            store: store.clone(),
            clock: clock.clone(),
            replies: Mutex::default(),
            ran: ran_tx,
            cancel_own: Mutex::default(),
            changes: changes.clone(),
            gate: Mutex::default(),
            workspaces: Mutex::default(),
            ready: Mutex::default(),
        });
        let shutdown = CancellationToken::new();
        let sessions = Sessions::start(
            SessionsOptions {
                store: store.clone(),
                router: Router::new(
                    registry.users(),
                    RouteList::default(),
                    Arc::new(registry.live_config().clone()),
                ),
                agents: Arc::new(registry.live_config().clone()),
                channels: registry.clone(),
                runner: runner.clone(),
                approvals: Arc::new(NoPendingApprovals),
                env_resets: Arc::new(crate::sessions::NoEnvResets),
                links: Arc::new(crate::sessions::NoLinks),
                clock: clock.clone(),
            },
            shutdown.clone(),
        )
        .await
        .unwrap();
        Self {
            _dir: dir,
            store,
            registry,
            clock,
            sessions,
            delivery: Arc::default(),
            changes,
            replies: runner,
            ran,
            shutdown,
            scheduler: None,
            workspaces,
            environment,
        }
    }

    /// Starts the scheduler and lets each job's task read its last run and compute its first
    /// time. Until then a manual advance (which, unlike auto-advance, doesn't wait for the
    /// store's blocking reads) could move the clock past a job's first time before it's computed.
    async fn start(&mut self) {
        self.scheduler = Some(Scheduler::start(
            SchedulerOptions {
                store: self.store.clone(),
                registry: self.registry.clone(),
                sessions: self.sessions.clone(),
                runner: self.replies.clone(),
                delivery: self.delivery.clone(),
                changes: self.changes.clone(),
                workspaces: self.workspaces.clone(),
                clock: self.clock.clone(),
            },
            self.shutdown.clone(),
        ));
        self.settle().await;
    }

    /// Tells the scheduler the runtime jobs changed in the store and lets it apply that: read
    /// them again, stop the tasks of edited, disabled, and deleted jobs, and let each new task
    /// compute its first time. Until then a manual advance (which, unlike auto-advance, doesn't
    /// wait for the store's blocking reads) could pass a time of the old schedule.
    async fn jobs_changed(&self) {
        self.changes.notify();
        self.settle().await;
    }

    fn reply_with(&self, reply: &'static str) {
        self.replies.replies.lock().unwrap().push_back(reply);
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    async fn ran(&mut self) -> Ran {
        tokio::time::timeout(WAIT, self.ran.recv())
            .await
            .expect("no job ran")
            .unwrap()
    }

    /// Lets every task run until all are waiting, without passing a job's time.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn assert_nothing_ran(&mut self) {
        self.settle().await;
        if let Ok(ran) = self.ran.try_recv() {
            panic!("unexpected run: {ran:?}");
        }
    }

    /// Advances to `at` and lets the tasks run.
    async fn advance_to(&self, at: Timestamp) {
        let left = at.duration_since(self.now());
        tokio::time::advance(Duration::try_from(left).unwrap()).await;
        self.settle().await;
    }

    fn deliveries(&self) -> Vec<Delivery> {
        self.delivery
            .queued
            .lock()
            .unwrap()
            .iter()
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// Waits until the delivery has `count` sends queued.
    async fn delivered(&self, count: usize) -> Vec<Delivery> {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.delivery.sent.notified();
                if self.deliveries().len() >= count {
                    return self.deliveries();
                }
                notified.await;
            }
        })
        .await
        .expect("nothing delivered")
    }

    fn key() -> SessionKey {
        SessionKey {
            agent: AgentId::new(AGENT).unwrap(),
            channel: "fake".to_owned(),
            conversation: ConversationId::new("owner").unwrap(),
        }
    }

    /// The owner's DM with `texts` in it, alternating user and assistant.
    async fn dm(&self, texts: &[&str]) -> Session {
        let (session, _) = self
            .store
            .open_session(Self::key(), SessionKind::Direct, Some(owner()), self.now())
            .await
            .unwrap();
        let messages = texts
            .iter()
            .enumerate()
            .map(|(i, text)| Message {
                role: if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                content: vec![Block::text(*text)],
                meta: MessageMeta::new(self.now()),
            })
            .collect();
        self.store
            .append_messages(session.id, messages)
            .await
            .unwrap();
        session
    }

    /// The texts of `session`'s messages.
    async fn texts(&self, session: doozers_store::SessionId) -> Vec<String> {
        self.store
            .load_history(session)
            .await
            .unwrap()
            .messages
            .into_iter()
            .filter_map(|m| match m.entry {
                doozers_store::Entry::Message(message) => match &message.content[0] {
                    Block::Text { text } => Some(text.clone()),
                    _ => None,
                },
                doozers_store::Entry::EmptySlot { .. } => None,
            })
            .collect()
    }

    async fn last_run(&self, key: JobKey) -> Option<Timestamp> {
        self.store
            .job_last_run(AgentId::new(AGENT).unwrap(), key)
            .await
            .unwrap()
    }

    async fn stop(mut self) {
        self.shutdown.cancel();
        let scheduler = self.scheduler.take().unwrap();
        tokio::time::timeout(WAIT, async {
            scheduler.closed().await;
            self.sessions.closed().await;
        })
        .await
        .expect("tasks still running after shutdown");
    }
}

fn config_key(id: &str) -> JobKey {
    JobKey::Config(id.to_owned())
}

#[tokio::test(start_paused = true)]
async fn a_cron_job_fires_in_the_owners_time_zone_in_a_session_of_its_own() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"morning\"\ncron = \"0 8 * * *\"\nprompt = \"Plan my day.\"\n",
        &[],
    )
    .await;
    h.start().await;
    h.assert_nothing_ran().await;

    // 08:00 in Los Angeles.
    let ran = h.ran().await;
    assert_eq!(ran.at, ts("2026-10-22T15:00:00Z"));
    assert_eq!(ran.session.kind, SessionKind::Job);
    assert_eq!(ran.session.user, Some(owner()));
    assert_eq!(ran.requester, None, "a config job has no requester");
    assert_eq!(ran.model, None);
    assert!(ran.approvals.is_none(), "ask tools are denied unattended");
    assert_eq!(
        ran.prompt,
        "[Thu 2026-10-22 08:00 PDT] Scheduled job `morning`. Your reply is sent to the user; reply \
         exactly NO_REPLY to send nothing.\n\nPlan my day."
    );
    assert_eq!(
        ran.marker,
        Some(JobRun {
            label: "morning".into(),
            config: true,
            prompt: "Plan my day.".into(),
        }),
        "the stored prompt is marked with the job's own prompt"
    );
    let delivered = h.delivered(1).await;
    assert_eq!(
        delivered,
        [Delivery {
            user: owner(),
            conversation: None,
            kind: DeliveryKind::JobReply,
            markdown: "Report.".into(),
            expires_at: None,
        }]
    );
    assert_eq!(
        h.last_run(config_key("morning")).await,
        Some(ts("2026-10-22T15:00:00Z"))
    );
    // The run's session is ended and kept, with the prompt and the reply.
    let session = h.store.session(ran.session.id).await.unwrap().unwrap();
    assert!(session.ended_at.is_some());
    assert_eq!(h.texts(session.id).await.len(), 2);

    // The next morning.
    assert_eq!(h.ran().await.at, ts("2026-10-23T15:00:00Z"));
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn active_hours_skip_the_times_outside_them() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"check-in\"\ncron = \"*/30 * * * *\"\nactive_hours = \"08:00-09:00\"\n\
         prompt = \"Anything?\"\n",
        &[],
    )
    .await;
    h.start().await;
    // 07:30 is skipped; 08:00 and 08:30 run; 09:00 to 07:30 the next day are skipped.
    assert_eq!(h.ran().await.at, ts("2026-10-22T15:00:00Z"));
    assert_eq!(h.ran().await.at, ts("2026-10-22T15:30:00Z"));
    // Each run's reply is delivered after its turn, so wait for the second before the next day.
    assert_eq!(h.delivered(2).await.len(), 2);
    assert_eq!(h.ran().await.at, ts("2026-10-23T15:00:00Z"));
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn runs_missed_while_down_are_coalesced_into_one_at_startup() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"hourly\"\ncron = \"0 * * * *\"\nprompt = \"Tick.\"\n\
         [[jobs]]\nid = \"new\"\ncron = \"0 * * * *\"\nprompt = \"Tock.\"\n",
        &[],
    )
    .await;
    // `hourly` last ran five hours ago; `new` never ran.
    h.store
        .job_set_last_run(
            AgentId::new(AGENT).unwrap(),
            config_key("hourly"),
            ts("2026-10-22T09:00:00Z"),
        )
        .await
        .unwrap();
    h.start().await;
    let first = h.ran().await;
    assert_eq!(first.at, base());
    assert!(first.prompt.contains("Tick."));
    h.assert_nothing_ran().await;
    assert_eq!(h.last_run(config_key("hourly")).await, Some(base()));

    // Both at the next hour, once each.
    let mut next = [h.ran().await, h.ran().await];
    next.sort_by_key(|ran| ran.prompt.contains("Tock."));
    assert!(next.iter().all(|ran| ran.at == ts("2026-10-22T15:00:00Z")));
    assert!(next[1].prompt.contains("Tock."));
    h.assert_nothing_ran().await;
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_run_held_at_shutdown_is_left_for_the_next_start() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"hourly\"\ncron = \"0 * * * *\"\nprompt = \"Tick.\"\n",
        &[],
    )
    .await;
    let missed = ts("2026-10-22T09:00:00Z");
    h.store
        .job_set_last_run(AgentId::new(AGENT).unwrap(), config_key("hourly"), missed)
        .await
        .unwrap();
    *h.replies.ready.lock().unwrap() = Some(CancellationToken::new());

    // The run that came due while Doozers was down waits for the runner, and isn't recorded.
    h.start().await;
    h.assert_nothing_ran().await;
    let store = h.store.clone();
    h.stop().await;
    let last_run = store
        .job_last_run(AgentId::new(AGENT).unwrap(), config_key("hourly"))
        .await
        .unwrap();
    assert_eq!(last_run, Some(missed));
}

#[tokio::test(start_paused = true)]
async fn no_reply_sends_and_keeps_nothing() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"quiet\"\ncron = \"0 8 * * *\"\nprompt = \"Anything?\"\n\
         [[jobs]]\nid = \"quiet-dm\"\ncron = \"0 9 * * *\"\nsession = \"dm\"\nprompt = \"And now?\"\n",
        &[],
    )
    .await;
    let dm = h.dm(&["Hi", "Hello."]).await;
    h.reply_with(" NO_REPLY\n");
    h.reply_with("NO_REPLY");
    h.start().await;

    // Isolated: no delivery, no DM message, and the run's session is gone.
    let ran = h.ran().await;
    h.settle().await;
    assert!(h.deliveries().is_empty());
    assert_eq!(h.store.session(ran.session.id).await.unwrap(), None);
    assert_eq!(h.texts(dm.id).await, ["Hi", "Hello."]);

    // In the DM: the run's prompt and reply are removed again.
    let ran = h.ran().await;
    assert_eq!(ran.session.id, dm.id);
    h.settle().await;
    assert!(h.deliveries().is_empty());
    assert_eq!(h.texts(dm.id).await, ["Hi", "Hello."]);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_isolated_reply_is_delivered_and_appended_to_the_dm_with_an_excerpt_in_the_prompt() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"digest\"\ncron = \"0 8 * * *\"\ndm_excerpt = 2\n\
         model = \"ollama/qwen3:8b\"\nprompt_file = \"digest.md\"\n",
        &[("digest.md", "Summarize the day.\n")],
    )
    .await;
    let dm = h
        .dm(&["Book the dentist", "Booked for Friday.", "Thanks"])
        .await;
    h.reply_with("Your digest.");
    h.start().await;

    let ran = h.ran().await;
    assert_eq!(ran.session.kind, SessionKind::Job);
    assert_eq!(ran.model.as_deref(), Some("ollama/qwen3:8b"));
    assert!(
        ran.prompt.ends_with(
            "The latest messages of your DM with the user, oldest first:\n\n\
             **You:** Booked for Friday.\n\n**User:** Thanks\n\nSummarize the day."
        ),
        "{}",
        ran.prompt
    );
    assert_eq!(h.delivered(1).await[0].markdown, "Your digest.");
    h.settle().await;
    assert_eq!(
        h.texts(dm.id).await,
        [
            "Book the dentist",
            "Booked for Friday.",
            "Thanks",
            "Your digest."
        ]
    );

    // The prompt file is read at each run.
    std::fs::write(
        h.registry.config().agents[&AgentId::new(AGENT).unwrap()]
            .dir
            .join("digest.md"),
        "Just the headlines.",
    )
    .unwrap();
    assert!(h.ran().await.prompt.ends_with("Just the headlines."));
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_isolated_runs_workspace_is_deleted_when_the_run_ends() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"digest\"\ncron = \"0 8 * * *\"\nprompt = \"Summarize.\"\n",
        &[],
    )
    .await;
    *h.replies.workspaces.lock().unwrap() = Some(h.workspaces.clone());
    h.start().await;

    let ran = h.ran().await;
    assert_eq!(ran.session.kind, SessionKind::Job);
    h.settle().await;
    let rows = h.store.workspaces_of("box").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].owner,
        WorkspaceOwner::Job {
            session: ran.session.id
        }
    );
    assert_eq!(rows[0].state, WorkspaceState::Deleted);
    assert_eq!(rows[0].delete_reason, Some(DeleteReason::JobRunEnded));
    assert!(h.environment.held().is_empty(), "the plugin deleted it");
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dm_jobs_workspace_is_the_dms_and_stays() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"check-in\"\ncron = \"0 8 * * *\"\nsession = \"dm\"\n\
         prompt = \"How's it going?\"\n",
        &[],
    )
    .await;
    *h.replies.workspaces.lock().unwrap() = Some(h.workspaces.clone());
    let dm = h.dm(&["Hi", "Hello."]).await;
    h.start().await;

    let ran = h.ran().await;
    assert_eq!(ran.session.id, dm.id);
    h.settle().await;
    let rows = h.store.workspaces_of("box").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].owner, WorkspaceOwner::of_session(&dm));
    assert!(matches!(rows[0].owner, WorkspaceOwner::Conversation { .. }));
    assert_eq!(rows[0].state, WorkspaceState::Active);
    assert_eq!(h.environment.held().len(), 1);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dm_job_runs_as_its_own_turn_in_the_dm_after_the_turn_ahead() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"check-in\"\ncron = \"0 8 * * *\"\nsession = \"dm\"\n\
         prompt = \"How's it going?\"\n",
        &[],
    )
    .await;
    let dm = h.dm(&["Hi", "Hello."]).await;
    h.start().await;
    // A turn is running in the DM when the job fires.
    let busy = h.sessions.hold(dm.id).await.unwrap();
    h.advance_to(ts("2026-10-22T15:00:00Z")).await;
    h.assert_nothing_ran().await;
    drop(busy);

    let ran = h.ran().await;
    assert_eq!(ran.session.id, dm.id);
    assert_eq!(ran.session.kind, SessionKind::Direct);
    assert_eq!(h.delivered(1).await[0].markdown, "Report.");
    // The prompt and reply are in the DM already; nothing is appended twice.
    let texts = h.texts(dm.id).await;
    assert_eq!(texts.len(), 4);
    assert!(texts[2].ends_with("How's it going?"));
    assert_eq!(texts[3], "Report.");
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dm_job_without_a_dm_runs_in_a_session_of_its_own() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"check-in\"\ncron = \"0 8 * * *\"\nsession = \"dm\"\nprompt = \"Hi?\"\n",
        &[],
    )
    .await;
    h.start().await;
    let ran = h.ran().await;
    assert_eq!(ran.session.kind, SessionKind::Job);
    assert_eq!(h.delivered(1).await.len(), 1);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn idle_only_waits_while_the_dm_is_busy() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"nudge\"\ncron = \"0 8 * * *\"\nidle_only = true\nprompt = \"Nudge.\"\n",
        &[],
    )
    .await;
    let dm = h.dm(&["Hi"]).await;
    h.start().await;
    let busy = h.sessions.hold(dm.id).await.unwrap();
    h.advance_to(ts("2026-10-22T15:00:00Z")).await;
    // Busy for ten more minutes: the isolated run waits too.
    h.advance_to(ts("2026-10-22T15:10:00Z")).await;
    h.assert_nothing_ran().await;
    assert_eq!(h.last_run(config_key("nudge")).await, None);
    let released = h.now();
    drop(busy);
    let ran = h.ran().await;
    // It ran once the DM went quiet, and its run is recorded from then.
    assert!(ran.at >= released && ran.at < ts("2026-10-22T15:10:01Z"));
    assert_eq!(ran.session.kind, SessionKind::Job);
    let last = h.last_run(config_key("nudge")).await.unwrap();
    assert!(last >= released && last <= ran.at);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn ask_to_routes_approval_prompts_through_the_delivery_and_answers_through_the_dm() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"early\"\ncron = \"0 8 * * *\"\nask_to = \"deliver_to\"\nprompt = \"Tidy.\"\n\
         [[jobs]]\nid = \"tidy\"\ncron = \"0 9 * * *\"\nask_to = \"deliver_to\"\n\
         prompt = \"Tidy.\"\n",
        &[],
    )
    .await;
    h.start().await;
    // Without a DM to take the answer, ask tools are denied.
    let ran = h.ran().await;
    assert!(ran.approvals.is_none());

    let dm = h.dm(&["Hi"]).await;
    let ran = h.ran().await;
    let target = ran.approvals.expect("no approval target");
    assert_eq!(Some(&target.key), dm.key().as_ref());
    assert_eq!(target.user, owner());
    assert_eq!(target.reply.conversation().as_str(), "owner");
    let outbox = target.outbox.expect("prompts don't go through the outbox");
    outbox
        .send(
            "4821",
            "Allow `x`? Reply `yes 4821` or `no 4821`.",
            Duration::from_secs(600),
        )
        .await
        .unwrap();
    let prompt = h.deliveries().pop().unwrap();
    assert_eq!(
        prompt,
        Delivery {
            user: owner(),
            conversation: None,
            kind: DeliveryKind::ApprovalPrompt,
            markdown: "Scheduled job `tidy`: Allow `x`? Reply `yes 4821` or `no 4821`.".into(),
            expires_at: Some(h.now().checked_add(Duration::from_secs(600)).unwrap()),
        }
    );
    let id = h.delivery.queued.lock().unwrap().last().unwrap().0;
    outbox.withdraw("4821");
    h.settle().await;
    assert_eq!(*h.delivery.removed.lock().unwrap(), [id]);
    // Withdrawn once.
    outbox.withdraw("4821");
    h.settle().await;
    assert_eq!(h.delivery.removed.lock().unwrap().len(), 1);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn runtime_jobs_run_as_their_creator_and_one_shots_are_deleted() {
    let mut h = Harness::new("", &[]).await;
    h.start().await;
    let agent = AgentId::new(AGENT).unwrap();
    let once = h
        .store
        .job_create(
            agent.clone(),
            owner(),
            json!({"at": "2026-10-22T15:00:00Z", "prompt": "Tea time."}),
            h.now(),
        )
        .await
        .unwrap();
    let cancelled = h
        .store
        .job_create(
            agent.clone(),
            owner(),
            json!({"at": "2026-10-22T16:00:00Z", "prompt": "Never."}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    h.store.job_delete(cancelled.id).await.unwrap();
    h.jobs_changed().await;

    let ran = h.ran().await;
    assert_eq!(ran.at, ts("2026-10-22T15:00:00Z"));
    assert_eq!(ran.requester, Some(owner()));
    assert!(ran.prompt.contains("Scheduled job #1."));
    assert!(ran.prompt.ends_with("Tea time."));
    assert_eq!(
        ran.marker,
        Some(JobRun {
            label: "#1".into(),
            config: false,
            prompt: "Tea time.".into(),
        })
    );
    h.settle().await;
    assert_eq!(h.store.job(once.id).await.unwrap(), None);
    // The cancelled one never runs.
    h.advance_to(ts("2026-10-22T17:00:00Z")).await;
    h.assert_nothing_ran().await;
    h.stop().await;
}

/// A one-shot runtime job of the owner at 08:00 PDT, scheduled in conversation `c-9` on
/// `channel`, running in `session`.
async fn job_in_conversation(h: &Harness, channel: &str, session: &str) {
    h.store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({
                "at": "2026-10-22T15:00:00Z",
                "prompt": "Tea time.",
                "session": session,
                "conversation": {"channel": channel, "id": "c-9"},
            }),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
}

fn other_key() -> SessionKey {
    SessionKey {
        channel: "other".to_owned(),
        conversation: ConversationId::new("c-9").unwrap(),
        ..Harness::key()
    }
}

#[tokio::test(start_paused = true)]
async fn an_isolated_runtime_job_replies_in_the_conversation_it_was_scheduled_in() {
    let mut h = Harness::new("", &[]).await;
    // The owner's DM on their default identity is newer, and isn't where the job goes.
    let dm = h.dm(&["Hi", "Hello."]).await;
    h.start().await;
    job_in_conversation(&h, "other", "isolated").await;

    assert_eq!(h.ran().await.session.kind, SessionKind::Job);
    assert_eq!(
        h.delivered(1).await[0].conversation,
        Some(JobConversation {
            channel: "other".into(),
            id: ConversationId::new("c-9").unwrap(),
        })
    );
    h.settle().await;
    let session = h
        .store
        .find_open_session(other_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.texts(session.id).await, ["Report."]);
    assert_eq!(h.texts(dm.id).await, ["Hi", "Hello."]);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dm_runtime_job_runs_in_the_conversation_it_was_scheduled_in() {
    let mut h = Harness::new("", &[]).await;
    let dm = h.dm(&["Hi", "Hello."]).await;
    h.start().await;
    job_in_conversation(&h, "other", "dm").await;

    let ran = h.ran().await;
    assert_eq!(ran.session.key(), Some(other_key()));
    assert_eq!(ran.session.kind, SessionKind::Direct);
    assert_eq!(ran.session.user, Some(owner()));
    let delivered = h.delivered(1).await;
    assert_eq!(delivered[0].markdown, "Report.");
    assert_eq!(
        delivered[0]
            .conversation
            .as_ref()
            .map(|c| c.channel.as_str()),
        Some("other")
    );
    assert_eq!(h.texts(dm.id).await, ["Hi", "Hello."]);
    h.stop().await;
}

/// Bob holds `other_key()` with a short exchange in it, as a nickname's DM an earlier user of the
/// nickname left.
async fn bob_holds_the_conversation(h: &Harness) -> Session {
    let (session, _) = h
        .store
        .open_session(
            other_key(),
            SessionKind::Direct,
            Some(UserId::new("bob").unwrap()),
            h.now(),
        )
        .await
        .unwrap();
    let message = |role, text: &str| Message {
        role,
        content: vec![Block::text(text)],
        meta: MessageMeta::new(h.now()),
    };
    h.store
        .append_messages(
            session.id,
            vec![
                message(Role::User, "Bob's secret"),
                message(Role::Assistant, "Noted."),
            ],
        )
        .await
        .unwrap();
    session
}

#[tokio::test(start_paused = true)]
async fn a_dm_runtime_job_in_a_conversation_another_user_holds_runs_in_the_users_own_dm() {
    let mut h = Harness::new("", &[]).await;
    *h.replies.workspaces.lock().unwrap() = Some(h.workspaces.clone());
    let dm = h.dm(&["Hi", "Hello."]).await;
    let bobs = bob_holds_the_conversation(&h).await;
    h.start().await;
    job_in_conversation(&h, "other", "dm").await;

    // The job uses the owner's own DM, as if its conversation were gone, and not Bob's session,
    // with his workspace and SSH keys.
    let ran = h.ran().await;
    assert_eq!(ran.session.id, dm.id);
    assert_eq!(h.delivered(1).await[0].conversation, None);
    h.settle().await;
    assert_eq!(h.texts(bobs.id).await, ["Bob's secret", "Noted."]);
    let open = h
        .store
        .find_open_session(other_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open.id, bobs.id);
    assert_eq!(open.user, Some(UserId::new("bob").unwrap()));
    let rows = h.store.workspaces_of("box").await.unwrap();
    assert!(
        rows.iter()
            .all(|row| row.owner == WorkspaceOwner::of_session(&dm))
    );
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_isolated_runtime_job_in_a_conversation_another_user_holds_delivers_to_its_user() {
    let mut h = Harness::new("", &[]).await;
    let dm = h.dm(&["Hi", "Hello."]).await;
    let bobs = bob_holds_the_conversation(&h).await;
    h.start().await;
    job_in_conversation(&h, "other", "isolated").await;

    // The reply is queued for the owner's default identity, not into Bob's conversation, and
    // nothing is appended to Bob's transcript.
    let ran = h.ran().await;
    assert_eq!(ran.session.kind, SessionKind::Job);
    assert_eq!(ran.session.user, Some(owner()));
    let delivered = h.delivered(1).await;
    assert_eq!(delivered[0].markdown, "Report.");
    assert_eq!(delivered[0].conversation, None);
    h.settle().await;
    assert_eq!(h.texts(bobs.id).await, ["Bob's secret", "Noted."]);
    assert_eq!(h.texts(dm.id).await, ["Hi", "Hello.", "Report."]);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_runtime_job_whose_conversations_channel_is_gone_uses_the_default_identity() {
    let mut h = Harness::new("", &[]).await;
    let dm = h.dm(&["Hi", "Hello."]).await;
    h.start().await;
    job_in_conversation(&h, "gone", "isolated").await;

    h.ran().await;
    assert_eq!(h.delivered(1).await[0].conversation, None);
    h.settle().await;
    assert_eq!(h.texts(dm.id).await, ["Hi", "Hello.", "Report."]);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_one_shot_missed_while_down_runs_at_startup() {
    let mut h = Harness::new("", &[]).await;
    let job = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"at": "2026-10-22T13:00:00Z", "prompt": "Late."}),
            ts("2026-10-22T12:00:00Z"),
        )
        .await
        .unwrap();
    h.start().await;
    assert_eq!(h.ran().await.at, base());
    h.settle().await;
    assert_eq!(h.store.job(job.id).await.unwrap(), None);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_idle_only_run_waiting_past_its_active_hours_is_skipped() {
    let mut h = Harness::new(
        "[[jobs]]\nid = \"nudge\"\ncron = \"55 8 * * *\"\nidle_only = true\n\
         active_hours = \"08:00-09:00\"\nprompt = \"Nudge.\"\n",
        &[],
    )
    .await;
    let dm = h.dm(&["Hi"]).await;
    h.start().await;
    let busy = h.sessions.hold(dm.id).await.unwrap();
    // Fires at 08:55, waits; the DM goes quiet at 09:10, outside the hours.
    h.advance_to(ts("2026-10-22T16:10:00Z")).await;
    drop(busy);
    h.assert_nothing_ran().await;
    assert_eq!(h.last_run(config_key("nudge")).await, None);
    // The next day it runs inside the hours.
    assert_eq!(h.ran().await.at, ts("2026-10-23T15:55:00Z"));
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_job_stops_its_run_waiting_for_the_dm() {
    let mut h = Harness::new("", &[]).await;
    let dm = h.dm(&["Hi"]).await;
    h.start().await;
    let job = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"at": "2026-10-22T15:00:00Z", "prompt": "Ping.", "session": "dm"}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    let busy = h.sessions.hold(dm.id).await.unwrap();
    h.advance_to(ts("2026-10-22T15:01:00Z")).await;
    // Waiting behind the busy DM; cancelled meanwhile.
    h.store.job_delete(job.id).await.unwrap();
    h.jobs_changed().await;
    drop(busy);
    h.assert_nothing_ran().await;
    assert!(
        !h.sessions.is_running(dm.id),
        "the cancelled run still holds the DM"
    );
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_job_that_cancels_itself_still_delivers_and_appends_its_reply() {
    let mut h = Harness::new("", &[]).await;
    let dm = h.dm(&["Has it shipped?"]).await;
    h.start().await;
    let job = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"cron": "0 * * * *", "prompt": "Shipped yet? If so, tell me and stop."}),
            h.now(),
        )
        .await
        .unwrap();
    *h.replies.cancel_own.lock().unwrap() = Some(job.id);
    h.reply_with("It shipped.");
    h.jobs_changed().await;

    h.ran().await;
    assert_eq!(h.delivered(1).await[0].markdown, "It shipped.");
    h.settle().await;
    assert_eq!(h.texts(dm.id).await, ["Has it shipped?", "It shipped."]);
    // Cancelled: no further runs.
    h.advance_to(ts("2026-10-22T17:00:00Z")).await;
    h.assert_nothing_ran().await;
    h.stop().await;
}

impl Harness {
    /// The agent `jeeves` as `agent.toml` text says (a job prompt file must exist).
    fn agent_config(&self, toml: &str) -> crate::config::AgentConfig {
        self.registry
            .config()
            .validate_agent(self.registry.root(), AGENT, toml)
            .unwrap_or_else(|e| panic!("{e}"))
    }
}

const MORNING: &str =
    "[[jobs]]\nid = \"morning\"\ncron = \"0 8 * * *\"\nprompt = \"Plan my day.\"\n";

#[tokio::test(start_paused = true)]
async fn a_removed_agents_config_jobs_stop_and_a_new_agent_with_its_id_does_not_inherit_them() {
    let mut h = Harness::new(MORNING, &[]).await;
    h.start().await;
    let live = h.registry.live_config().clone();
    let jeeves = AgentId::new(AGENT).unwrap();

    // Removed before the job's time (08:00 in Los Angeles, 15:00 UTC): it never runs.
    live.remove_agent(&jeeves).unwrap();
    h.settle().await;
    h.advance_to(ts("2026-10-22T15:30:00Z")).await;
    h.assert_nothing_ran().await;

    // Created again, with no jobs of its own, before the next time: still nothing.
    live.add_agent(h.agent_config("models = [\"anthropic/test-model\"]\n"))
        .unwrap();
    h.settle().await;
    h.advance_to(ts("2026-10-23T15:30:00Z")).await;
    h.assert_nothing_ran().await;
    assert_eq!(h.last_run(config_key("morning")).await, None);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_disabled_agents_config_jobs_stop_and_start_again_when_it_is_enabled() {
    let mut h = Harness::new(MORNING, &[]).await;
    h.start().await;
    let live = h.registry.live_config().clone();

    // Disabled before the job's time (08:00 in Los Angeles, 15:00 UTC): it doesn't run.
    live.replace_agent(h.agent_config(&format!(
        "disabled = true\nmodels = [\"anthropic/test-model\"]\n{MORNING}"
    )))
    .unwrap();
    h.settle().await;
    h.advance_to(ts("2026-10-22T15:30:00Z")).await;
    h.assert_nothing_ran().await;

    // Enabled again: the next day's run happens.
    live.replace_agent(h.agent_config(&format!("models = [\"anthropic/test-model\"]\n{MORNING}")))
        .unwrap();
    h.settle().await;
    assert_eq!(h.ran().await.at, ts("2026-10-23T15:00:00Z"));
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_edit_that_changes_the_jobs_moves_them_and_other_edits_leave_them_be() {
    let mut h = Harness::new(MORNING, &[]).await;
    h.start().await;
    let live = h.registry.live_config().clone();

    // A new name: the 08:00 job still runs at 08:00.
    live.replace_agent(h.agent_config(&format!(
        "name = \"Jeeves\"\nmodels = [\"anthropic/test-model\"]\n{MORNING}"
    )))
    .unwrap();
    h.settle().await;
    assert_eq!(h.ran().await.at, ts("2026-10-22T15:00:00Z"));
    h.delivered(1).await;

    // The job now says 09:00: it doesn't run at 08:30, runs at 09:00, and only once.
    live.replace_agent(
        h.agent_config(
            &MORNING
                .replace("0 8", "0 9")
                .replace("[[jobs]]", "models = [\"anthropic/test-model\"]\n[[jobs]]"),
        ),
    )
    .unwrap();
    h.settle().await;
    h.advance_to(ts("2026-10-22T15:30:00Z")).await;
    h.assert_nothing_ran().await;
    assert_eq!(h.ran().await.at, ts("2026-10-22T16:00:00Z"));
    h.settle().await;
    h.assert_nothing_ran().await;
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn tasks_are_kept_while_an_agents_jobs_are_unchanged() {
    let h = Harness::new(MORNING, &[]).await;
    let context = Arc::new(Context {
        running: JobsRunning::default(),
        store: h.store.clone(),
        registry: h.registry.clone(),
        sessions: h.sessions.clone(),
        runner: h.replies.clone(),
        delivery: h.delivery.clone(),
        workspaces: h.workspaces.clone(),
        clock: h.clock.clone(),
        shutdown: h.shutdown.clone(),
    });
    let tasks = TaskTracker::new();
    let live = h.registry.live_config().clone();
    let jeeves = AgentId::new(AGENT).unwrap();
    let mut running = HashMap::new();

    reconcile_config_jobs(&context, &tasks, &mut running);
    assert_eq!(running.len(), 1);
    let first = running[&jeeves].stop.clone();

    // Edits that leave `[[jobs]]` alone, and no change at all, keep the tasks.
    reconcile_config_jobs(&context, &tasks, &mut running);
    live.replace_agent(h.agent_config(&format!(
        "tools = [\"memory\"]\nmodels = [\"anthropic/test-model\"]\n{MORNING}"
    )))
    .unwrap();
    reconcile_config_jobs(&context, &tasks, &mut running);
    assert!(!first.is_cancelled());
    assert_eq!(running.len(), 1);

    // Different jobs replace them; an agent without jobs has none; removal ends them.
    live.replace_agent(h.agent_config(&format!(
        "models = [\"anthropic/test-model\"]\n{}",
        MORNING.replace("0 8", "30 8")
    )))
    .unwrap();
    reconcile_config_jobs(&context, &tasks, &mut running);
    assert!(first.is_cancelled());
    let second = running[&jeeves].stop.clone();
    assert!(!second.is_cancelled());
    live.replace_agent(h.agent_config("models = [\"anthropic/test-model\"]\n"))
        .unwrap();
    reconcile_config_jobs(&context, &tasks, &mut running);
    assert!(second.is_cancelled());
    assert!(running.is_empty());

    live.replace_agent(h.agent_config(&format!("models = [\"anthropic/test-model\"]\n{MORNING}")))
        .unwrap();
    reconcile_config_jobs(&context, &tasks, &mut running);
    let third = running[&jeeves].stop.clone();
    live.remove_agent(&jeeves).unwrap();
    reconcile_config_jobs(&context, &tasks, &mut running);
    assert!(third.is_cancelled());
    assert!(running.is_empty());
    h.shutdown.cancel();
    tasks.close();
    tasks.wait().await;
}

#[tokio::test(start_paused = true)]
async fn a_runtime_job_of_a_removed_agent_does_not_run() {
    let mut h = Harness::new("", &[]).await;
    h.start().await;
    let job = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"at": "2026-10-22T15:00:00Z", "prompt": "Tea time."}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;

    // The agent goes while its job is waiting (the row is still there: the caller deletes it).
    h.registry
        .live_config()
        .remove_agent(&AgentId::new(AGENT).unwrap())
        .unwrap();
    h.advance_to(ts("2026-10-22T15:30:00Z")).await;
    h.assert_nothing_ran().await;
    assert!(
        h.store.job(job.id).await.unwrap().is_some(),
        "a job that couldn't run isn't treated as done"
    );
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_disabled_runtime_job_waits_and_switching_it_on_makes_up_no_missed_times() {
    let mut h = Harness::new("", &[]).await;
    let job = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"cron": "0 * * * *", "prompt": "Hourly.", "disabled": true}),
            h.now(),
        )
        .await
        .unwrap();
    h.start().await;
    h.advance_to(ts("2026-10-22T17:30:00Z")).await;
    h.assert_nothing_ran().await;

    h.store
        .job_update_spec(
            job.id,
            json!({"cron": "0 * * * *", "prompt": "Hourly.", "changed_at": h.now()}),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    // 15:00, 16:00, and 17:00 passed while it was off: none of them runs now.
    h.assert_nothing_ran().await;
    assert_eq!(h.ran().await.at, ts("2026-10-22T18:00:00Z"));
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_edited_runtime_job_runs_on_its_new_schedule_and_a_disabled_one_stops() {
    let mut h = Harness::new("", &[]).await;
    h.start().await;
    let job = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"cron": "0 9 * * *", "prompt": "At nine."}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;

    // 07:00 PDT: moved to 07:30 with a new prompt.
    h.store
        .job_update_spec(
            job.id,
            json!({"cron": "30 7 * * *", "prompt": "Half past seven.", "changed_at": h.now()}),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    let ran = h.ran().await;
    assert_eq!(ran.at, ts("2026-10-22T14:30:00Z"));
    assert!(ran.prompt.ends_with("Half past seven."));
    // Nothing at nine any more.
    h.advance_to(ts("2026-10-22T16:30:00Z")).await;
    h.assert_nothing_ran().await;

    h.store
        .job_update_spec(
            job.id,
            json!({"cron": "30 7 * * *", "prompt": "Half past seven.", "disabled": true}),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    h.advance_to(ts("2026-10-23T15:00:00Z")).await;
    h.assert_nothing_ran().await;
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_agent_is_busy_for_as_long_as_one_of_its_job_runs_is() {
    let mut h = Harness::new(MORNING, &[]).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *h.replies.gate.lock().unwrap() = Some(gate.clone());
    h.start().await;
    let agent = AgentId::new(AGENT).unwrap();
    let scheduler = h.scheduler.clone().unwrap();
    assert!(!scheduler.agent_busy(&agent));

    // 08:00 in Los Angeles: the isolated run's turn starts and waits at the gate. It's a turn
    // the session manager knows nothing about, so only the scheduler can say the agent is busy.
    h.advance_to(ts("2026-10-22T15:00:01Z")).await;
    assert!(scheduler.agent_busy(&agent));
    assert!(!scheduler.agent_busy(&AgentId::new("bunter").unwrap()));
    assert!(!h.sessions.agent_busy(&agent).await);
    let activity = crate::agents::remove::DaemonActivity {
        sessions: h.sessions.clone(),
        scheduler: scheduler.clone(),
    };
    assert!(crate::agents::AgentActivity::is_busy(&activity, &agent).await);

    gate.notify_one();
    h.ran().await;
    h.delivered(1).await;
    h.settle().await;
    assert!(
        !scheduler.agent_busy(&agent),
        "idle again once the run is over"
    );
    assert!(!crate::agents::AgentActivity::is_busy(&activity, &agent).await);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_user_is_busy_for_as_long_as_a_run_of_a_job_they_made_is() {
    let mut h = Harness::new("", &[]).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *h.replies.gate.lock().unwrap() = Some(gate.clone());
    h.start().await;
    let scheduler = h.scheduler.clone().unwrap();
    h.store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"at": "2026-10-22T15:00:00Z", "prompt": "Tea time."}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    assert!(!scheduler.user_busy(&owner()));

    // The isolated run's turn waits at the gate. The session manager knows nothing of it, so only
    // the scheduler says the user is busy, and the daemon's check asks both.
    h.advance_to(ts("2026-10-22T15:00:01Z")).await;
    assert!(scheduler.user_busy(&owner()));
    assert!(!scheduler.user_busy(&UserId::new("someone").unwrap()));
    assert!(!h.sessions.user_busy(&owner()).await);
    let activity = crate::forget::DaemonUserActivity {
        sessions: h.sessions.clone(),
        scheduler: scheduler.clone(),
    };
    assert!(crate::forget::UserActivity::is_busy(&activity, &owner()).await);

    gate.notify_one();
    h.ran().await;
    h.delivered(1).await;
    h.settle().await;
    assert!(!scheduler.user_busy(&owner()));
    assert!(!crate::forget::UserActivity::is_busy(&activity, &owner()).await);
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_job_whose_creator_is_no_longer_active_does_not_run() {
    let mut h = Harness::new("", &[]).await;
    h.start().await;
    h.store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"at": "2026-10-22T15:00:00Z", "prompt": "Tea time."}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;
    // The creator is removed (or disabled) before the time comes.
    h.registry.users().set(Vec::new());
    h.advance_to(ts("2026-10-22T15:00:01Z")).await;
    h.assert_nothing_ran().await;
    h.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_jobs_of_a_disabled_creator_wait_and_resume_when_they_are_active_again() {
    let mut h = Harness::new("", &[]).await;
    h.start().await;
    let once = h
        .store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"at": "2026-10-22T15:00:00Z", "prompt": "Tea time."}),
            h.now(),
        )
        .await
        .unwrap();
    h.store
        .job_create(
            AgentId::new(AGENT).unwrap(),
            owner(),
            json!({"cron": "0 * * * *", "prompt": "Hourly."}),
            h.now(),
        )
        .await
        .unwrap();
    h.jobs_changed().await;

    // The creator is disabled: neither job runs at its time.
    let active = h.registry.users().get().users().to_vec();
    let mut disabled = active.clone();
    for user in &mut disabled {
        user.state = doozers_store::UserState::Disabled;
    }
    let disabled_users = disabled.clone();
    h.registry.users().set(disabled);
    h.advance_to(ts("2026-10-22T15:00:01Z")).await;
    h.assert_nothing_ran().await;
    h.advance_to(ts("2026-10-22T16:00:01Z")).await;
    h.assert_nothing_ran().await;
    // The one-shot job keeps its row, which is what lets it run later. The hourly job's other
    // times are for after they are enabled.
    let kept = h.store.jobs(None, None).await.unwrap();
    assert!(kept.iter().any(|job| job.id == once.id), "{kept:?}");

    // An unrelated change to the jobs, and to the users that leaves the creator disabled, start no
    // run either, and the job is still there.
    h.jobs_changed().await;
    h.registry.users().set(disabled_users);
    h.settle().await;
    h.assert_nothing_ran().await;
    let kept = h.store.jobs(None, None).await.unwrap();
    assert!(kept.iter().any(|job| job.id == once.id), "{kept:?}");

    // Enabled again, through the users and without a word to the jobs: the one-shot job, whose
    // time passed, runs at once, and the hourly job at its next time. The hours that passed while
    // disabled aren't made up.
    h.registry.users().set(active);
    h.settle().await;
    let first = h.ran().await;
    assert!(first.at >= ts("2026-10-22T16:00:01Z"), "{:?}", first.at);
    assert!(first.at < ts("2026-10-22T17:00:00Z"), "{:?}", first.at);
    assert!(first.prompt.ends_with("Tea time."), "{}", first.prompt);
    h.assert_nothing_ran().await;
    assert!(
        h.store
            .jobs(None, None)
            .await
            .unwrap()
            .iter()
            .all(|job| job.id != once.id),
        "the one-shot job is deleted once it has run"
    );
    h.advance_to(ts("2026-10-22T17:00:00Z")).await;
    assert_eq!(h.ran().await.at, ts("2026-10-22T17:00:00Z"));
    h.stop().await;
}

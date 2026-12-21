//! A daemon wired the way `doozers serve` wires it for a provider plugin: the runtime (whose
//! instance manager keeps the provider instances), the agent loop, the sessions, a fake channel and
//! toolset, and a plugin host that is bound to the manager once it exists. Messages go in through
//! the channel and replies come out of it, so a turn runs through the agent loop, a provider
//! instance the manager started, and the plugin.

use std::sync::{Arc, Mutex};

use doozers_core::agent_loop::AgentLoop;
use doozers_core::approvals::ApprovalBoard;
use doozers_core::config::{BusyMode, InstanceName, RemoteContext, ToolsetSpec, remote_toolset};
use doozers_core::identity;
use doozers_core::net::AddressPolicy;
use doozers_core::plugin_host::{ChannelWiring, Launcher, PluginHost};
use doozers_core::plugins::{AuthMethod, ConnectionUpdate};
use doozers_core::runtime::Runtime;
use doozers_core::sessions::{
    HeldRunner, Sessions, Steering, Turn, TurnMessage, TurnOutcome, TurnRunner as _,
};
use doozers_plugin_sdk::async_trait;
use doozers_store::{Entry, InboxId, InstanceId, SessionKey, SessionKind};
use doozers_types::{
    AgentId, Block, CallContext, Channel, ChannelEvent, ChannelInfo, ConversationId,
    ConversationKind, ConversationRef, Error, EventId, InboundMessage, MediaRef, Message,
    MessageId, NativeId, OutboundMessage, OutputMode, Result, Role, Skill, SkillSummary, Timestamp,
    ToolCall, ToolCallEvent, ToolCallHandle, ToolSpec, Toolset,
};
use futures::channel::mpsc as fmpsc;
use futures::stream::{self, BoxStream, StreamExt as _};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{Home, WAIT};

/// A toolset of one tool, `weather`, that always answers the same, and records its calls.
#[derive(Default)]
pub struct FakeToolset {
    pub calls: Mutex<Vec<ToolCall>>,
}

#[async_trait]
impl Toolset for FakeToolset {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>> {
        Ok(vec![ToolSpec {
            name: "weather".to_owned(),
            description: "Today's weather.".to_owned(),
            input_schema: json!({"type": "object"}),
        }])
    }

    async fn list_skills(&self) -> Result<Vec<SkillSummary>> {
        Ok(Vec::new())
    }

    async fn get_skill(&self, name: &str) -> Result<Skill> {
        Err(Error::NotFound(name.to_owned()))
    }

    async fn call(&self, call: ToolCall, _ctx: CallContext) -> Result<ToolCallHandle> {
        let (answers, _) = mpsc::channel(1);
        let text = format!("{}: drizzle, 12 °C", call.name);
        self.calls.lock().unwrap().push(call);
        Ok(ToolCallHandle {
            events: stream::iter([Ok(ToolCallEvent::Result {
                content: vec![Block::text(text)],
                is_error: false,
            })])
            .boxed(),
            answers,
        })
    }
}

struct FakeChannel {
    info: ChannelInfo,
    events: Mutex<Option<fmpsc::UnboundedReceiver<Result<ChannelEvent>>>>,
    sent: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl Channel for FakeChannel {
    fn info(&self) -> &ChannelInfo {
        &self.info
    }

    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
        match self.events.lock().unwrap().take() {
            Some(rx) => Ok(rx.boxed()),
            None => Ok(stream::pending().boxed()),
        }
    }

    async fn ack(&self, _event: &EventId) -> Result<()> {
        Ok(())
    }

    async fn send(&self, msg: OutboundMessage) -> Result<MessageId> {
        self.sent.send(msg.markdown).unwrap();
        Ok(MessageId::new("sent").unwrap())
    }
}

/// The home of a daemon: the owner is `fake:owner`, and the agent is `jeeves`, which the test
/// writes with [`write_agent`]. `providers` are the `[provider.*]` tables. With `routed`, every
/// message of the channel goes to `jeeves` (a global agent); a user agent is reached by
/// [`Daemon::turn`] only, since a route may name only a global agent.
pub fn home(providers: &str, routed: bool) -> Home {
    let home = Home::new("");
    let routes = if routed {
        "[[routes]]\nagent = \"jeeves\"\n"
    } else {
        ""
    };
    std::fs::write(
        home.root.config_file(),
        format!(
            "[owner]\nidentities = [\"fake:owner\"]\ntimezone = \"UTC\"\n\n{providers}\n\
             [channel.fake]\n\n{routes}"
        ),
    )
    .unwrap();
    home
}

/// Writes the agent `jeeves` with `agent_toml`.
pub fn write_agent(home: &Home, agent_toml: &str) {
    let dir = home.root.agents_dir().join("jeeves");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("agent.toml"), agent_toml).unwrap();
    std::fs::write(dir.join("SOUL.md"), "You are Jeeves.").unwrap();
}

/// How a turn ended, and what its agent said last.
#[derive(Debug)]
pub struct Ran {
    pub outcome: TurnOutcome,
    pub reply: String,
}

/// A running daemon around a [`Home`].
pub struct Daemon {
    /// The runtime: registry, store, blobs, and the manager of the provider instances.
    pub runtime: Runtime,
    /// The plugin host.
    pub host: Arc<PluginHost>,
    /// The toolset the agent's `met__*` tools are served by.
    pub toolset: Arc<FakeToolset>,
    sessions: Sessions,
    agent_loop: Arc<AgentLoop>,
    turns: Arc<HeldRunner>,
    events: fmpsc::UnboundedSender<Result<ChannelEvent>>,
    sent: mpsc::UnboundedReceiver<String>,
    shutdown: CancellationToken,
    next_event: u32,
}

impl Daemon {
    /// Starts the daemon as `doozers serve` does up to the point where the plugin host exists, and
    /// binds it to the provider manager ([`Daemon::bind`]).
    pub async fn start(home: &Home) -> Self {
        let mut daemon = Self::start_unbound(home, home.launcher()).await;
        daemon.bind().await;
        daemon
    }

    /// Starts the daemon with the instances of provider plugins still waiting for the plugin host.
    pub async fn start_unbound(home: &Home, launcher: Launcher) -> Self {
        let mut config = home.config();
        let spec = ToolsetSpec::from_toml("url = \"https://example.com/mcp\"\n").unwrap();
        let instance = remote_toolset(
            &RemoteContext { root: &home.root },
            InstanceId::new(i64::try_from(config.toolsets.len()).unwrap() + 1),
            "met",
            &spec,
            AddressPolicy::unrestricted(),
            spec.config_hash(),
        )
        .unwrap();
        config.toolsets.insert(instance.name.clone(), instance);
        let runtime = Runtime::start(home.root.clone(), Arc::new(config))
            .await
            .unwrap();
        let toolset = Arc::new(FakeToolset::default());
        let name = |name: &str| InstanceName::new(name).unwrap();
        runtime
            .registry
            .register_toolset(&name("met"), toolset.clone())
            .await
            .unwrap();
        let (events, events_rx) = fmpsc::unbounded();
        let (sent_tx, sent) = mpsc::unbounded_channel();
        runtime
            .registry
            .register_channel(
                &name("fake"),
                Arc::new(FakeChannel {
                    info: ChannelInfo {
                        identity_namespace: "fake".to_owned(),
                        output: OutputMode::Blocks,
                        can_initiate: false,
                    },
                    events: Mutex::new(Some(events_rx)),
                    sent: sent_tx,
                }),
            )
            .unwrap();
        let shutdown = CancellationToken::new();
        let approvals = Arc::new(ApprovalBoard::default());
        let agent_loop = Arc::new(AgentLoop::from_runtime(&runtime, approvals.clone()));
        // Turns wait until the plugins have been started, as in `serve`.
        let turns = Arc::new(HeldRunner::new(agent_loop.clone()));
        let sessions = runtime
            .start_sessions(turns.clone(), approvals, shutdown.clone())
            .await
            .unwrap();
        let wiring = ChannelWiring {
            registry: runtime.registry.clone(),
            sessions: sessions.clone(),
            blobs: runtime.blobs.clone(),
        };
        let host = Arc::new(PluginHost::new(launcher, wiring, runtime.plugins.clone()));
        // The tests' plugins don't check calls, so "no authentication" stands in for an admin
        // setting credentials.
        for plugin in home.config().plugins().iter().filter(|p| p.is_remote()) {
            runtime
                .plugins
                .set(
                    plugin.kind,
                    plugin.name.as_str(),
                    ConnectionUpdate::new(AuthMethod::None),
                    None,
                )
                .await
                .unwrap();
        }
        Self {
            runtime,
            host,
            toolset,
            sessions,
            agent_loop,
            turns,
            events,
            sent,
            shutdown,
            next_event: 0,
        }
    }

    /// Binds the plugin host to the provider manager and starts the instances that waited for it,
    /// waits for each plugin's first launch attempt, and then lets the held turns run, as `serve`
    /// does.
    pub async fn bind(&mut self) {
        self.runtime
            .providers
            .host()
            .bind_plugins(self.host.clone(), self.runtime.store.clone());
        self.runtime.providers.start_deferred().await;
        tokio::time::timeout(WAIT, self.host.started())
            .await
            .unwrap();
        self.turns.open();
    }

    /// Sends the owner's message `text` with `attachments` and returns the reply.
    pub async fn say_with(&mut self, text: &str, attachments: Vec<MediaRef>) -> String {
        self.send(text, attachments);
        self.reply().await
    }

    /// Sends the owner's message `text` with `attachments`, and doesn't wait for the reply.
    pub fn send(&mut self, text: &str, attachments: Vec<MediaRef>) {
        self.next_event += 1;
        let now = "2026-10-22T16:30:00Z".parse().unwrap();
        self.events
            .unbounded_send(Ok(ChannelEvent::Message {
                id: EventId::new(format!("e{}", self.next_event)).unwrap(),
                message: InboundMessage {
                    conversation: ConversationRef {
                        id: ConversationId::new("owner").unwrap(),
                        kind: ConversationKind::Direct,
                        title: None,
                    },
                    sender: NativeId::new("owner").unwrap(),
                    sender_aliases: Vec::new(),
                    sender_authenticated: true,
                    sender_display_name: None,
                    text: text.to_owned(),
                    attachments,
                    message_id: None,
                    reply_to: None,
                    sent_at: Some(now),
                },
            }))
            .unwrap();
    }

    /// The next message the agent sent to the channel.
    pub async fn reply(&mut self) -> String {
        tokio::time::timeout(WAIT, self.sent.recv())
            .await
            .expect("a reply")
            .unwrap()
    }

    /// The next message the agent sends to the channel within `wait`, if there is one.
    pub async fn reply_within(&mut self, wait: std::time::Duration) -> Option<String> {
        tokio::time::timeout(wait, self.sent.recv())
            .await
            .ok()
            .map(|sent| sent.unwrap())
    }

    /// Sends the owner's message `text` and returns the reply.
    pub async fn say(&mut self, text: &str) -> String {
        self.say_with(text, Vec::new()).await
    }

    /// Runs a turn of the agent `jeeves` for the owner directly on the agent loop, with `text` and
    /// `attachments` as its one message: for a user agent, which no route can name. Nothing is sent
    /// to the channel. Returns how the turn ended and the text of the last reply it stored.
    pub async fn turn(&mut self, text: &str, attachments: Vec<MediaRef>) -> Ran {
        self.next_event += 1;
        let now: Timestamp = "2026-10-22T16:30:00Z".parse().unwrap();
        let owner = identity::owner();
        let (session, _) = self
            .runtime
            .store
            .open_session(
                SessionKey {
                    agent: AgentId::new("jeeves").unwrap(),
                    channel: "fake".to_owned(),
                    conversation: ConversationId::new("owner").unwrap(),
                },
                SessionKind::Direct,
                Some(owner.clone()),
                now,
            )
            .await
            .unwrap();
        let turn = Turn {
            session: session.clone(),
            requester: Some(owner),
            messages: vec![TurnMessage {
                inbox: InboxId::new(i64::from(self.next_event)),
                event: EventId::new(format!("t{}", self.next_event)).unwrap(),
                received_at: now,
                message: InboundMessage {
                    conversation: ConversationRef {
                        id: ConversationId::new("owner").unwrap(),
                        kind: ConversationKind::Direct,
                        title: None,
                    },
                    sender: NativeId::new("owner").unwrap(),
                    sender_aliases: Vec::new(),
                    sender_authenticated: true,
                    sender_display_name: None,
                    text: text.to_owned(),
                    attachments,
                    message_id: None,
                    reply_to: None,
                    sent_at: Some(now),
                },
            }],
            busy_mode: BusyMode::Steer,
            cancel: CancellationToken::new(),
            steering: Steering::detached(),
            reply: None,
            job: None,
        };
        let outcome = tokio::time::timeout(WAIT, self.agent_loop.run_turn(turn))
            .await
            .expect("the turn ends");
        let history = self.runtime.store.load_history(session.id).await.unwrap();
        let reply = history
            .messages
            .into_iter()
            .rev()
            .find_map(|stored| match stored.entry {
                Entry::Message(Message {
                    role: Role::Assistant,
                    content,
                    ..
                }) => Some(
                    content
                        .iter()
                        .filter_map(|block| match block {
                            Block::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        Ran { outcome, reply }
    }

    /// Stops the sessions, then the plugins, as `doozers serve` does.
    pub async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(WAIT, self.sessions.closed())
            .await
            .unwrap();
        tokio::time::timeout(WAIT, self.host.stop_all())
            .await
            .unwrap();
    }
}

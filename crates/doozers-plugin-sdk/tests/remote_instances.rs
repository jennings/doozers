//! One remote channel plugin serving several instances (`ChannelPlugin::serve_remote`): a core
//! opens one connection per instance, and each connection has its own channel, events, and blobs.
//! The state of an instance belongs to the key the core gives it, not to a connection: it survives
//! the connection, and a newer connection for the key takes it over.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use doozers_plugin_sdk::doozers_types::{
    Channel, ChannelEvent, ChannelInfo, ConversationId, ConversationKind, ConversationRef, EventId,
    InboundMessage, MessageId, NativeId, OutboundMessage, OutputMode, Result,
};
use doozers_plugin_sdk::{
    Blobs, ChannelPlugin, Configure, RemoteAuth, RemoteServer, async_trait, instance_data_dir,
};
use doozers_proto::channel::v1::channel_service_client::ChannelServiceClient;
use doozers_proto::channel::v1::{
    EventAck, EventsRequest, EventsResponse, SendRequest, channel_event, events_request,
    send_request,
};
use doozers_proto::plugin::v1::plugin_service_client::PluginServiceClient;
use doozers_proto::plugin::v1::{
    ConfigureRequest, DescribeRequest, GetBlobRequest, ShutdownRequest,
};
use futures::stream::{self, BoxStream, StreamExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::metadata::MetadataValue;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel as GrpcChannel, Endpoint};
use tonic::{Code, Streaming};

const WAIT: Duration = Duration::from_secs(10);

/// What the tagged channels did, in order.
#[derive(Default)]
struct Probe {
    /// `configure:<tag>` when `configure` ran, `drop:<tag>` when a channel was dropped.
    log: Mutex<Vec<String>>,
    /// What a `configure` of a config with `block` waits for.
    release: tokio::sync::Notify,
}

impl Probe {
    fn record(&self, what: String) {
        self.log.lock().unwrap().push(what);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn dropped(&self) -> Vec<String> {
        self.log()
            .iter()
            .filter_map(|entry| entry.strip_prefix("drop:"))
            .map(str::to_owned)
            .collect()
    }
}

/// A channel built from `{"tag": ..., "hello": ...}`. Unless `hello` is false, its one event
/// carries an attachment with the tag as its bytes, and has the id `hello-<tag>`. It answers a
/// send with a message id naming the tag. Each `configure` appends the tag to `visits` in its data
/// directory.
struct Tagged {
    info: ChannelInfo,
    tag: String,
    hello: bool,
    blobs: Blobs,
    probe: Arc<Probe>,
}

impl Drop for Tagged {
    fn drop(&mut self) {
        self.probe.record(format!("drop:{}", self.tag));
    }
}

#[async_trait]
impl Channel for Tagged {
    fn info(&self) -> &ChannelInfo {
        &self.info
    }

    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
        if !self.hello {
            return Ok(stream::pending().boxed());
        }
        let media = self
            .blobs
            .put(self.tag.as_bytes(), "text/plain", None)
            .await?;
        let event = ChannelEvent::Message {
            id: EventId::new(format!("hello-{}", self.tag))?,
            message: InboundMessage {
                conversation: ConversationRef {
                    id: ConversationId::new("room")?,
                    kind: ConversationKind::Direct,
                    title: None,
                },
                sender: NativeId::new("alice")?,
                sender_aliases: vec![],
                sender_authenticated: true,
                sender_display_name: None,
                text: self.tag.clone(),
                attachments: vec![media],
                message_id: None,
                reply_to: None,
                sent_at: None,
            },
        };
        Ok(stream::once(async { Ok(event) })
            .chain(stream::pending())
            .boxed())
    }

    async fn ack(&self, _event: &EventId) -> Result<()> {
        Ok(())
    }

    async fn send(&self, _msg: OutboundMessage) -> Result<MessageId> {
        Ok(MessageId::new(format!("sent-by-{}", self.tag))?)
    }
}

/// A running remote plugin that builds [`Tagged`] channels.
struct Plugin {
    data: tempfile::TempDir,
    addr: SocketAddr,
    stop: CancellationToken,
    task: JoinHandle<std::io::Result<()>>,
    probe: Arc<Probe>,
}

impl Plugin {
    async fn start() -> Self {
        Self::start_in(tempfile::tempdir().unwrap()).await
    }

    /// Starts the plugin on the data directory `data/state`, which may have things in it.
    async fn start_in(data: tempfile::TempDir) -> Self {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Config {
            tag: String,
            #[serde(default = "yes")]
            hello: bool,
            #[serde(default)]
            block: bool,
        }
        fn yes() -> bool {
            true
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stop = CancellationToken::new();
        let server = RemoteServer::new(
            listener,
            data.path().join("state"),
            RemoteAuth::Bearer("s3cret".into()),
        )
        .shutdown_on(stop.clone().cancelled_owned());
        let addr = server.local_addr().unwrap();
        let probe = Arc::new(Probe::default());
        let configure_probe = Arc::clone(&probe);
        let task = tokio::spawn(ChannelPlugin::new("tagged", "1.0.0").serve_remote(
            server,
            move |ctx: Configure| {
                let probe = Arc::clone(&configure_probe);
                async move {
                    let config: Config = ctx.parse_config()?;
                    probe.record(format!("configure:{}", config.tag));
                    if config.block {
                        probe.release.notified().await;
                    }
                    let visits = ctx.data_dir().join("visits");
                    let seen = std::fs::read_to_string(&visits).unwrap_or_default();
                    std::fs::write(&visits, format!("{seen}{}\n", config.tag))
                        .map_err(doozers_plugin_sdk::doozers_types::Error::other)?;
                    Ok(Tagged {
                        info: ChannelInfo {
                            identity_namespace: format!("tagged:{}", config.tag),
                            output: OutputMode::Blocks,
                            can_initiate: false,
                        },
                        tag: config.tag,
                        hello: config.hello,
                        blobs: ctx.blobs().clone(),
                        probe,
                    })
                }
            },
        ));
        Self {
            data,
            addr,
            stop,
            task,
            probe,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.data.path().join("state")
    }

    /// Where the instance with `key` keeps its state.
    fn dir(&self, key: &[u8]) -> PathBuf {
        instance_data_dir(&self.state_dir(), key)
    }

    /// The unacked events the instance with `key` has on disk.
    fn spooled(&self, key: &[u8]) -> usize {
        std::fs::read_dir(self.dir(key).join("doozers-sdk/events")).map_or(0, Iterator::count)
    }

    /// The names in the plugin's `instances/` directory.
    fn instance_dirs(&self) -> Vec<String> {
        names(&self.state_dir().join("instances"))
    }

    /// How many connections that sent no key have a data directory now.
    fn connection_dirs(&self) -> usize {
        names(&self.state_dir().join("connections")).len()
    }

    /// Stops it, and returns what the channels did and the data directory, which stays until it is
    /// dropped.
    async fn stop(self) -> (Arc<Probe>, tempfile::TempDir) {
        self.stop.cancel();
        tokio::time::timeout(WAIT, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        (self.probe, self.data)
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[derive(Clone)]
struct Bearer;

impl Interceptor for Bearer {
    fn call(&mut self, mut request: tonic::Request<()>) -> tonic::Result<tonic::Request<()>> {
        let value: MetadataValue<_> = "Bearer s3cret".parse().unwrap();
        request.metadata_mut().insert("authorization", value);
        Ok(request)
    }
}

/// A core's connection to a plugin: both clients share the one connection, which closes when this
/// is dropped.
struct Core {
    plugin: PluginServiceClient<InterceptedService<GrpcChannel, Bearer>>,
    channel: ChannelServiceClient<InterceptedService<GrpcChannel, Bearer>>,
    /// The senders of the acks of the `Events` calls: dropping them ends those requests, as a
    /// core that goes away does.
    acks: Vec<futures::channel::mpsc::UnboundedSender<EventsRequest>>,
}

impl Core {
    async fn connect(addr: SocketAddr) -> Self {
        let channel = Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            plugin: PluginServiceClient::with_interceptor(channel.clone(), Bearer),
            channel: ChannelServiceClient::with_interceptor(channel, Bearer),
            acks: Vec::new(),
        }
    }

    /// `Configure` the instance whose key is the tag's bytes, with `{"tag": tag}`.
    async fn configure(&mut self, tag: &str) -> std::result::Result<String, Code> {
        self.configure_as(tag.as_bytes(), tag, true).await
    }

    /// `Configure` with `key`, as the instance `instance-<tag>`, with `{"tag": tag, "hello":
    /// hello}`.
    async fn configure_as(
        &mut self,
        key: &[u8],
        tag: &str,
        hello: bool,
    ) -> std::result::Result<String, Code> {
        let configured = self
            .plugin
            .configure(ConfigureRequest {
                instance: format!("instance-{tag}"),
                config_json: format!(r#"{{"tag": "{tag}", "hello": {hello}}}"#),
                instance_key: key.to_vec(),
            })
            .await
            .map_err(|status| status.code())?;
        Ok(configured.into_inner().identity_namespace)
    }

    async fn events(&mut self) -> Streaming<EventsResponse> {
        let (acks, requests) = futures::channel::mpsc::unbounded();
        self.acks.push(acks);
        self.channel.events(requests).await.unwrap().into_inner()
    }

    /// Acks `event_id` on the latest `Events` call.
    fn ack(&self, event_id: &str) {
        self.acks
            .last()
            .unwrap()
            .unbounded_send(EventsRequest {
                request: Some(events_request::Request::Ack(EventAck {
                    event_id: event_id.into(),
                })),
            })
            .unwrap();
    }

    /// The id, the text, and the attachment's id of the next event.
    async fn next_event(events: &mut Streaming<EventsResponse>) -> (String, String, String) {
        let response = tokio::time::timeout(WAIT, events.message())
            .await
            .expect("an event in time")
            .unwrap()
            .expect("the stream is open");
        let event = response.event.unwrap();
        let Some(channel_event::Event::Message(message)) = event.event else {
            panic!("not a message");
        };
        (
            event.event_id,
            message.text,
            message.attachments[0].id.clone(),
        )
    }

    async fn send(&mut self) -> std::result::Result<String, Code> {
        let sent = self
            .channel
            .send(SendRequest {
                target: Some(send_request::Target::ConversationId("room".into())),
                markdown: "hi".into(),
                attachments: vec![],
                reply_to: None,
            })
            .await
            .map_err(|status| status.code())?;
        Ok(sent.into_inner().message_id)
    }

    async fn get_blob(&mut self, id: &str) -> std::result::Result<(), Code> {
        let mut blob = self
            .plugin
            .get_blob(GetBlobRequest { id: id.into() })
            .await
            .map_err(|status| status.code())?
            .into_inner();
        while blob
            .message()
            .await
            .map_err(|status| status.code())?
            .is_some()
        {}
        Ok(())
    }
}

/// Waits until `done` holds.
async fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether `events` stays open and silent for a moment.
async fn stays_quiet(events: &mut Streaming<EventsResponse>) -> bool {
    tokio::time::timeout(Duration::from_millis(300), events.message())
        .await
        .is_err()
}

fn visits(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("visits")).unwrap_or_default()
}

#[tokio::test]
async fn two_instances_with_different_settings_share_one_server() {
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    assert_eq!(a.configure("a").await.as_deref(), Ok("tagged:a"));
    assert_eq!(b.configure("b").await.as_deref(), Ok("tagged:b"));

    // Each answers with its own settings.
    assert_eq!(a.send().await.as_deref(), Ok("sent-by-a"));
    assert_eq!(b.send().await.as_deref(), Ok("sent-by-b"));

    // Each has its own event stream and its own blobs: an instance can't fetch another's.
    let (mut a_events, mut b_events) = (a.events().await, b.events().await);
    let (_, a_text, a_blob) = Core::next_event(&mut a_events).await;
    let (_, b_text, b_blob) = Core::next_event(&mut b_events).await;
    assert_eq!((a_text.as_str(), b_text.as_str()), ("a", "b"));
    assert_ne!(a_blob, b_blob);
    assert_eq!(a.get_blob(&a_blob).await, Ok(()));
    assert_eq!(b.get_blob(&b_blob).await, Ok(()));
    assert_eq!(a.get_blob(&b_blob).await, Err(Code::NotFound));
    assert_eq!(b.get_blob(&a_blob).await, Err(Code::NotFound));

    // Each has a data directory of its own, named by its key.
    assert_ne!(plugin.dir(b"a"), plugin.dir(b"b"));
    assert_eq!(visits(&plugin.dir(b"a")), "a\n");
    assert_eq!(visits(&plugin.dir(b"b")), "b\n");
    assert_eq!(plugin.instance_dirs().len(), 2);
    assert_eq!(plugin.connection_dirs(), 0);

    // A connection configures one instance.
    assert_eq!(b.configure("b").await, Err(Code::FailedPrecondition));
    assert_eq!(plugin.probe.log(), ["configure:a", "configure:b"]);
    plugin.stop().await;
}

#[tokio::test]
async fn one_instances_unread_backlog_does_not_hold_up_another() {
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    a.configure("a").await.unwrap();
    b.configure("b").await.unwrap();

    // a's stream is open and its event is never read; b's reads fine.
    let _unread = a.events().await;
    let mut b_events = b.events().await;
    assert_eq!(Core::next_event(&mut b_events).await.1, "b");
    plugin.stop().await;
}

#[tokio::test]
async fn closing_one_connection_ends_its_channel_but_keeps_its_state_and_leaves_the_other_working()
{
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    a.configure("a").await.unwrap();
    b.configure("b").await.unwrap();
    let mut a_events = a.events().await;
    let mut b_events = b.events().await;
    Core::next_event(&mut a_events).await;
    let (_, _, b_blob) = Core::next_event(&mut b_events).await;

    drop((a, a_events));
    until("a's channel to be dropped", || {
        plugin.probe.dropped() == ["a"]
    })
    .await;
    // What the instance has stays for its next connection.
    assert_eq!(visits(&plugin.dir(b"a")), "a\n");
    assert_eq!(plugin.spooled(b"a"), 1);

    // b was not disturbed: it sends, serves its blobs, and its event stream is still open.
    assert_eq!(b.send().await.as_deref(), Ok("sent-by-b"));
    assert_eq!(b.get_blob(&b_blob).await, Ok(()));
    assert!(stays_quiet(&mut b_events).await);
    assert_eq!(plugin.probe.dropped(), ["a"]);

    drop((b, b_events));
    until("b's channel to be dropped", || {
        plugin.probe.dropped() == ["a", "b"]
    })
    .await;
    plugin.stop().await;
}

#[tokio::test]
async fn a_connection_that_only_describes_disturbs_no_instance_and_makes_no_state() {
    let plugin = Plugin::start().await;
    let mut instance = Core::connect(plugin.addr).await;
    instance.configure("a").await.unwrap();
    let mut events = instance.events().await;
    Core::next_event(&mut events).await;

    // The core asks the plugin what it is, says it is disconnecting, and goes.
    let mut probing = Core::connect(plugin.addr).await;
    let described = probing
        .plugin
        .describe(DescribeRequest::default())
        .await
        .unwrap();
    assert_eq!(described.into_inner().name, "tagged");
    probing
        .plugin
        .shutdown(ShutdownRequest::default())
        .await
        .unwrap();
    drop(probing);

    assert_eq!(instance.send().await.as_deref(), Ok("sent-by-a"));
    assert!(stays_quiet(&mut events).await);
    assert_eq!(plugin.probe.log(), ["configure:a"]);
    // The probe made nothing: only the instance has a directory.
    assert_eq!(plugin.instance_dirs().len(), 1);
    assert_eq!(plugin.connection_dirs(), 0);
    plugin.stop().await;
}

#[tokio::test]
async fn a_connection_that_never_configures_makes_no_state() {
    let plugin = Plugin::start().await;
    let channel = Endpoint::from_shared(format!("http://{}", plugin.addr))
        .unwrap()
        .connect()
        .await
        .unwrap();

    // Nobody who can't authenticate gets anything made for them: the call is refused first.
    let mut anonymous = PluginServiceClient::new(channel.clone());
    let status = anonymous
        .configure(ConfigureRequest {
            instance: "x".into(),
            config_json: r#"{"tag": "x"}"#.into(),
            instance_key: b"x".to_vec(),
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unauthenticated);

    // One who can, and doesn't configure, has nothing made either.
    let mut core = Core::connect(plugin.addr).await;
    core.plugin
        .describe(DescribeRequest::default())
        .await
        .unwrap();
    assert_eq!(core.send().await, Err(Code::FailedPrecondition));
    assert_eq!(
        core.get_blob("0".repeat(64).as_str()).await,
        Err(Code::FailedPrecondition)
    );
    assert!(plugin.instance_dirs().is_empty());
    assert_eq!(plugin.connection_dirs(), 0);
    plugin.stop().await;
}

#[tokio::test]
async fn a_remote_plugins_core_reconnecting_gets_the_unacked_events_again() {
    let plugin = Plugin::start().await;
    let mut first = Core::connect(plugin.addr).await;
    first.configure_as(b"key", "a", true).await.unwrap();
    let mut events = first.events().await;
    let (id, text, blob) = Core::next_event(&mut events).await;
    assert_eq!((id.as_str(), text.as_str()), ("hello-a", "a"));
    // The core goes away without acking.
    drop((first, events));
    until("the first channel to be dropped", || {
        plugin.probe.dropped() == ["a"]
    })
    .await;
    assert_eq!(plugin.spooled(b"key"), 1);

    // The same instance connects again with new settings. Its new channel has an event of its
    // own, and the one the core hadn't acked comes first: the spool has it, and so has the blob it
    // names.
    let mut second = Core::connect(plugin.addr).await;
    assert_eq!(
        second.configure_as(b"key", "a2", true).await.as_deref(),
        Ok("tagged:a2")
    );
    assert_eq!(second.send().await.as_deref(), Ok("sent-by-a2"));
    let mut events = second.events().await;
    let (again, text, again_blob) = Core::next_event(&mut events).await;
    assert_eq!(
        (again, text, again_blob.as_str()),
        (id, "a".into(), blob.as_str())
    );
    let (new_id, new_text, _) = Core::next_event(&mut events).await;
    assert_eq!((new_id.as_str(), new_text.as_str()), ("hello-a2", "a2"));
    assert_eq!(second.get_blob(&blob).await, Ok(()));
    assert!(stays_quiet(&mut events).await, "each once");
    // The data directory is the one the first channel had.
    assert_eq!(visits(&plugin.dir(b"key")), "a\na2\n");

    // Acked, they are gone for good: the next connection has nothing to resend.
    second.ack("hello-a");
    second.ack("hello-a2");
    until("the acks to reach the spool", || {
        plugin.spooled(b"key") == 0
    })
    .await;
    drop((second, events));
    until("the second channel to be dropped", || {
        plugin.probe.dropped() == ["a", "a2"]
    })
    .await;
    let mut third = Core::connect(plugin.addr).await;
    third.configure_as(b"key", "a3", false).await.unwrap();
    let mut events = third.events().await;
    assert!(stays_quiet(&mut events).await);
    assert_eq!(third.get_blob(&blob).await, Err(Code::NotFound));
    plugin.stop().await;
}

#[tokio::test]
async fn an_instance_with_another_key_sees_none_of_the_first_ones_state() {
    let plugin = Plugin::start().await;
    let mut first = Core::connect(plugin.addr).await;
    first.configure_as(b"one", "same", true).await.unwrap();
    let mut events = first.events().await;
    let (_, _, blob) = Core::next_event(&mut events).await;
    drop((first, events));
    until("the first channel to be dropped", || {
        plugin.probe.dropped() == ["same"]
    })
    .await;

    // The same name and settings under another key: nothing carries over.
    let mut other = Core::connect(plugin.addr).await;
    other.configure_as(b"two", "same", false).await.unwrap();
    assert_eq!(visits(&plugin.dir(b"two")), "same\n");
    assert_ne!(plugin.dir(b"one"), plugin.dir(b"two"));
    assert_eq!(plugin.spooled(b"two"), 0);
    let mut events = other.events().await;
    assert!(stays_quiet(&mut events).await);
    assert_eq!(other.get_blob(&blob).await, Err(Code::NotFound));

    // And the first one's state is as it was.
    assert_eq!(visits(&plugin.dir(b"one")), "same\n");
    assert_eq!(plugin.spooled(b"one"), 1);
    plugin.stop().await;
}

#[tokio::test]
async fn a_newer_connection_takes_over_an_instance_whose_old_one_is_still_open() {
    let plugin = Plugin::start().await;
    let mut old = Core::connect(plugin.addr).await;
    old.configure_as(b"key", "a", true).await.unwrap();
    let mut old_events = old.events().await;
    let (id, _, _) = Core::next_event(&mut old_events).await;

    // The core's old connection is half open, and it connects again. The plugin closes the old
    // one, and its channel is gone before the new one's `configure` runs.
    let mut new = Core::connect(plugin.addr).await;
    assert_eq!(
        new.configure_as(b"key", "a2", false).await.as_deref(),
        Ok("tagged:a2")
    );
    assert_eq!(
        plugin.probe.log(),
        ["configure:a", "drop:a", "configure:a2"]
    );

    // The old connection is closed.
    let ended = tokio::time::timeout(WAIT, old_events.message())
        .await
        .unwrap();
    assert!(!matches!(ended, Ok(Some(_))), "{ended:?}");
    assert!(old.send().await.is_err());

    // The new one serves the instance, with the event the old one hadn't had acked, once.
    let mut events = new.events().await;
    assert_eq!(Core::next_event(&mut events).await.0, id);
    assert!(stays_quiet(&mut events).await);
    assert_eq!(plugin.spooled(b"key"), 1);
    assert_eq!(new.send().await.as_deref(), Ok("sent-by-a2"));
    assert_eq!(visits(&plugin.dir(b"key")), "a\na2\n");
    assert_eq!(plugin.probe.dropped(), ["a"]);
    plugin.stop().await;
}

#[tokio::test]
async fn a_takeover_while_the_old_configure_is_still_running_leaves_one_channel() {
    let plugin = Plugin::start().await;
    let old = Core::connect(plugin.addr).await;
    // The old connection's `configure` runs until the test lets it go.
    let mut old_plugin = old.plugin.clone();
    let configuring = tokio::spawn(async move {
        old_plugin
            .configure(ConfigureRequest {
                instance: "instance-a".into(),
                config_json: r#"{"tag": "a", "block": true}"#.into(),
                instance_key: b"key".to_vec(),
            })
            .await
            .map(|_| ())
            .map_err(|status| status.code())
    });
    until("the old configure to start", || {
        plugin.probe.log() == ["configure:a"]
    })
    .await;

    // The same instance connects again. It waits for the old connection, which is told to go.
    let mut new = Core::connect(plugin.addr).await;
    let takeover = tokio::spawn({
        let mut new_plugin = new.plugin.clone();
        async move {
            new_plugin
                .configure(ConfigureRequest {
                    instance: "instance-a2".into(),
                    config_json: r#"{"tag": "a2", "hello": false}"#.into(),
                    instance_key: b"key".to_vec(),
                })
                .await
                .map(|response| response.into_inner().identity_namespace)
                .map_err(|status| status.code())
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !takeover.is_finished(),
        "the old configure still holds the instance"
    );

    // The old configure finishes. Its channel is dropped, not served, and only then does the new
    // one configure.
    plugin.probe.release.notify_one();
    let namespace = tokio::time::timeout(WAIT, takeover).await.unwrap().unwrap();
    assert_eq!(namespace.as_deref(), Ok("tagged:a2"));
    assert!(
        tokio::time::timeout(WAIT, configuring)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        plugin.probe.log(),
        ["configure:a", "drop:a", "configure:a2"]
    );
    assert_eq!(new.send().await.as_deref(), Ok("sent-by-a2"));
    // The old configure made the directory and gave it up with the instance, so only the new
    // channel's visit is there.
    assert_eq!(visits(&plugin.dir(b"key")), "a2\n");
    assert_eq!(plugin.probe.dropped(), ["a"]);
    plugin.stop().await;
}

#[tokio::test]
async fn a_connection_with_no_key_gets_a_directory_that_goes_with_it() {
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    // An older core sends no key: two such connections are two instances, and neither takes the
    // other over.
    a.configure_as(b"", "a", true).await.unwrap();
    b.configure_as(b"", "b", true).await.unwrap();
    assert_eq!(plugin.connection_dirs(), 2);
    assert!(plugin.instance_dirs().is_empty());
    assert_eq!(a.send().await.as_deref(), Ok("sent-by-a"));
    assert_eq!(b.send().await.as_deref(), Ok("sent-by-b"));
    assert!(plugin.probe.dropped().is_empty());

    drop(a);
    until("a's directory to be deleted", || {
        plugin.connection_dirs() == 1
    })
    .await;
    assert_eq!(b.send().await.as_deref(), Ok("sent-by-b"));
    drop(b);
    until("b's directory to be deleted", || {
        plugin.connection_dirs() == 0
    })
    .await;
    assert!(plugin.instance_dirs().is_empty());
    plugin.stop().await;
}

#[tokio::test]
async fn forget_deletes_the_state_of_a_removed_instance_and_a_plain_shutdown_keeps_it() {
    let plugin = Plugin::start().await;
    let mut kept = Core::connect(plugin.addr).await;
    let mut removed = Core::connect(plugin.addr).await;
    kept.configure("kept").await.unwrap();
    removed.configure("removed").await.unwrap();
    for core in [&mut kept, &mut removed] {
        let mut events = core.events().await;
        Core::next_event(&mut events).await;
    }

    // Disconnecting only closes the connection.
    kept.plugin
        .shutdown(ShutdownRequest::default())
        .await
        .unwrap();
    drop(kept);
    // The core removed the other instance.
    removed
        .plugin
        .shutdown(ShutdownRequest { forget: true })
        .await
        .unwrap();
    drop(removed);
    until("both channels to be dropped", || {
        plugin.probe.dropped().len() == 2
    })
    .await;
    until("the removed instance's state to be deleted", || {
        !plugin.dir(b"removed").exists()
    })
    .await;
    assert_eq!(visits(&plugin.dir(b"kept")), "kept\n");
    assert_eq!(plugin.spooled(b"kept"), 1);
    assert_eq!(plugin.instance_dirs().len(), 1);
    plugin.stop().await;
}

#[tokio::test]
async fn stopping_the_plugin_ends_every_channel_and_keeps_every_instances_state() {
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    a.configure("a").await.unwrap();
    b.configure("b").await.unwrap();
    let _held = (a.events().await, b.events().await);
    let (a_dir, b_dir) = (plugin.dir(b"a"), plugin.dir(b"b"));
    let state = plugin.state_dir();
    let (probe, _data) = plugin.stop().await;
    let mut dropped = probe.dropped();
    dropped.sort();
    assert_eq!(dropped, ["a", "b"]);
    assert!(a_dir.is_dir() && b_dir.is_dir());
    assert!(names(&state.join("connections")).is_empty());
}

#[tokio::test]
async fn startup_deletes_what_a_crash_left_for_keyless_connections_and_what_nothing_has_used() {
    let data = tempfile::tempdir().unwrap();
    let state = data.path().join("state");
    // What a crash left for a connection that sent no key.
    let leftover = state.join("connections/7/doozers-sdk/events");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("1.pb"), b"stale").unwrap();
    // Two instances' state: one used 31 days ago, one used yesterday.
    let marked = |key: &[u8], days: u64| {
        let dir = instance_data_dir(&state, key);
        std::fs::create_dir_all(dir.join("doozers-sdk")).unwrap();
        let marker = dir.join("doozers-sdk/last-used");
        std::fs::write(&marker, "").unwrap();
        std::fs::File::options()
            .write(true)
            .open(marker)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
            .unwrap();
        dir
    };
    let (unused, recent) = (marked(b"unused", 31), marked(b"recent", 1));

    let plugin = Plugin::start_in(data).await;
    let mut core = Core::connect(plugin.addr).await;
    core.plugin
        .describe(DescribeRequest::default())
        .await
        .unwrap();
    until("the sweep", || !unused.exists()).await;
    assert!(!plugin.state_dir().join("connections/7").exists());
    assert!(recent.is_dir());
    plugin.stop().await;
}

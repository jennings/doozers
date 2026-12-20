//! One remote channel plugin serving several instances (`ChannelPlugin::serve_remote`): a core
//! opens one connection per instance, and each connection has its own channel, events, blobs, and
//! data directory.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use doozers_plugin_sdk::doozers_types::{
    Channel, ChannelEvent, ChannelInfo, ConversationId, ConversationKind, ConversationRef, EventId,
    InboundMessage, MessageId, NativeId, OutboundMessage, OutputMode, Result,
};
use doozers_plugin_sdk::{Blobs, ChannelPlugin, Configure, RemoteAuth, RemoteServer, async_trait};
use doozers_proto::channel::v1::channel_service_client::ChannelServiceClient;
use doozers_proto::channel::v1::{
    EventsRequest, EventsResponse, SendRequest, channel_event, send_request,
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

/// What the tagged channels did.
#[derive(Default)]
struct Probe {
    /// How many times `configure` ran.
    configured: AtomicUsize,
    /// The data directory each channel was given, by tag.
    data_dirs: Mutex<Vec<(String, PathBuf)>>,
    /// The tags of the channels that have been dropped, in order.
    dropped: Mutex<Vec<String>>,
}

impl Probe {
    fn dropped(&self) -> Vec<String> {
        self.dropped.lock().unwrap().clone()
    }

    fn data_dir(&self, tag: &str) -> PathBuf {
        let dirs = self.data_dirs.lock().unwrap();
        dirs.iter().find(|(t, _)| t == tag).unwrap().1.clone()
    }
}

/// A channel built from `{"tag": ...}`: its one event carries an attachment with the tag as its
/// bytes, and it answers a send with a message id naming the tag.
struct Tagged {
    info: ChannelInfo,
    tag: String,
    blobs: Blobs,
    probe: Arc<Probe>,
}

impl Drop for Tagged {
    fn drop(&mut self) {
        self.probe.dropped.lock().unwrap().push(self.tag.clone());
    }
}

#[async_trait]
impl Channel for Tagged {
    fn info(&self) -> &ChannelInfo {
        &self.info
    }

    async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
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
    _data: tempfile::TempDir,
    addr: SocketAddr,
    stop: CancellationToken,
    task: JoinHandle<std::io::Result<()>>,
    probe: Arc<Probe>,
}

impl Plugin {
    async fn start() -> Self {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Config {
            tag: String,
        }
        let data = tempfile::tempdir().unwrap();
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
                    probe.configured.fetch_add(1, Ordering::SeqCst);
                    probe
                        .data_dirs
                        .lock()
                        .unwrap()
                        .push((config.tag.clone(), ctx.data_dir().to_owned()));
                    Ok(Tagged {
                        info: ChannelInfo {
                            identity_namespace: format!("tagged:{}", config.tag),
                            output: OutputMode::Blocks,
                            can_initiate: false,
                        },
                        tag: config.tag,
                        blobs: ctx.blobs().clone(),
                        probe,
                    })
                }
            },
        ));
        Self {
            _data: data,
            addr,
            stop,
            task,
            probe,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self._data.path().join("state")
    }

    /// How many connections have a data directory now.
    fn connection_dirs(&self) -> usize {
        std::fs::read_dir(self.state_dir().join("connections"))
            .unwrap()
            .count()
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
        (self.probe, self._data)
    }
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

    /// `Configure` with `{"tag": tag}`, as the instance `instance-<tag>`.
    async fn configure(&mut self, tag: &str) -> std::result::Result<String, Code> {
        let configured = self
            .plugin
            .configure(ConfigureRequest {
                instance: format!("instance-{tag}"),
                config_json: format!(r#"{{"tag": "{tag}"}}"#),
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

    /// The text and the attachment's id of the next event.
    async fn next_event(events: &mut Streaming<EventsResponse>) -> (String, String) {
        let response = tokio::time::timeout(WAIT, events.message())
            .await
            .expect("an event in time")
            .unwrap()
            .expect("the stream is open");
        let Some(channel_event::Event::Message(message)) = response.event.unwrap().event else {
            panic!("not a message");
        };
        (message.text, message.attachments[0].id.clone())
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
    let (a_text, a_blob) = Core::next_event(&mut a_events).await;
    let (b_text, b_blob) = Core::next_event(&mut b_events).await;
    assert_eq!((a_text.as_str(), b_text.as_str()), ("a", "b"));
    assert_ne!(a_blob, b_blob);
    assert_eq!(a.get_blob(&a_blob).await, Ok(()));
    assert_eq!(b.get_blob(&b_blob).await, Ok(()));
    assert_eq!(a.get_blob(&b_blob).await, Err(Code::NotFound));
    assert_eq!(b.get_blob(&a_blob).await, Err(Code::NotFound));

    // Each has a data directory of its own.
    assert_ne!(plugin.probe.data_dir("a"), plugin.probe.data_dir("b"));
    assert_eq!(plugin.connection_dirs(), 2);

    // A connection configures one instance.
    assert_eq!(b.configure("b").await, Err(Code::FailedPrecondition));
    assert_eq!(plugin.probe.configured.load(Ordering::SeqCst), 2);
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
    assert_eq!(Core::next_event(&mut b_events).await.0, "b");
    plugin.stop().await;
}

#[tokio::test]
async fn closing_one_connection_ends_its_instance_and_leaves_the_other_working() {
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    a.configure("a").await.unwrap();
    b.configure("b").await.unwrap();
    let mut a_events = a.events().await;
    let mut b_events = b.events().await;
    Core::next_event(&mut a_events).await;
    let (_, b_blob) = Core::next_event(&mut b_events).await;
    let a_dir = plugin.probe.data_dir("a");
    assert!(a_dir.exists());

    drop((a, a_events));
    until("a's channel to be dropped", || {
        plugin.probe.dropped() == ["a"]
    })
    .await;
    until("a's data directory to be deleted", || !a_dir.exists()).await;
    assert_eq!(plugin.connection_dirs(), 1);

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
async fn a_connection_that_only_describes_disturbs_no_instance() {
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
    probing.plugin.shutdown(ShutdownRequest {}).await.unwrap();
    drop(probing);
    until("the probe's directory to be deleted", || {
        plugin.connection_dirs() == 1
    })
    .await;

    assert_eq!(instance.send().await.as_deref(), Ok("sent-by-a"));
    assert!(stays_quiet(&mut events).await);
    assert_eq!(plugin.probe.configured.load(Ordering::SeqCst), 1);
    assert!(plugin.probe.dropped().is_empty());
    plugin.stop().await;
}

#[tokio::test]
async fn a_reconnect_configures_the_instance_again_with_nothing_from_before() {
    let plugin = Plugin::start().await;
    let mut first = Core::connect(plugin.addr).await;
    first.configure("a").await.unwrap();
    let mut events = first.events().await;
    let (_, old_blob) = Core::next_event(&mut events).await;
    drop((first, events));
    until("the first channel to be dropped", || {
        plugin.probe.dropped() == ["a"]
    })
    .await;

    // The same instance connects again and is configured again, with whatever settings it has
    // now. The plugin doesn't hold the old ones.
    let mut second = Core::connect(plugin.addr).await;
    assert_eq!(second.configure("a2").await.as_deref(), Ok("tagged:a2"));
    assert_eq!(plugin.probe.configured.load(Ordering::SeqCst), 2);
    assert_eq!(second.send().await.as_deref(), Ok("sent-by-a2"));

    // Nothing of the old connection is left: the new one has its own event and blobs, and its
    // data directory is another.
    let mut events = second.events().await;
    let (text, new_blob) = Core::next_event(&mut events).await;
    assert_eq!(text, "a2");
    assert_ne!(new_blob, old_blob);
    assert_eq!(second.get_blob(&old_blob).await, Err(Code::NotFound));
    assert_ne!(plugin.probe.data_dir("a"), plugin.probe.data_dir("a2"));
    plugin.stop().await;
}

#[tokio::test]
async fn stopping_the_plugin_ends_every_instance_and_leaves_no_state() {
    let plugin = Plugin::start().await;
    let mut a = Core::connect(plugin.addr).await;
    let mut b = Core::connect(plugin.addr).await;
    a.configure("a").await.unwrap();
    b.configure("b").await.unwrap();
    let _held = (a.events().await, b.events().await);
    let state = plugin.state_dir();
    let (probe, _data) = plugin.stop().await;
    let mut dropped = probe.dropped();
    dropped.sort();
    assert_eq!(dropped, ["a", "b"]);
    assert_eq!(
        std::fs::read_dir(state.join("connections"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn directories_left_by_a_crash_are_deleted_at_startup() {
    let data = tempfile::tempdir().unwrap();
    let leftover = data.path().join("state/connections/7/doozers-sdk/events");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("1.pb"), b"stale").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stop = CancellationToken::new();
    let server = RemoteServer::new(
        listener,
        data.path().join("state"),
        RemoteAuth::Bearer("s3cret".into()),
    )
    .shutdown_on(stop.clone().cancelled_owned());
    let addr = server.local_addr().unwrap();
    let task = tokio::spawn(ChannelPlugin::new("tagged", "1.0.0").serve_remote(
        server,
        |_: Configure| async {
            Err::<Tagged, _>(doozers_plugin_sdk::doozers_types::Error::other("unused"))
        },
    ));
    let mut core = Core::connect(addr).await;
    core.plugin
        .describe(DescribeRequest::default())
        .await
        .unwrap();
    assert!(!data.path().join("state/connections/7").exists());
    stop.cancel();
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

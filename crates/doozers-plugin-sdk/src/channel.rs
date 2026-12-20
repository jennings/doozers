//! Serving a [`Channel`] as `doozers.channel.v1.ChannelService` (PLAN section 8.5).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use doozers_proto::MAX_MESSAGE_SIZE;
use doozers_proto::channel::v1::channel_service_server::{
    self, ChannelService, ChannelServiceServer,
};
use doozers_proto::channel::v1::{
    ChannelCapabilities, EventsRequest, EventsResponse, SendRequest, SendResponse, events_request,
};
use doozers_proto::plugin::v1::{DescribeResponse, PluginKind, describe_response};
use doozers_types::{
    Channel, ChannelEvent, InstanceField, MediaId, OutputMode, Result, SendTarget,
};
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, StreamExt as _};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tonic::service::Routes;
use tonic::{Request, Response, Status, Streaming};
use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

use crate::base::{Grants, Kind, internal};
use crate::blobs::Blobs;
use crate::configure::Configure;
use crate::convert::fields::instance_field_to_proto;
use crate::convert::{
    event_to_proto, outbound_from_proto, output_mode_to_proto, status_from_error,
};
use crate::dirs::SdkDirs;
use crate::remote::RemoteServer;
use crate::run;
use crate::server::{self, Claim, Connection, DRAIN_TIMEOUT, Remote};
use crate::spool::Spool;

/// A channel plugin: what it reports in `Describe`, and how it builds its [`Channel`].
///
/// Call [`run`](ChannelPlugin::run) from `main`. It parses the plugin's command line: `socket` does
/// everything a launched plugin must do and returns when the plugin should exit, and `serve` runs
/// the plugin for its operator as a remote plugin.
///
/// ```no_run
/// use std::process::ExitCode;
///
/// use doozers_plugin_sdk::doozers_types::{
///     Channel, ChannelEvent, ChannelInfo, EventId, MessageId, OutboundMessage, OutputMode,
///     Result,
/// };
/// use doozers_plugin_sdk::{ChannelPlugin, Configure, async_trait};
/// use futures::stream::{self, BoxStream, StreamExt as _};
///
/// #[derive(serde::Deserialize)]
/// #[serde(deny_unknown_fields)]
/// struct Config {
///     network: String,
/// }
///
/// struct Example {
///     info: ChannelInfo,
/// }
///
/// #[async_trait]
/// impl Channel for Example {
///     fn info(&self) -> &ChannelInfo {
///         &self.info
///     }
///     async fn events(&self) -> Result<BoxStream<'static, Result<ChannelEvent>>> {
///         Ok(stream::pending().boxed())
///     }
///     async fn ack(&self, _event: &EventId) -> Result<()> {
///         Ok(())
///     }
///     async fn send(&self, msg: OutboundMessage) -> Result<MessageId> {
///         Ok(MessageId::new("1")?)
///     }
/// }
///
/// #[tokio::main]
/// async fn main() -> ExitCode {
///     ChannelPlugin::new("example", env!("CARGO_PKG_VERSION"))
///         .output(OutputMode::Blocks)
///         .run(|ctx: Configure| async move {
///             let config: Config = ctx.parse_config()?;
///             Ok(Example {
///                 info: ChannelInfo {
///                     identity_namespace: format!("example:{}", config.network),
///                     output: OutputMode::Blocks,
///                     can_initiate: false,
///                 },
///             })
///         })
///         .await
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ChannelPlugin {
    name: String,
    version: String,
    output: OutputMode,
    can_initiate: bool,
    requested_grants: Grants,
    instance_fields: Option<Vec<InstanceField>>,
}

impl ChannelPlugin {
    /// A channel plugin named `name`, the `<name>` in its binary's name `doozers-channel-<name>`,
    /// at `version` (usually `env!("CARGO_PKG_VERSION")`). It reports [`OutputMode::Blocks`], can't
    /// initiate conversations, and requests no grants until told otherwise.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            output: OutputMode::Blocks,
            can_initiate: false,
            requested_grants: Grants::default(),
            instance_fields: None,
        }
    }

    /// How the channel wants assistant output delivered. Must match the [`Channel::info`] of the
    /// channel `configure` builds.
    pub fn output(mut self, output: OutputMode) -> Self {
        self.output = output;
        self
    }

    /// Whether the channel can start a conversation with an identity
    /// ([`SendTarget::Recipient`]). Must match the [`Channel::info`] of the channel `configure`
    /// builds.
    pub fn can_initiate(mut self, can_initiate: bool) -> Self {
        self.can_initiate = can_initiate;
        self
    }

    /// Sandbox grants to suggest to the operator. Advisory only.
    pub fn requested_grants(mut self, grants: Grants) -> Self {
        self.requested_grants = grants;
        self
    }

    /// Declares the settings an instance of the channel has, reported in `Describe`: the web forms
    /// that create instances are built from them, and the core checks an instance's settings
    /// against them before it calls `configure` (PLAN section 8.2).
    ///
    /// The settings are the instance's `config` as a JSON object. A field's key is a name in it,
    /// or a dotted path to a name in a nested table (`imap.host`). The core refuses a setting that
    /// no field declares, a required field with no value, and a value of the wrong type, so the
    /// list must cover every key `configure` accepts. `configure` still validates what the fields
    /// can't say, such as a port range or a combination of settings.
    ///
    /// A plugin that never calls this declares nothing: the core then passes `configure` whatever
    /// the config holds. Declaring an empty list says the channel has no settings.
    ///
    /// Check the list with [`doozers_types::check_fields`] in a test: the core refuses to run a
    /// plugin whose declarations are malformed.
    pub fn instance_fields(mut self, fields: impl IntoIterator<Item = InstanceField>) -> Self {
        self.instance_fields = Some(fields.into_iter().collect());
        self
    }

    /// Runs the plugin until it should exit, and returns its exit status: return it from `main`.
    ///
    /// The SDK performs the launch handshake (PLAN section 7.4), serves `PluginService`,
    /// `grpc.health.v1.Health`, and `ChannelService` on fd 3, and calls `configure` when the core
    /// sends the instance config. Errors from `configure` go back to the core:
    /// [`Error::InvalidRequest`](doozers_types::Error::InvalidRequest) for a bad config, naming the
    /// key. A connection configures one channel: after a successful `Configure`, `configure`
    /// isn't called again, and another `Configure` fails with `FAILED_PRECONDITION`.
    ///
    /// It returns when the core asks the plugin to shut down or goes away (stdin closes), after
    /// giving open calls a few seconds to finish. Run by hand, it explains that it's a Doozers
    /// plugin and returns a failure status. Startup failures are printed to stderr.
    ///
    /// Call it first thing in `main`, before anything opens or closes file descriptors. It uses the
    /// ambient tokio runtime, which must enable I/O and timers (`#[tokio::main]` does).
    pub async fn serve<F, Fut, C>(self, configure: F) -> ExitCode
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C>> + Send + 'static,
        C: Channel + 'static,
    {
        let display_name = format!("doozers-channel-{}", self.name);
        let configure = configure_fn(configure);
        server::run(
            &display_name,
            Box::new(move |context| {
                let spool = Spool::open(Arc::clone(&context.dirs), context.blobs.clone())?;
                let opened = Opened {
                    data_dir: context.data_dir.clone(),
                    blobs: context.blobs.clone(),
                    spool: Arc::new(spool),
                };
                Ok(self.services(
                    configure,
                    Storage::Opened(opened),
                    context.health.clone(),
                    context.shutdown.clone(),
                ))
            }),
        )
        .await
    }

    /// Runs the plugin as a remote plugin (PLAN section 7.6) on `server`'s listener until its
    /// shutdown signal (`SIGINT` or `SIGTERM` by default), then gives open calls a few seconds to
    /// finish and returns.
    ///
    /// The services and `configure` work as with [`serve`](Self::serve), except that a remote
    /// plugin serves many cores' connections at once and builds a channel for each one. The core
    /// opens one connection per instance and sends it that instance's `Configure`, so each
    /// connection's channel has the settings of one instance, and its blobs are its own.
    ///
    /// The channel belongs to the connection and ends with it, but the instance's state doesn't.
    /// `Configure` carries a key the core gives the instance for life, and the SDK keeps the
    /// instance's spool, blobs, and [`Configure::data_dir`] under it, in
    /// `<data>/instances/<hex(sha256(key))>/` ([`instance_data_dir`](crate::instance_data_dir)).
    /// The next connection of the instance finds the files the last channel left, and the events
    /// the core hadn't acked, which are sent again (the core drops the ones it stored, by event
    /// id). A connection that configures a key another holds takes it over: the older connection
    /// is closed, and its channel is dropped and its tasks stopped before the new one's
    /// `configure` runs, so an instance has one channel at a time. A core that sends no key (an
    /// older one) gets a directory that is deleted with the connection.
    ///
    /// The state is deleted when the core removes the instance (`Shutdown` with `forget`, which
    /// it sends if it can reach the plugin), and when nothing has used it for 30 days. Until a
    /// connection configures, it has no state. `Shutdown` otherwise only ends the core's open
    /// `Events` stream: the core is disconnecting, and the plugin keeps serving other connections.
    ///
    /// All the connections live in one process. Anything the plugin keeps in statics, or shares
    /// between the channels it builds, is visible to every instance, and the plugin holds every
    /// connected instance's settings (secrets included) in memory.
    ///
    /// Unlike [`serve`](Self::serve), it doesn't need to run first in `main`, and several can
    /// run in one process (each with its own data directory).
    ///
    /// # Errors
    ///
    /// The data directory can't be opened, or the gRPC server failed.
    pub async fn serve_remote<F, Fut, C>(self, server: RemoteServer, configure: F) -> io::Result<()>
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C>> + Send + 'static,
        C: Channel + 'static,
    {
        let configure = configure_fn(configure);
        server::run_remote(
            server,
            Remote::PerConnection(Arc::new(move |connection| {
                let (health, shutdown) = (connection.health.clone(), connection.shutdown.clone());
                self.clone().services(
                    Arc::clone(&configure),
                    Storage::Keyed(connection),
                    health,
                    shutdown,
                )
            })),
        )
        .await
    }

    /// Runs the plugin as its command line says, and returns its exit status: return it from
    /// `main`. This is what a shipped plugin's `main` calls instead of [`serve`](Self::serve) or
    /// [`serve_remote`](Self::serve_remote).
    ///
    /// - `socket` is how Doozers launches the plugin: [`serve`](Self::serve). Run by hand, it
    ///   explains that it's a Doozers plugin.
    /// - `serve [options]` is a plugin its operator runs, for a core whose instance has an
    ///   `address`: [`serve_remote`](Self::serve_remote) on a TCP listener, with TLS if the
    ///   options give a certificate, and checking a static bearer token. The options are
    ///   `--listen`, `--data`, `--tls-cert`, `--tls-key`, `--token-file`, and `--no-auth`, or the
    ///   same as keys of a TOML file named by `--config` (a flag wins). The token is the
    ///   `DOOZERS_CHANNEL_<NAME>_TOKEN` environment variable (`<NAME>` is the plugin's name in
    ///   capitals, with `_` for anything but letters and digits) or `--token-file`, a file only
    ///   its owner can access; without either, `serve` refuses to start unless `--no-auth` says
    ///   to accept any caller. It prints `listening on <address>` to stdout once it listens.
    /// - Anything else prints the usage, to stdout for `--help` and to stderr for a mistake (and
    ///   exits with status 2).
    ///
    /// These options are transport only. The plugin's own settings reach `configure` in both
    /// modes, from the instance's `config` in the core's `doozers.toml`; `serve` has no file of its
    /// own for them.
    ///
    /// As with [`serve`](Self::serve), call it first thing in `main`, with tokio's runtime
    /// enabling I/O and timers.
    pub async fn run<F, Fut, C>(self, configure: F) -> ExitCode
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C>> + Send + 'static,
        C: Channel + 'static,
    {
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        self.run_with(&args, &|name| std::env::var_os(name), configure)
            .await
    }

    async fn run_with<F, Fut, C>(
        self,
        args: &[OsString],
        env: &dyn Fn(&str) -> Option<OsString>,
        configure: F,
    ) -> ExitCode
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C>> + Send + 'static,
        C: Channel + 'static,
    {
        let name = self.name.clone();
        run::run(
            doozers_types::Kind::Channel,
            &name,
            args,
            env,
            (self, configure),
            |(plugin, configure)| plugin.serve(configure),
            // A channel's settings come from the core, not from the file's `[config]`.
            |(plugin, configure), server, _| plugin.serve_remote(server, configure),
        )
        .await
    }

    fn services(
        self,
        configure: Arc<ConfigureFn>,
        storage: Storage,
        health: HealthReporter,
        shutdown: CancellationToken,
    ) -> (Arc<dyn Kind>, Routes) {
        let opened = OnceLock::new();
        if let Storage::Opened(state) = &storage {
            let _ = opened.set(state.clone());
        }
        let shared = Arc::new(Shared {
            meta: self,
            configure,
            storage,
            opened,
            health,
            shutdown,
            configure_lock: tokio::sync::Mutex::new(()),
            configured: Mutex::new(None),
            claim: Mutex::new(None),
            forget: AtomicBool::new(false),
            pump: tokio::sync::Mutex::new(None),
            tasks: TaskTracker::new(),
            aborts: Mutex::new(Vec::new()),
            stream: Mutex::new(CancellationToken::new()),
        });
        let service = ChannelServiceServer::new(ChannelServer(Arc::clone(&shared)))
            .max_decoding_message_size(MAX_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_MESSAGE_SIZE);
        (Arc::new(ChannelKind(shared)), Routes::new(service))
    }
}

type ConfigureFn = dyn Fn(Configure) -> BoxFuture<'static, Result<Arc<dyn Channel>>> + Send + Sync;

/// Boxes an author's `configure`.
fn configure_fn<F, Fut, C>(configure: F) -> Arc<ConfigureFn>
where
    F: Fn(Configure) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C>> + Send + 'static,
    C: Channel + 'static,
{
    Arc::new(move |context| {
        let built = configure(context);
        Box::pin(async move { Ok(Arc::new(built.await?) as Arc<dyn Channel>) })
    })
}

/// A connection's open state: the SDK's directories in the data directory, the blob store, and the
/// spool of events the core hasn't acked.
#[derive(Clone)]
struct Opened {
    /// What `Configure::data_dir` is.
    data_dir: PathBuf,
    blobs: Blobs,
    spool: Arc<Spool>,
}

/// When a connection's state opens.
enum Storage {
    /// Open already: a launched plugin's, in the data directory it was launched with.
    Opened(Opened),
    /// Opened by `Configure` in the directory of the instance key it carries: a connection of a
    /// remote plugin, which has no state until the core says which instance it is.
    Keyed(Connection),
}

/// State shared by the `Describe`/`Configure` half and `ChannelService`: one connection's.
struct Shared {
    meta: ChannelPlugin,
    configure: Arc<ConfigureFn>,
    storage: Storage,
    /// The state, once it's open and the connection is configured. Calls that need it before fail
    /// with `FAILED_PRECONDITION`.
    opened: OnceLock<Opened>,
    health: HealthReporter,
    /// Cancelled when the connection ends, or the plugin does.
    shutdown: CancellationToken,
    /// Serializes `Configure` calls.
    configure_lock: tokio::sync::Mutex<()>,
    /// The channel the connection's `Configure` built, until the connection ends.
    configured: Mutex<Option<Arc<dyn Channel>>>,
    /// The connection's right to its instance's state, for a remote plugin.
    claim: Mutex<Option<Claim>>,
    /// Whether the core said the instance is gone (`Shutdown` with `forget`).
    forget: AtomicBool,
    /// Moves events from the channel into the spool; started by the first `Events` call.
    pump: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// The pump and the tasks reading acks, which the end of the connection waits for.
    tasks: TaskTracker,
    /// What stops them if they don't end when told to.
    aborts: Mutex<Vec<AbortHandle>>,
    /// Cancels the current `Events` stream when a newer one opens.
    stream: Mutex<CancellationToken>,
}

/// Locks `mutex`. Nothing under these locks panics.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("never poisoned")
}

impl Shared {
    fn channel(&self) -> Result<Arc<dyn Channel>, Status> {
        lock(&self.configured)
            .clone()
            .ok_or_else(|| Status::failed_precondition("the plugin isn't configured yet"))
    }

    fn opened(&self) -> Result<&Opened, Status> {
        self.opened
            .get()
            .ok_or_else(|| Status::failed_precondition("the plugin isn't configured yet"))
    }

    /// Spawns a task of the connection: the end of the connection waits for it, and stops it if
    /// it doesn't end.
    fn spawn_task(&self, task: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        let handle = self.tasks.spawn(task);
        let mut aborts = lock(&self.aborts);
        aborts.retain(|abort| !abort.is_finished());
        aborts.push(handle.abort_handle());
        handle
    }

    /// Starts the pump unless it's running: on the first `Events` call, and again after the
    /// channel's stream ended.
    async fn ensure_pump(
        &self,
        channel: &Arc<dyn Channel>,
        spool: &Arc<Spool>,
    ) -> Result<(), Status> {
        let mut pump = self.pump.lock().await;
        if pump.as_ref().is_some_and(|task| !task.is_finished()) {
            return Ok(());
        }
        let events = channel.events().await.map_err(status_from_error)?;
        *pump = Some(self.spawn_task(pump_events(
            events,
            Arc::clone(spool),
            self.shutdown.clone(),
        )));
        Ok(())
    }

    /// A token for a new `Events` stream, cancelling the previous stream's.
    fn new_stream(&self) -> CancellationToken {
        let token = self.shutdown.child_token();
        let previous = std::mem::replace(&mut *lock(&self.stream), token.clone());
        previous.cancel();
        token
    }
}

/// The first retry delay after a failure in the pump; it doubles up to [`MAX_RETRY_DELAY`].
const FIRST_RETRY_DELAY: Duration = Duration::from_millis(100);
/// The longest retry delay in the pump.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);

/// The delay after `previous` (none: the first failure in a row).
fn next_delay(previous: Option<Duration>) -> Duration {
    previous.map_or(FIRST_RETRY_DELAY, |delay| (delay * 2).min(MAX_RETRY_DELAY))
}

/// The core's rule for the identity namespace of channel `name` (PLAN section 3.2): `name` itself
/// or `name:...`, every `:`-separated part non-empty and free of whitespace and control
/// characters. Checked here too so a plugin bug shows up at `Configure`, naming the plugin.
fn namespace_is_valid(name: &str, namespace: &str) -> bool {
    let owned = namespace
        .strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'));
    let well_formed = namespace
        .split(':')
        .all(|part| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control()));
    owned && well_formed && !name.is_empty()
}

/// Moves events from the channel's stream into the spool, persisting each one before polling the
/// stream for the next. So a channel whose stream is polled again knows the previous event is on
/// disk.
async fn pump_events(
    mut events: BoxStream<'static, Result<ChannelEvent>>,
    spool: Arc<Spool>,
    shutdown: CancellationToken,
) {
    // Backs off while the stream keeps yielding errors, so a broken source doesn't spin.
    let mut error_delay = None;
    loop {
        let next = tokio::select! {
            () = shutdown.cancelled() => return,
            next = events.next() => next,
        };
        let event = match next {
            None => {
                tracing::warn!(
                    "the channel's event stream ended; the next Events call restarts it"
                );
                return;
            }
            Some(Err(e)) => {
                let delay = next_delay(error_delay);
                error_delay = Some(delay);
                tracing::warn!("the channel's event stream: {e}; polling again in {delay:?}");
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(delay) => {}
                }
                continue;
            }
            Some(Ok(event)) => event,
        };
        error_delay = None;
        let id = event.id().clone();
        let attachments: Vec<MediaId> = match &event {
            ChannelEvent::Message { message, .. } => {
                message.attachments.iter().map(|m| m.id.clone()).collect()
            }
            _ => Vec::new(),
        };
        let wire = match event_to_proto(event) {
            Ok(wire) => wire,
            Err(e) => {
                tracing::error!(%id, "dropping an event the protocol can't carry: {e}");
                if let Err(e) = spool.blobs().abandon(attachments).await {
                    tracing::warn!(%id, "deleting a dropped event's blobs: {e}");
                }
                continue;
            }
        };
        let mut persist_delay = None;
        loop {
            match spool.push(wire.clone()).await {
                Ok(true) => break,
                Ok(false) => {
                    tracing::debug!(%id, "the event is already pending; ignoring the repeat");
                    break;
                }
                Err(e) => {
                    let delay = next_delay(persist_delay);
                    persist_delay = Some(delay);
                    tracing::error!(%id, "persisting an event: {e}; retrying in {delay:?}");
                    tokio::select! {
                        () = shutdown.cancelled() => return,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }
}

/// The `Describe` and `Configure` half.
struct ChannelKind(Arc<Shared>);

#[async_trait]
impl Kind for ChannelKind {
    fn service_name(&self) -> &'static str {
        channel_service_server::SERVICE_NAME
    }

    fn describe(&self) -> DescribeResponse {
        let meta = &self.0.meta;
        DescribeResponse {
            kind: PluginKind::Channel.into(),
            name: meta.name.clone(),
            version: meta.version.clone(),
            requested_grants: Some(meta.requested_grants.clone().into()),
            instance_fields: meta
                .instance_fields
                .iter()
                .flatten()
                .map(instance_field_to_proto)
                .collect(),
            declares_instance_fields: meta.instance_fields.is_some(),
            capabilities: Some(describe_response::Capabilities::Channel(
                ChannelCapabilities {
                    output: output_mode_to_proto(meta.output)
                        .expect("the SDK knows every output mode it can build with")
                        .into(),
                    can_initiate: meta.can_initiate,
                },
            )),
        }
    }

    async fn configure(
        &self,
        instance: String,
        instance_key: Vec<u8>,
        config: serde_json::Value,
    ) -> Result<String, Status> {
        let shared = &self.0;
        let _serialized = shared.configure_lock.lock().await;
        if lock(&shared.configured).is_some() {
            return Err(Status::failed_precondition(
                "this connection is already configured; open another connection to configure \
                 another instance",
            ));
        }
        tracing::info!(%instance, "configuring");
        let opened = match &shared.storage {
            Storage::Opened(opened) => opened.clone(),
            Storage::Keyed(connection) => self.open_keyed(connection, &instance_key).await?,
        };
        match self.build(instance, config, &opened).await {
            Ok((channel, namespace)) => {
                if shared.shutdown.is_cancelled() {
                    // The connection ended while the channel was being built.
                    drop(channel);
                    let claim = lock(&shared.claim).take();
                    if let Some(claim) = claim {
                        claim.discard().await;
                    }
                    return Err(Status::unavailable(
                        "the connection ended while the instance was being configured",
                    ));
                }
                let _ = shared.opened.set(opened);
                *lock(&shared.configured) = Some(channel);
                shared
                    .health
                    .set_service_status(
                        channel_service_server::SERVICE_NAME,
                        ServingStatus::Serving,
                    )
                    .await;
                Ok(namespace)
            }
            Err(status) => {
                // The connection doesn't have the instance after all: let go of it, and of the
                // directory if this made it.
                let claim = lock(&shared.claim).take();
                if let Some(claim) = claim {
                    claim.discard().await;
                }
                Err(status)
            }
        }
    }

    fn blobs(&self) -> Result<Blobs, Status> {
        Ok(self.0.opened()?.blobs.clone())
    }

    fn core_detached(&self, forget: bool) {
        if forget {
            self.0.forget.store(true, Ordering::SeqCst);
        }
        lock(&self.0.stream).cancel();
    }

    async fn ended(&self) {
        let shared = &self.0;
        shared.shutdown.cancel();
        // A `Configure` still running finishes first: it sees the cancelled token, drops the
        // channel it built, and lets go of the claim. Otherwise it would build a second channel
        // for the instance after this one's claim is released.
        let configuring = tokio::time::timeout(DRAIN_TIMEOUT, shared.configure_lock.lock())
            .await
            .ok();
        if configuring.is_none() {
            tracing::warn!(
                "a Configure didn't finish within {DRAIN_TIMEOUT:?}; going on without it"
            );
        }
        shared.tasks.close();
        if tokio::time::timeout(DRAIN_TIMEOUT, shared.tasks.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                "the channel's tasks didn't stop within {DRAIN_TIMEOUT:?}; stopping them"
            );
            for task in lock(&shared.aborts).drain(..) {
                task.abort();
            }
            // An aborted task ends at its next poll, so this is quick. Only then is the channel
            // dropped and the key let go of: nothing of the old connection still runs.
            shared.tasks.wait().await;
        }
        // The channel goes before its state is let go of: it may hold what it runs on.
        drop(lock(&shared.configured).take());
        let claim = lock(&shared.claim).take();
        let Some(claim) = claim else {
            return;
        };
        // A connection a newer one took the instance from has no say in what happens to it.
        let superseded = matches!(&shared.storage, Storage::Keyed(connection) if connection.taken_over.is_cancelled());
        if claim.is_kept() && !(shared.forget.load(Ordering::SeqCst) && !superseded) {
            claim.touch();
        } else {
            claim.delete().await;
        }
    }
}

impl ChannelKind {
    /// Takes the instance with `key` over from whichever connection has it, and opens its state:
    /// the SDK's directories, the blob store, and the spool, with the events the core hadn't acked
    /// when the last connection ended.
    async fn open_keyed(&self, connection: &Connection, key: &[u8]) -> Result<Opened, Status> {
        let mut claim = connection
            .instances
            .claim(key, connection.id, &connection.taken_over)
            .await?;
        let dir = claim.dir().to_owned();
        let opening = tokio::task::spawn_blocking(move || {
            let opened = (|| {
                claim.create()?;
                let dirs = Arc::new(SdkDirs::open(&dir)?);
                let blobs = Blobs::new(Arc::clone(&dirs));
                let spool = Spool::open(dirs, blobs.clone())?;
                claim.touch();
                Ok::<_, io::Error>(Opened {
                    data_dir: dir,
                    blobs,
                    spool: Arc::new(spool),
                })
            })();
            (claim, opened)
        })
        .await;
        let (claim, opened) = opening.map_err(internal)?;
        match opened {
            Ok(opened) => {
                *lock(&self.0.claim) = Some(claim);
                Ok(opened)
            }
            Err(e) => {
                claim.discard().await;
                Err(Status::internal(format!(
                    "cannot open the instance's state: {e}"
                )))
            }
        }
    }

    /// Builds the channel from `config` with the author's `configure`, and checks what it says it
    /// is against the plugin's declarations. Returns it with its identity namespace.
    async fn build(
        &self,
        instance: String,
        config: serde_json::Value,
        opened: &Opened,
    ) -> Result<(Arc<dyn Channel>, String), Status> {
        let shared = &self.0;
        let context = Configure::new(
            instance,
            config,
            opened.data_dir.clone(),
            opened.blobs.clone(),
        );
        let channel = (shared.configure)(context)
            .await
            .map_err(status_from_error)?;
        let info = channel.info();
        let meta = &shared.meta;
        if info.output != meta.output || info.can_initiate != meta.can_initiate {
            return Err(Status::internal(format!(
                "plugin bug: Channel::info() says output {:?}, can_initiate {}; ChannelPlugin \
                 says output {:?}, can_initiate {}",
                info.output, info.can_initiate, meta.output, meta.can_initiate
            )));
        }
        if !namespace_is_valid(&meta.name, &info.identity_namespace) {
            return Err(Status::internal(format!(
                "plugin bug: identity namespace {:?} must be {:?} or start with \"{}:\", with \
                 non-empty `:`-separated parts free of whitespace and control characters",
                info.identity_namespace, meta.name, meta.name
            )));
        }
        let namespace = info.identity_namespace.clone();
        Ok((channel, namespace))
    }
}

/// `ChannelService`.
struct ChannelServer(Arc<Shared>);

#[async_trait]
impl ChannelService for ChannelServer {
    type EventsStream = BoxStream<'static, Result<EventsResponse, Status>>;

    async fn events(
        &self,
        request: Request<Streaming<EventsRequest>>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        let shared = &self.0;
        let channel = shared.channel()?;
        let spool = &shared.opened()?.spool;
        shared.ensure_pump(&channel, spool).await?;
        let stream = shared.new_stream();
        shared.spawn_task(read_acks(
            request.into_inner(),
            Arc::clone(spool),
            channel,
            stream.clone(),
        ));
        Ok(Response::new(pending_events(Arc::clone(spool), stream)))
    }

    async fn send(&self, request: Request<SendRequest>) -> Result<Response<SendResponse>, Status> {
        let shared = &self.0;
        let channel = shared.channel()?;
        let blobs = &shared.opened()?.blobs;
        let message = outbound_from_proto(request.into_inner()).map_err(status_from_error)?;
        // The core's blobs are valid until this RPC ends, however it ends; then it releases its
        // reference to each distinct one (another Send may share the bytes).
        let mut ids: Vec<MediaId> = message.attachments.iter().map(|m| m.id.clone()).collect();
        ids.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        ids.dedup();
        let _outbound = OutboundBlobs {
            blobs: blobs.clone(),
            ids,
        };
        for media in &message.attachments {
            if !blobs.exists(&media.id).await.map_err(internal)? {
                return Err(Status::invalid_argument(format!(
                    "unknown blob handle {}",
                    media.id
                )));
            }
        }
        if matches!(message.target, SendTarget::Recipient(_)) && !shared.meta.can_initiate {
            return Err(Status::invalid_argument(
                "this channel can't start conversations (send to a conversation_id instead)",
            ));
        }
        let message_id = channel.send(message).await.map_err(status_from_error)?;
        Ok(Response::new(SendResponse {
            message_id: message_id.to_string(),
        }))
    }
}

/// Deletes the core's blobs used by a `Send` when dropped.
struct OutboundBlobs {
    blobs: Blobs,
    ids: Vec<MediaId>,
}

impl Drop for OutboundBlobs {
    fn drop(&mut self) {
        self.blobs.drop_outbound(std::mem::take(&mut self.ids));
    }
}

/// Every pending event in order, starting with the ones left unacked by earlier streams and
/// processes, then new ones as they're persisted, until `stop`.
fn pending_events(
    spool: Arc<Spool>,
    stop: CancellationToken,
) -> BoxStream<'static, Result<EventsResponse, Status>> {
    struct State {
        spool: Arc<Spool>,
        pushed: tokio::sync::watch::Receiver<u64>,
        sent_up_to: u64,
        queue: VecDeque<(u64, doozers_proto::channel::v1::ChannelEvent)>,
        stop: CancellationToken,
    }
    let state = State {
        pushed: spool.subscribe(),
        spool,
        sent_up_to: 0,
        queue: VecDeque::new(),
        stop,
    };
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some((seq, event)) = state.queue.pop_front() {
                state.sent_up_to = seq;
                let response = EventsResponse { event: Some(event) };
                return Some((Ok(response), state));
            }
            // Mark the current value seen before reading, so a push in between still wakes us.
            state.pushed.borrow_and_update();
            state.queue.extend(state.spool.after(state.sent_up_to));
            if !state.queue.is_empty() {
                continue;
            }
            tokio::select! {
                () = state.stop.cancelled() => return None,
                changed = state.pushed.changed() => changed.ok()?,
            }
        }
    })
    .boxed()
}

/// Applies the core's acks: forgets the event, then tells the channel.
async fn read_acks(
    mut requests: Streaming<EventsRequest>,
    spool: Arc<Spool>,
    channel: Arc<dyn Channel>,
    stop: CancellationToken,
) {
    loop {
        let request = tokio::select! {
            () = stop.cancelled() => return,
            request = requests.message() => request,
        };
        let ack = match request {
            Ok(Some(EventsRequest {
                request: Some(events_request::Request::Ack(ack)),
            })) => ack,
            Ok(Some(_)) => continue,
            Ok(None) => return,
            Err(status) => {
                tracing::debug!("the Events stream from the core ended: {status}");
                return;
            }
        };
        match spool.ack(&ack.event_id).await {
            Ok(false) => tracing::debug!(event_id = ack.event_id, "ack for an unknown event"),
            Ok(true) => {
                let Ok(id) = doozers_types::EventId::new(ack.event_id) else {
                    continue;
                };
                if let Err(e) = channel.ack(&id).await {
                    tracing::warn!(%id, "the channel failed to take an ack: {e}");
                }
            }
            Err(e) => tracing::error!(event_id = ack.event_id, "forgetting an acked event: {e}"),
        }
    }
}

#[cfg(test)]
mod tests;

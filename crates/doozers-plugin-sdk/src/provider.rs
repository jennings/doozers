//! Serving a [`Provider`] as `doozers.provider.v1.ProviderService` (PLAN section 8.4).

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use doozers_proto::MAX_MESSAGE_SIZE;
use doozers_proto::plugin::v1::{DescribeResponse, PluginKind, describe_response};
use doozers_proto::provider::v1::provider_service_server::{
    self, ProviderService, ProviderServiceServer,
};
use doozers_proto::provider::v1::{
    CompleteRequest, CompleteResponse, ListModelsRequest, ListModelsResponse, ProviderCapabilities,
};
use doozers_types::{CompletionEvent, Error, InstanceField, Provider, Result};
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, StreamExt as _};
use tokio_util::sync::CancellationToken;
use tonic::service::Routes;
use tonic::{Request, Response, Status};
use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

use crate::base::{Grants, Kind, internal};
use crate::blobs::{Blobs, OutboundBlobs};
use crate::configure::Configure;
use crate::convert::fields::instance_field_to_proto;
use crate::convert::provider::{event_to_proto, model_to_proto, request_from_proto, request_media};
use crate::convert::status_from_error;
use crate::dirs::SdkDirs;
use crate::remote::RemoteServer;
use crate::run;
use crate::server::{self, Claim, Connection, DRAIN_TIMEOUT, Remote};

/// A provider plugin: what it reports in `Describe`, and how it builds its [`Provider`].
///
/// A provider plugin gives agents a model API: it lists the models it serves and streams the
/// completions the core asks for. Call [`run`](ProviderPlugin::run) from `main`. It parses the
/// plugin's command line: `socket` does everything a launched plugin must do and returns when the
/// plugin should exit, and `serve` runs the plugin for its operator as a remote plugin.
///
/// The request a plugin's [`Provider::complete`] gets names media (images, audio, documents) by
/// [`MediaRef`](doozers_types::MediaRef). Read their bytes with [`Blobs::read`] or [`Blobs::open`]
/// (from [`Configure::blobs`]) before the stream you return ends: the blobs are the core's, valid
/// until the call ends, and the SDK deletes them then.
///
/// ```no_run
/// use std::process::ExitCode;
///
/// use doozers_plugin_sdk::doozers_types::{
///     Block, BlockKind, CompletionEvent, CompletionRequest, ModelInfo, Provider, Result,
///     StopReason, Usage,
/// };
/// use doozers_plugin_sdk::{Configure, ProviderPlugin, async_trait};
/// use futures::stream::{self, BoxStream, StreamExt as _};
///
/// #[derive(serde::Deserialize)]
/// #[serde(deny_unknown_fields)]
/// struct Config {
///     greeting: String,
/// }
///
/// struct Example {
///     greeting: String,
/// }
///
/// #[async_trait]
/// impl Provider for Example {
///     async fn list_models(&self) -> Result<Vec<ModelInfo>> {
///         Ok(vec![ModelInfo {
///             id: "example-1".into(),
///             display_name: None,
///             context_window: Some(8192),
///             max_output_tokens: None,
///             media_types: Vec::new(),
///             reasoning: false,
///         }])
///     }
///
///     async fn complete(
///         &self,
///         _req: CompletionRequest,
///     ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
///         let text = self.greeting.clone();
///         Ok(stream::iter([
///             CompletionEvent::BlockStart { index: 0, kind: BlockKind::Text, tool: None },
///             CompletionEvent::TextDelta { index: 0, text: text.clone() },
///             CompletionEvent::BlockStop { index: 0, block: Block::text(text) },
///             CompletionEvent::Usage(Usage::default()),
///             CompletionEvent::Stop(StopReason::EndTurn),
///         ])
///         .map(Ok)
///         .boxed())
///     }
/// }
///
/// #[tokio::main]
/// async fn main() -> ExitCode {
///     ProviderPlugin::new("example", env!("CARGO_PKG_VERSION"))
///         .run(|ctx: Configure| async move {
///             let config: Config = ctx.parse_config()?;
///             Ok(Example { greeting: config.greeting })
///         })
///         .await
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ProviderPlugin {
    name: String,
    version: String,
    media_types: Vec<String>,
    reasoning: bool,
    requested_grants: Grants,
    instance_fields: Option<Vec<InstanceField>>,
}

impl ProviderPlugin {
    /// A provider plugin named `name`, the `<name>` in its binary's name
    /// `doozers-provider-<name>`, at `version` (usually `env!("CARGO_PKG_VERSION")`). It reports
    /// no media types and no reasoning, and requests no grants until told otherwise.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            media_types: Vec::new(),
            reasoning: false,
            requested_grants: Grants::default(),
            instance_fields: None,
        }
    }

    /// The media types some of the plugin's models accept as input blocks, such as `image/png`,
    /// reported in `Describe`. What each model accepts is in its [`ModelInfo`], which is what the
    /// core goes by.
    ///
    /// [`ModelInfo`]: doozers_types::ModelInfo
    pub fn media_types(mut self, media_types: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.media_types = media_types.into_iter().map(Into::into).collect();
        self
    }

    /// Whether some of the plugin's models can produce reasoning blocks, reported in `Describe`.
    pub fn reasoning(mut self, reasoning: bool) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// Sandbox grants to suggest to the operator. Advisory only. A provider needs the network, which
    /// a launched provider has by default.
    pub fn requested_grants(mut self, grants: Grants) -> Self {
        self.requested_grants = grants;
        self
    }

    /// Declares the settings an instance of the provider has, reported in `Describe`: the web
    /// forms that create instances are built from them, and the core checks an instance's settings
    /// against them before it calls `configure` (PLAN section 8.2). Mark an API key as a
    /// [`secret`](InstanceField::secret) field, so Doozers keeps it out of logs and never shows it
    /// again.
    ///
    /// The settings are the instance's config as a JSON object. A field's key is a name in it, or
    /// a dotted path to a name in a nested table. The core refuses a setting that no field
    /// declares, a required field with no value, and a value of the wrong type, so the list must
    /// cover every key `configure` accepts. `configure` still validates what the fields can't say.
    ///
    /// A plugin that never calls this declares nothing, so Doozers can't build a form for it: call
    /// it, with an empty list if the provider has no settings. Check the list with
    /// [`doozers_types::check_fields`] in a test: the core refuses to run a plugin whose
    /// declarations are malformed.
    pub fn instance_fields(mut self, fields: impl IntoIterator<Item = InstanceField>) -> Self {
        self.instance_fields = Some(fields.into_iter().collect());
        self
    }

    /// Runs the plugin until it should exit, and returns its exit status: return it from `main`.
    ///
    /// The SDK performs the launch handshake (PLAN section 7.4), serves `PluginService`,
    /// `grpc.health.v1.Health`, and `ProviderService` on fd 3, and calls `configure` when the core
    /// sends the instance config. Errors from `configure` go back to the core:
    /// [`Error::InvalidRequest`](doozers_types::Error::InvalidRequest) for a bad config, naming the
    /// key. A connection configures one provider: after a successful `Configure`, `configure`
    /// isn't called again, and another `Configure` fails with `FAILED_PRECONDITION`.
    ///
    /// It returns when the core asks the plugin to shut down or goes away (stdin closes), after
    /// giving open calls a few seconds to finish. Run by hand, it explains that it's a Doozers
    /// plugin and returns a failure status. Startup failures are printed to stderr.
    ///
    /// Call it first thing in `main`, before anything opens or closes file descriptors. It uses the
    /// ambient tokio runtime, which must enable I/O and timers (`#[tokio::main]` does).
    pub async fn serve<F, Fut, P>(self, configure: F) -> ExitCode
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<P>> + Send + 'static,
        P: Provider + 'static,
    {
        let display_name = crate::cli::binary_name(doozers_types::Kind::Provider, &self.name);
        let configure = configure_fn(configure);
        server::run(
            &display_name,
            Box::new(move |context| {
                let opened = Opened {
                    data_dir: context.data_dir.clone(),
                    blobs: context.blobs.clone(),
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
    /// plugin serves many cores' connections at once and builds a provider for each one. The core
    /// opens one connection per instance and sends it that instance's `Configure`, so each
    /// connection's provider has the settings of one instance, and its blobs are its own.
    ///
    /// The provider belongs to the connection and ends with it, but the instance's state doesn't.
    /// `Configure` carries a key the core gives the instance for life, and the SDK keeps the
    /// instance's blobs and [`Configure::data_dir`] under it, in
    /// `<data>/instances/<hex(sha256(key))>/` ([`instance_data_dir`](crate::instance_data_dir)).
    /// The next connection of the instance finds the files the last provider left. A connection
    /// that configures a key another holds takes it over: the older connection is closed, and its
    /// provider is dropped before the new one's `configure` runs, so an instance has one provider
    /// at a time. A core that sends no key (an older one) gets a directory that is deleted with
    /// the connection.
    ///
    /// The state is deleted when the core removes the instance (`Shutdown` with `forget`, which it
    /// sends if it can reach the plugin), and when nothing has used it for 30 days. Until a
    /// connection configures, it has no state. `Shutdown` otherwise only ends the core's calls: the
    /// core is disconnecting, and the plugin keeps serving other connections.
    ///
    /// All the connections live in one process. Anything the plugin keeps in statics, or shares
    /// between the providers it builds, is visible to every instance, and the plugin holds every
    /// connected instance's settings (API keys included) in memory.
    ///
    /// Unlike [`serve`](Self::serve), it doesn't need to run first in `main`, and several can run
    /// in one process (each with its own data directory).
    ///
    /// # Errors
    ///
    /// The data directory can't be opened, or the gRPC server failed.
    pub async fn serve_remote<F, Fut, P>(self, server: RemoteServer, configure: F) -> io::Result<()>
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<P>> + Send + 'static,
        P: Provider + 'static,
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
    /// - `serve [options]` is a plugin its operator runs, for a core whose plugin has an
    ///   `address`: [`serve_remote`](Self::serve_remote) on a TCP listener, with TLS if the
    ///   options give a certificate, and checking a static bearer token. The options are
    ///   `--listen`, `--data`, `--tls-cert`, `--tls-key`, `--token-file`, and `--no-auth`, or the
    ///   same as keys of a TOML file named by `--config` (a flag wins). The token is the
    ///   `DOOZERS_PROVIDER_<NAME>_TOKEN` environment variable (`<NAME>` is the plugin's name in
    ///   capitals, with `_` for anything but letters and digits) or `--token-file`, a file only
    ///   its owner can access; without either, `serve` refuses to start unless `--no-auth` says
    ///   to accept any caller. It prints `listening on <address>` to stdout once it listens.
    /// - Anything else prints the usage, to stdout for `--help` and to stderr for a mistake (and
    ///   exits with status 2).
    ///
    /// These options are transport only. The plugin's own settings reach `configure` in both
    /// modes, from the instance's settings in the core; `serve` has no file of its own for them.
    ///
    /// As with [`serve`](Self::serve), call it first thing in `main`, with tokio's runtime
    /// enabling I/O and timers.
    pub async fn run<F, Fut, P>(self, configure: F) -> ExitCode
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<P>> + Send + 'static,
        P: Provider + 'static,
    {
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        self.run_with(&args, &|name| std::env::var_os(name), configure)
            .await
    }

    async fn run_with<F, Fut, P>(
        self,
        args: &[OsString],
        env: &dyn Fn(&str) -> Option<OsString>,
        configure: F,
    ) -> ExitCode
    where
        F: Fn(Configure) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<P>> + Send + 'static,
        P: Provider + 'static,
    {
        let name = self.name.clone();
        run::run(
            doozers_types::Kind::Provider,
            &name,
            args,
            env,
            (self, configure),
            |(plugin, configure)| plugin.serve(configure),
            // A provider's settings come from the core, not from the file's `[config]`.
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
        });
        let service = ProviderServiceServer::new(ProviderServer(Arc::clone(&shared)))
            .max_decoding_message_size(MAX_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_MESSAGE_SIZE);
        (Arc::new(ProviderKind(shared)), Routes::new(service))
    }
}

type ConfigureFn = dyn Fn(Configure) -> BoxFuture<'static, Result<Arc<dyn Provider>>> + Send + Sync;

/// Boxes an author's `configure`.
fn configure_fn<F, Fut, P>(configure: F) -> Arc<ConfigureFn>
where
    F: Fn(Configure) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<P>> + Send + 'static,
    P: Provider + 'static,
{
    Arc::new(move |context| {
        let built = configure(context);
        Box::pin(async move { Ok(Arc::new(built.await?) as Arc<dyn Provider>) })
    })
}

/// A connection's open state: its data directory and the blob store in it.
#[derive(Clone)]
struct Opened {
    /// What `Configure::data_dir` is.
    data_dir: PathBuf,
    blobs: Blobs,
}

/// When a connection's state opens.
enum Storage {
    /// Open already: a launched plugin's, in the data directory it was launched with.
    Opened(Opened),
    /// Opened by `Configure` in the directory of the instance key it carries: a connection of a
    /// remote plugin, which has no state until the core says which instance it is.
    Keyed(Connection),
}

/// State shared by the `Describe`/`Configure` half and `ProviderService`: one connection's.
struct Shared {
    meta: ProviderPlugin,
    configure: Arc<ConfigureFn>,
    storage: Storage,
    /// The state, once it's open and the connection is configured. Calls that need it before fail
    /// with `FAILED_PRECONDITION`.
    opened: OnceLock<Opened>,
    health: HealthReporter,
    /// Cancelled when the connection ends, or the plugin does. Ends the calls that are open.
    shutdown: CancellationToken,
    /// Serializes `Configure` calls.
    configure_lock: tokio::sync::Mutex<()>,
    /// The provider the connection's `Configure` built, until the connection ends.
    configured: Mutex<Option<Arc<dyn Provider>>>,
    /// The connection's right to its instance's state, for a remote plugin.
    claim: Mutex<Option<Claim>>,
    /// Whether the core said the instance is gone (`Shutdown` with `forget`).
    forget: AtomicBool,
}

/// Locks `mutex`. Nothing under these locks panics.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("never poisoned")
}

impl Shared {
    fn provider(&self) -> Result<Arc<dyn Provider>, Status> {
        lock(&self.configured)
            .clone()
            .ok_or_else(|| Status::failed_precondition("the plugin isn't configured yet"))
    }

    fn opened(&self) -> Result<&Opened, Status> {
        self.opened
            .get()
            .ok_or_else(|| Status::failed_precondition("the plugin isn't configured yet"))
    }
}

/// The `Describe` and `Configure` half.
struct ProviderKind(Arc<Shared>);

#[async_trait]
impl Kind for ProviderKind {
    fn service_name(&self) -> &'static str {
        provider_service_server::SERVICE_NAME
    }

    fn describe(&self) -> DescribeResponse {
        let meta = &self.0.meta;
        DescribeResponse {
            kind: PluginKind::Provider.into(),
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
            capabilities: Some(describe_response::Capabilities::Provider(
                ProviderCapabilities {
                    media_types: meta.media_types.clone(),
                    reasoning: meta.reasoning,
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
        let context = Configure::new(
            instance,
            config,
            opened.data_dir.clone(),
            opened.blobs.clone(),
        );
        match (shared.configure)(context).await {
            Ok(provider) => {
                if shared.shutdown.is_cancelled() {
                    // The connection ended while the provider was being built.
                    drop(provider);
                    let claim = lock(&shared.claim).take();
                    if let Some(claim) = claim {
                        claim.discard().await;
                    }
                    return Err(Status::unavailable(
                        "the connection ended while the instance was being configured",
                    ));
                }
                let _ = shared.opened.set(opened);
                *lock(&shared.configured) = Some(provider);
                shared
                    .health
                    .set_service_status(
                        provider_service_server::SERVICE_NAME,
                        ServingStatus::Serving,
                    )
                    .await;
                // A provider has no identity namespace.
                Ok(String::new())
            }
            Err(error) => {
                // The connection doesn't have the instance after all: let go of it, and of the
                // directory if this made it.
                let claim = lock(&shared.claim).take();
                if let Some(claim) = claim {
                    claim.discard().await;
                }
                Err(status_from_error(error))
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
    }

    async fn ended(&self) {
        let shared = &self.0;
        shared.shutdown.cancel();
        // A `Configure` still running finishes first: it sees the cancelled token, drops the
        // provider it built, and lets go of the claim. Otherwise it would build a second provider
        // for the instance after this one's claim is released.
        let configuring = tokio::time::timeout(DRAIN_TIMEOUT, shared.configure_lock.lock())
            .await
            .ok();
        if configuring.is_none() {
            tracing::warn!(
                "a Configure didn't finish within {DRAIN_TIMEOUT:?}; going on without it"
            );
        }
        // The provider goes before its state is let go of: it may hold what it runs on.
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

impl ProviderKind {
    /// Takes the instance with `key` over from whichever connection has it, and opens its state:
    /// the SDK's directories and the blob store.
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
                claim.touch();
                Ok::<_, io::Error>(Opened {
                    data_dir: dir,
                    blobs: Blobs::new(dirs),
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
}

/// `ProviderService`.
struct ProviderServer(Arc<Shared>);

#[async_trait]
impl ProviderService for ProviderServer {
    type CompleteStream = BoxStream<'static, Result<CompleteResponse, Status>>;

    async fn list_models(
        &self,
        _request: Request<ListModelsRequest>,
    ) -> Result<Response<ListModelsResponse>, Status> {
        let provider = self.0.provider()?;
        let models = provider.list_models().await.map_err(provider_status)?;
        Ok(Response::new(ListModelsResponse {
            models: models.into_iter().map(model_to_proto).collect(),
        }))
    }

    async fn complete(
        &self,
        request: Request<CompleteRequest>,
    ) -> Result<Response<Self::CompleteStream>, Status> {
        let shared = &self.0;
        let provider = shared.provider()?;
        let blobs = &shared.opened()?.blobs;
        let request = request_from_proto(request.into_inner()).map_err(status_from_error)?;
        // The core's blobs are valid until this call ends, however it ends, which is when the
        // stream is dropped; then it releases its reference to each distinct one (another call may
        // share the bytes).
        let media = request_media(&request);
        let held = OutboundBlobs::new(blobs.clone(), media.iter().map(|m| m.id.clone()));
        for media in &media {
            if !blobs.exists(&media.id).await.map_err(internal)? {
                return Err(Status::invalid_argument(format!(
                    "unknown blob handle {}",
                    media.id
                )));
            }
        }
        let events = provider.complete(request).await.map_err(provider_status)?;
        Ok(Response::new(wire_events(
            events,
            held,
            shared.shutdown.clone(),
        )))
    }
}

/// `events` as the response stream: each event converted, the stream ended with the status of the
/// error that ends it (the first one, or an event the protocol can't carry), or with `UNAVAILABLE`
/// when the connection or the plugin ends. `held` stays until the stream is dropped.
fn wire_events(
    events: BoxStream<'static, Result<CompletionEvent>>,
    held: OutboundBlobs,
    stop: CancellationToken,
) -> BoxStream<'static, Result<CompleteResponse, Status>> {
    struct State {
        events: BoxStream<'static, Result<CompletionEvent>>,
        _held: OutboundBlobs,
        stop: CancellationToken,
        done: bool,
    }
    let state = State {
        events,
        _held: held,
        stop,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        if state.done {
            return None;
        }
        let next = tokio::select! {
            biased;
            () = state.stop.cancelled() => {
                state.done = true;
                let ended = Status::unavailable("the plugin is shutting down");
                return Some((Err(ended), state));
            }
            next = state.events.next() => next,
        };
        let converted = match next {
            None => return None,
            Some(event) => event.and_then(event_to_proto),
        };
        match converted {
            Ok(response) => Some((Ok(response), state)),
            Err(error) => {
                state.done = true;
                Some((Err(provider_status(error)), state))
            }
        }
    })
    .boxed()
}

/// A provider's error as a status: as [`status_from_error`] has it, except that a provider's own
/// failure (`Error::Other`) is `INTERNAL`, which the core doesn't count as retryable, where
/// `UNKNOWN` is what it takes a plugin that died mid-call to give. `Error::Unavailable` is the
/// way to say that a failure may pass on its own.
fn provider_status(error: Error) -> Status {
    match error {
        Error::Other(error) => Status::internal(error.to_string()),
        error => status_from_error(error),
    }
}

#[cfg(test)]
mod tests;

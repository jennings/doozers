//! One remote provider plugin serving several instances (`ProviderPlugin::serve_remote`): a core
//! opens one connection per instance. The state of an instance belongs to the key the core gives
//! it, not to a connection, and a newer connection for the key takes it over, as for channels
//! (`remote_instances.rs`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use doozers_plugin_sdk::doozers_types::{
    Block, BlockKind, CompletionEvent, CompletionRequest, ModelInfo, Provider, Result, StopReason,
};
use doozers_plugin_sdk::{
    Configure, ProviderPlugin, RemoteAuth, RemoteServer, async_trait, instance_data_dir,
};
use doozers_proto::plugin::v1::ConfigureRequest;
use doozers_proto::plugin::v1::plugin_service_client::PluginServiceClient;
use doozers_proto::provider::v1::complete_response::Event;
use doozers_proto::provider::v1::provider_service_client::ProviderServiceClient;
use doozers_proto::provider::v1::{CompleteRequest, CompleteResponse, ListModelsRequest};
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

/// What the tagged providers did, in order.
#[derive(Default)]
struct Probe {
    /// `configure:<tag>` when `configure` ran, `drop:<tag>` when a provider was dropped.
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
}

/// A provider built from `{"tag": ..., "block": ...}`, whose one model answers with the tag. Each
/// `configure` appends the tag to `visits` in its data directory.
struct Tagged {
    tag: String,
    probe: Arc<Probe>,
}

impl Drop for Tagged {
    fn drop(&mut self) {
        self.probe.record(format!("drop:{}", self.tag));
    }
}

#[async_trait]
impl Provider for Tagged {
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(vec![ModelInfo {
            id: format!("model-of-{}", self.tag),
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            media_types: Vec::new(),
            reasoning: false,
        }])
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
        let tag = self.tag.clone();
        Ok(stream::iter([
            Ok(CompletionEvent::BlockStart {
                index: 0,
                kind: BlockKind::Text,
                tool: None,
            }),
            Ok(CompletionEvent::TextDelta {
                index: 0,
                text: tag.clone(),
            }),
            Ok(CompletionEvent::BlockStop {
                index: 0,
                block: Block::text(tag),
            }),
            Ok(CompletionEvent::Stop(StopReason::EndTurn)),
        ])
        .boxed())
    }
}

/// A running remote plugin that builds [`Tagged`] providers.
struct Plugin {
    data: tempfile::TempDir,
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
            #[serde(default)]
            block: bool,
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
        let task = tokio::spawn(ProviderPlugin::new("tagged", "1.0.0").serve_remote(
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
                        tag: config.tag,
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

    /// Where the instance with `key` keeps its state.
    fn dir(&self, key: &[u8]) -> PathBuf {
        instance_data_dir(&self.data.path().join("state"), key)
    }

    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(WAIT, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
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
    provider: ProviderServiceClient<InterceptedService<GrpcChannel, Bearer>>,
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
            provider: ProviderServiceClient::with_interceptor(channel, Bearer),
        }
    }

    /// `Configure` the instance whose key is `key`, as `instance-<tag>`, with `{"tag": tag}`.
    async fn configure(&mut self, key: &[u8], tag: &str) -> std::result::Result<String, Code> {
        let configured = self
            .plugin
            .configure(ConfigureRequest {
                instance: format!("instance-{tag}"),
                config_json: format!(r#"{{"tag": "{tag}"}}"#),
                instance_key: key.to_vec(),
            })
            .await
            .map_err(|status| status.code())?;
        Ok(configured.into_inner().identity_namespace)
    }

    /// The model the provider lists, which is named for its tag.
    async fn model(&mut self) -> std::result::Result<String, Code> {
        let listed = self
            .provider
            .list_models(ListModelsRequest {})
            .await
            .map_err(|status| status.code())?;
        Ok(listed.into_inner().models.remove(0).id)
    }

    /// The text of a completion, which is the tag of the provider that answered.
    async fn complete(&mut self) -> std::result::Result<String, Code> {
        let mut events: Streaming<CompleteResponse> = self
            .provider
            .complete(CompleteRequest {
                model: "m".into(),
                ..CompleteRequest::default()
            })
            .await
            .map_err(|status| status.code())?
            .into_inner();
        let mut text = String::new();
        while let Some(response) = tokio::time::timeout(WAIT, events.message())
            .await
            .expect("an event in time")
            .map_err(|status| status.code())?
        {
            if let Some(Event::TextDelta(delta)) = response.event {
                text.push_str(&delta.text);
            }
        }
        Ok(text)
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

fn visits(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join("visits")).unwrap_or_default()
}

#[tokio::test]
async fn a_newer_connection_takes_over_an_instance_whose_old_one_is_still_open() {
    let plugin = Plugin::start().await;
    let mut old = Core::connect(plugin.addr).await;
    old.configure(b"key", "a").await.unwrap();
    assert_eq!(old.complete().await.as_deref(), Ok("a"));

    // The core's old connection is half open, and it connects again. The plugin closes the old
    // one, and its provider is gone before the new one's `configure` runs.
    let mut new = Core::connect(plugin.addr).await;
    new.configure(b"key", "a2").await.unwrap();
    assert_eq!(
        plugin.probe.log(),
        ["configure:a", "drop:a", "configure:a2"]
    );

    // The old connection serves nothing now. The new one serves the instance.
    assert!(old.model().await.is_err());
    assert!(old.complete().await.is_err());
    assert_eq!(new.model().await.as_deref(), Ok("model-of-a2"));
    assert_eq!(new.complete().await.as_deref(), Ok("a2"));
    assert_eq!(visits(&plugin.dir(b"key")), "a\na2\n");
    plugin.stop().await;
}

#[tokio::test]
async fn a_takeover_while_the_old_configure_is_still_running_leaves_one_provider() {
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
                    config_json: r#"{"tag": "a2"}"#.into(),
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

    // The old configure finishes. Its provider is dropped, not served, and only then does the new
    // one configure.
    plugin.probe.release.notify_one();
    tokio::time::timeout(WAIT, takeover)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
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
    assert_eq!(new.model().await.as_deref(), Ok("model-of-a2"));
    assert_eq!(new.complete().await.as_deref(), Ok("a2"));
    // The old configure made the directory and gave it up with the instance, so only the new
    // provider's visit is there.
    assert_eq!(visits(&plugin.dir(b"key")), "a2\n");
    plugin.stop().await;
}

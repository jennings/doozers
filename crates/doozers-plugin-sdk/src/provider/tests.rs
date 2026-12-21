//! `ProviderService` and the provider half of `Describe`/`Configure`, in process.

use std::path::{Path, PathBuf};
use std::time::Duration;

use doozers_proto::plugin::v1::plugin_service_client::PluginServiceClient;
use doozers_proto::plugin::v1::plugin_service_server::PluginServiceServer;
use doozers_proto::plugin::v1::{
    BlobChunk, ConfigureRequest, DescribeRequest, PutBlobRequest, ShutdownRequest, blob_chunk,
};
use doozers_proto::provider::v1::provider_service_client::ProviderServiceClient;
use doozers_proto::types::v1::BlobRef;
use doozers_types::{
    Block, BlockKind, CompletionRequest, Error, GenerationParams, MediaId, MediaRef, Message,
    MessageMeta, ModelInfo, Role, StopReason, Usage,
};
use tonic::transport::{Channel as GrpcChannel, Server};
use tonic::{Code, Streaming};
use tonic_health::pb::HealthCheckRequest;
use tonic_health::pb::health_check_response::ServingStatus as Serving;
use tonic_health::pb::health_client::HealthClient;

use super::*;
use crate::base::{Base, OnShutdown};
use crate::convert::provider::{event_from_proto, request_to_proto};
use crate::test_support::serve;

const WAIT: Duration = Duration::from_secs(5);

/// A fake provider whose model says what it does.
struct Fake {
    blobs: Blobs,
    models: Vec<String>,
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl Provider for Fake {
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        if self.models.is_empty() {
            return Err(Error::unavailable("the model list is down"));
        }
        Ok(self
            .models
            .iter()
            .map(|id| ModelInfo {
                id: id.clone(),
                display_name: Some(id.to_uppercase()),
                context_window: Some(1000),
                max_output_tokens: None,
                media_types: vec!["image/png".into()],
                reasoning: false,
            })
            .collect())
    }

    async fn complete(
        &self,
        req: CompletionRequest,
    ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
        let text_block = |text: String| {
            vec![
                CompletionEvent::BlockStart {
                    index: 0,
                    kind: BlockKind::Text,
                    tool: None,
                },
                CompletionEvent::TextDelta {
                    index: 0,
                    text: text.clone(),
                },
                CompletionEvent::BlockStop {
                    index: 0,
                    block: Block::text(text),
                },
                CompletionEvent::Usage(Usage {
                    input_tokens: 3,
                    output_tokens: 4,
                    ..Usage::default()
                }),
                CompletionEvent::Stop(StopReason::EndTurn),
            ]
        };
        match req.model.as_str() {
            "text" => Ok(stream::iter(text_block("hello".into()).into_iter().map(Ok)).boxed()),
            "unavailable" => Err(Error::unavailable("overloaded")),
            "missing" => Err(Error::NotFound("model missing".into())),
            "broken" => Err(Error::other("the key was refused")),
            "midstream" => Ok(stream::iter([
                Ok(CompletionEvent::BlockStart {
                    index: 0,
                    kind: BlockKind::Text,
                    tool: None,
                }),
                Err(Error::unavailable("the connection dropped")),
                Ok(CompletionEvent::TextDelta {
                    index: 0,
                    text: "never sent".into(),
                }),
            ])
            .boxed()),
            "media" => {
                let mut sizes = Vec::new();
                for message in &req.messages {
                    for block in &message.content {
                        if let Block::Image { media } = block {
                            sizes.push(self.blobs.read(media).await?);
                        }
                    }
                }
                let text = sizes
                    .iter()
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                    .collect::<Vec<_>>()
                    .join(",");
                Ok(stream::iter(text_block(text).into_iter().map(Ok)).boxed())
            }
            "hold" => {
                let gate = Arc::clone(&self.gate);
                Ok(stream::once(async move {
                    gate.acquire().await.unwrap().forget();
                    Ok(CompletionEvent::Stop(StopReason::EndTurn))
                })
                .boxed())
            }
            other => Err(Error::InvalidRequest(format!("no model {other}"))),
        }
    }
}

struct Fixture {
    data: Arc<tempfile::TempDir>,
    gate: Arc<tokio::sync::Semaphore>,
    shutdown: CancellationToken,
    plugin: PluginServiceClient<GrpcChannel>,
    provider: ProviderServiceClient<GrpcChannel>,
    health: HealthClient<GrpcChannel>,
}

/// A fake provider plugin named `fake`, built from config: `{"models": [...]}` lists models, and
/// `{"fail": true}` fails `configure`.
async fn fixture() -> Fixture {
    fixture_with(OnShutdown::Exit).await
}

async fn fixture_with(on_shutdown: OnShutdown) -> Fixture {
    let data = Arc::new(tempfile::tempdir().unwrap());
    let dirs = Arc::new(SdkDirs::open(data.path()).unwrap());
    let (health, health_service) = tonic_health::server::health_reporter();
    let blobs = Blobs::new(Arc::clone(&dirs));
    let shutdown = CancellationToken::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let configure: Arc<ConfigureFn> = {
        let gate = Arc::clone(&gate);
        Arc::new(move |ctx: Configure| {
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Config {
                    #[serde(default)]
                    fail: bool,
                    #[serde(default)]
                    models: Vec<String>,
                }
                let config: Config = ctx.parse_config()?;
                if config.fail {
                    return Err(Error::InvalidRequest("fail: set".into()));
                }
                Ok(Arc::new(Fake {
                    blobs: ctx.blobs().clone(),
                    models: config.models,
                    gate,
                }) as Arc<dyn Provider>)
            })
        })
    };
    let opened = Opened {
        data_dir: data.path().to_owned(),
        blobs,
    };
    let (kind, routes) = ProviderPlugin::new("fake", "0.0.1")
        .media_types(["image/png"])
        .reasoning(true)
        .requested_grants(Grants {
            network_ports: vec!["tcp:443".into()],
            ..Grants::default()
        })
        .services(configure, Storage::Opened(opened), health, shutdown.clone());
    let base = Base::new(kind, on_shutdown, shutdown.clone());
    let grpc = serve(
        Server::builder()
            .add_routes(routes)
            .add_service(PluginServiceServer::new(base))
            .add_service(health_service),
    )
    .await;
    Fixture {
        data,
        gate,
        shutdown,
        plugin: PluginServiceClient::new(grpc.clone()),
        provider: ProviderServiceClient::new(grpc.clone()),
        health: HealthClient::new(grpc),
    }
}

impl Fixture {
    async fn configure(&mut self, config_json: &str) -> Result<String, Status> {
        let response = self
            .plugin
            .configure(ConfigureRequest {
                instance: "home".into(),
                config_json: config_json.into(),
                ..ConfigureRequest::default()
            })
            .await?;
        Ok(response.into_inner().identity_namespace)
    }

    async fn complete(
        &mut self,
        request: &CompletionRequest,
    ) -> Result<Streaming<CompleteResponse>, Status> {
        let wire = request_to_proto(request.clone()).unwrap();
        Ok(self.provider.complete(wire).await?.into_inner())
    }

    async fn until(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn request(model: &str, content: Vec<Block>) -> CompletionRequest {
    CompletionRequest {
        model: model.into(),
        system: vec![Block::text("system")],
        messages: vec![Message {
            role: Role::User,
            content,
            meta: MessageMeta::new("2026-10-22T12:00:00Z".parse().unwrap()),
        }],
        tools: Vec::new(),
        params: GenerationParams::default(),
    }
}

/// Every event of `stream` up to its end, or the status it ends with.
async fn collect(
    stream: &mut Streaming<CompleteResponse>,
) -> (Vec<CompletionEvent>, Option<Status>) {
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(WAIT, stream.message())
            .await
            .expect("an event in time")
        {
            Ok(Some(response)) => events.push(event_from_proto(response).unwrap()),
            Ok(None) => return (events, None),
            Err(status) => return (events, Some(status)),
        }
    }
}

#[tokio::test]
async fn describe_reports_the_provider_capabilities() {
    let mut f = fixture().await;
    let described = f
        .plugin
        .describe(DescribeRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(described.kind(), PluginKind::Provider);
    assert_eq!(described.name, "fake");
    assert_eq!(described.version, "0.0.1");
    assert_eq!(
        described.requested_grants.unwrap().network_ports,
        ["tcp:443"]
    );
    let Some(describe_response::Capabilities::Provider(capabilities)) = described.capabilities
    else {
        panic!("no provider capabilities");
    };
    assert_eq!(capabilities.media_types, ["image/png"]);
    assert!(capabilities.reasoning);
    // Nothing declared: the core can't check settings.
    assert!(!described.declares_instance_fields);
}

#[tokio::test]
async fn describe_reports_the_declared_instance_fields() {
    let fields = vec![
        InstanceField::string("api_key").label("API key").secret(),
        InstanceField::string("base_url")
            .label("Base URL")
            .required(),
    ];
    let (health, _service) = tonic_health::server::health_reporter();
    let data = tempfile::tempdir().unwrap();
    let dirs = Arc::new(SdkDirs::open(data.path()).unwrap());
    let opened = Opened {
        data_dir: data.path().to_owned(),
        blobs: Blobs::new(dirs),
    };
    let configure = configure_fn(|_: Configure| async { Err::<Fake, _>(Error::other("unused")) });
    let (kind, _routes) = ProviderPlugin::new("fake", "0.0.1")
        .instance_fields(fields)
        .services(
            configure,
            Storage::Opened(opened),
            health,
            CancellationToken::new(),
        );
    let described = kind.describe();
    assert!(described.declares_instance_fields);
    assert_eq!(
        described
            .instance_fields
            .iter()
            .map(|f| (f.key.as_str(), f.secret, f.required))
            .collect::<Vec<_>>(),
        [("api_key", true, false), ("base_url", false, true)]
    );
}

#[tokio::test]
async fn nothing_is_served_before_configure() {
    let mut f = fixture().await;
    let status = f
        .provider
        .list_models(ListModelsRequest {})
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    let status = f
        .complete(&request("text", vec![Block::text("hi")]))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn configure_builds_the_provider_once_and_reports_serving() {
    let mut f = fixture().await;
    let health = |f: &mut Fixture| {
        let mut client = f.health.clone();
        async move {
            client
                .check(HealthCheckRequest {
                    service: provider_service_server::SERVICE_NAME.into(),
                })
                .await
        }
    };
    // The service isn't registered with health until a Configure succeeds.
    assert_eq!(health(&mut f).await.unwrap_err().code(), Code::NotFound);

    let status = f.configure("{\"fail\": true}").await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("fail: set"), "{status}");
    let status = f.configure("{\"nope\": 1}").await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("nope"), "{status}");

    // No identity namespace: it isn't a channel.
    assert_eq!(f.configure("{\"models\": [\"a\"]}").await.unwrap(), "");
    assert_eq!(
        health(&mut f).await.unwrap().into_inner().status(),
        Serving::Serving
    );
    let status = f.configure("{}").await.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn list_models_converts_what_the_provider_says() {
    let mut f = fixture().await;
    f.configure("{\"models\": [\"a\", \"b\"]}").await.unwrap();
    let models = f
        .provider
        .list_models(ListModelsRequest {})
        .await
        .unwrap()
        .into_inner()
        .models;
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "a");
    assert_eq!(models[0].display_name.as_deref(), Some("A"));
    assert_eq!(models[0].context_window, Some(1000));
    assert_eq!(models[0].media_types, ["image/png"]);
    assert_eq!(models[1].id, "b");

    // A provider's error is a status: the list being down is unavailable.
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let status = f
        .provider
        .list_models(ListModelsRequest {})
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
}

#[tokio::test]
async fn complete_streams_the_events_in_order() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let mut stream = f
        .complete(&request("text", vec![Block::text("hi")]))
        .await
        .unwrap();
    let (events, status) = collect(&mut stream).await;
    assert!(status.is_none());
    assert_eq!(events.len(), 5);
    assert!(matches!(
        events[0],
        CompletionEvent::BlockStart {
            index: 0,
            kind: BlockKind::Text,
            tool: None
        }
    ));
    assert_eq!(
        events[1],
        CompletionEvent::TextDelta {
            index: 0,
            text: "hello".into()
        }
    );
    assert_eq!(
        events[2],
        CompletionEvent::BlockStop {
            index: 0,
            block: Block::text("hello")
        }
    );
    assert_eq!(
        events[3],
        CompletionEvent::Usage(Usage {
            input_tokens: 3,
            output_tokens: 4,
            ..Usage::default()
        })
    );
    assert_eq!(events[4], CompletionEvent::Stop(StopReason::EndTurn));
}

#[tokio::test]
async fn failures_before_and_in_the_stream_keep_their_codes() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let hi = || vec![Block::text("hi")];

    let status = f.complete(&request("unavailable", hi())).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(status.message(), "overloaded");
    let status = f.complete(&request("missing", hi())).await.unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    let status = f.complete(&request("other", hi())).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    // The provider's own failure isn't the `UNKNOWN` of a plugin that died, which the core counts
    // as retryable.
    let status = f.complete(&request("broken", hi())).await.unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    assert_eq!(status.message(), "the key was refused");

    // An error in the stream ends it there, with the error's status, and nothing after it.
    let mut stream = f.complete(&request("midstream", hi())).await.unwrap();
    let (events, status) = collect(&mut stream).await;
    assert_eq!(events.len(), 1);
    let status = status.expect("the stream ends with the error");
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(status.message(), "the connection dropped");
}

#[tokio::test]
async fn an_invalid_request_is_refused_before_the_provider_sees_it() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let mut wire = request_to_proto(request("text", vec![Block::text("hi")])).unwrap();
    wire.model.clear();
    let status = f.provider.complete(wire).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("model"), "{status}");
}

/// Uploads `bytes` as the core does before a `Complete`.
async fn put(plugin: &mut PluginServiceClient<GrpcChannel>, bytes: &[u8]) -> BlobRef {
    let chunk = |part| PutBlobRequest {
        chunk: Some(BlobChunk { part: Some(part) }),
    };
    plugin
        .put_blob(stream::iter([
            chunk(blob_chunk::Part::Header(BlobRef {
                id: String::new(),
                media_type: "image/png".into(),
                size: bytes.len() as u64,
                name: None,
            })),
            chunk(blob_chunk::Part::Data(bytes.to_vec())),
        ]))
        .await
        .unwrap()
        .into_inner()
        .blob
        .unwrap()
}

fn image(handle: &BlobRef) -> Block {
    Block::Image {
        media: MediaRef {
            id: MediaId::new(handle.id.as_str()).unwrap(),
            media_type: handle.media_type.clone(),
            size: handle.size,
            name: None,
        },
    }
}

fn outbound_file(data: &Path, id: &str) -> PathBuf {
    data.join("doozers-sdk/outbound").join(id)
}

#[tokio::test]
async fn complete_reads_blobs_the_core_put_and_frees_them_when_the_stream_ends() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let one = put(&mut f.plugin, b"one").await;
    let two = put(&mut f.plugin, b"two").await;
    let file = outbound_file(f.data.path(), &one.id);
    assert!(file.exists());

    // A blob in a tool result counts too, and one used twice is read twice and freed once.
    let content = vec![Block::text("look"), image(&one), image(&two), image(&one)];
    let mut stream = f.complete(&request("media", content)).await.unwrap();
    let (events, status) = collect(&mut stream).await;
    assert!(status.is_none());
    assert_eq!(
        events[1],
        CompletionEvent::TextDelta {
            index: 0,
            text: "one,two,one".into()
        }
    );
    drop(stream);
    let both = [file, outbound_file(f.data.path(), &two.id)];
    f.until("the outbound blobs to go", || {
        both.iter().all(|file| !file.exists())
    })
    .await;

    // The handles were good for that one call only.
    let status = f
        .complete(&request("media", vec![image(&one)]))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("unknown blob handle"), "{status}");
}

#[tokio::test]
async fn a_blob_is_kept_while_a_stream_that_uses_it_is_open_and_freed_when_it_is_dropped() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let blob = put(&mut f.plugin, b"png").await;
    let file = outbound_file(f.data.path(), &blob.id);
    let stream = f
        .complete(&request("hold", vec![image(&blob)]))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(file.exists(), "the open call still uses it");
    // The core dropping the call (a cancelled turn) cancels it and frees the blob.
    drop(stream);
    f.until("the blob to go", || !file.exists()).await;
    f.gate.add_permits(1);
}

#[tokio::test]
async fn the_plugin_stopping_ends_an_open_stream_as_unavailable() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    let mut stream = f
        .complete(&request("hold", vec![Block::text("hi")]))
        .await
        .unwrap();
    f.shutdown.cancel();
    let (events, status) = collect(&mut stream).await;
    assert!(events.is_empty());
    let status = status.expect("the stream ends with a status");
    assert_eq!(status.code(), Code::Unavailable);
    assert!(status.message().contains("shutting down"), "{status}");
}

#[tokio::test]
async fn shutdown_cancels_the_token_of_a_launched_plugin() {
    let mut f = fixture().await;
    f.configure("{}").await.unwrap();
    f.plugin.shutdown(ShutdownRequest::default()).await.unwrap();
    assert!(f.shutdown.is_cancelled());
}

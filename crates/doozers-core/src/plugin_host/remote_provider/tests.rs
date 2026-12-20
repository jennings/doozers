//! `RemoteProvider` against a fake plugin served in this process over a socket pair: failures and
//! timings the SDK-based echo plugin can't produce. The echo plugin's end-to-end tests are in
//! `plugins/doozers-provider-echo/tests`.

use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::{Mutex, MutexGuard, PoisonError};

use doozers_proto::plugin::v1::plugin_service_server::{PluginService, PluginServiceServer};
use doozers_proto::plugin::v1::{
    ConfigureRequest, ConfigureResponse, DescribeRequest, DescribeResponse, GetBlobRequest,
    GetBlobResponse, PutBlobRequest, PutBlobResponse, ReleaseBlobRequest, ReleaseBlobResponse,
    ShutdownRequest, ShutdownResponse, blob_chunk,
};
use doozers_proto::provider::v1::provider_service_server::{
    ProviderService, ProviderServiceServer,
};
use doozers_proto::provider::v1::{self as pb, CompleteRequest, ListModelsResponse};
use doozers_proto::types::v1 as wire;
use doozers_store::{BlobMeta, Store};
use doozers_types::{
    Block, BlockKind, GenerationParams, Message, MessageMeta, Role, StopReason, Timestamp, Usage,
};
use tonic::{Request, Response, Status};

use super::*;
use crate::config::Secret;

/// A secret of the instance, which must never reach a log or an error.
const SECRET: &str = "hunter2-secret";

/// How the fake plugin answers `Complete`.
#[derive(Clone, Default)]
enum Answer {
    /// A text answer: one block, `Usage`, and `Stop`.
    #[default]
    Text,
    /// The call fails with this status.
    Fails(Status),
    /// One text delta, and then the stream fails with this status.
    FailsInTheStream(Status),
    /// The call never answers.
    HangsBeforeTheStream,
    /// One text delta, and then nothing more.
    HangsInTheStream,
    /// A response with no event.
    Invalid,
}

/// What the fake plugin does and saw.
#[derive(Default)]
struct State {
    answer: Answer,
    /// `PutBlob` uploads: the header and the data.
    puts: Vec<(wire::BlobRef, Vec<u8>)>,
    /// `Complete` requests.
    completes: Vec<CompleteRequest>,
    /// What `ListModels` returns.
    models: Vec<pb::ModelInfo>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<State>>);

fn state(fake: &Fake) -> MutexGuard<'_, State> {
    fake.0.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait]
impl PluginService for Fake {
    type GetBlobStream = BoxStream<'static, std::result::Result<GetBlobResponse, Status>>;

    async fn describe(
        &self,
        _: Request<DescribeRequest>,
    ) -> std::result::Result<Response<DescribeResponse>, Status> {
        Err(Status::unimplemented("not in this test"))
    }

    async fn configure(
        &self,
        _: Request<ConfigureRequest>,
    ) -> std::result::Result<Response<ConfigureResponse>, Status> {
        Err(Status::unimplemented("not in this test"))
    }

    async fn shutdown(
        &self,
        _: Request<ShutdownRequest>,
    ) -> std::result::Result<Response<ShutdownResponse>, Status> {
        Err(Status::unimplemented("not in this test"))
    }

    async fn put_blob(
        &self,
        request: Request<Streaming<PutBlobRequest>>,
    ) -> std::result::Result<Response<PutBlobResponse>, Status> {
        let mut chunks = request.into_inner();
        let mut header = None;
        let mut data = Vec::new();
        while let Some(chunk) = chunks.message().await? {
            match chunk.chunk.and_then(|c| c.part) {
                Some(blob_chunk::Part::Header(h)) => header = Some(h),
                Some(blob_chunk::Part::Data(d)) => data.extend(d),
                None => return Err(Status::invalid_argument("empty chunk")),
            }
        }
        let header = header.ok_or_else(|| Status::invalid_argument("no header"))?;
        let mut state = state(self);
        let blob = wire::BlobRef {
            id: format!("put-{}", state.puts.len() + 1),
            ..header.clone()
        };
        state.puts.push((header, data));
        Ok(Response::new(PutBlobResponse { blob: Some(blob) }))
    }

    async fn get_blob(
        &self,
        _: Request<GetBlobRequest>,
    ) -> std::result::Result<Response<Self::GetBlobStream>, Status> {
        Err(Status::unimplemented("not in this test"))
    }

    async fn release_blob(
        &self,
        _: Request<ReleaseBlobRequest>,
    ) -> std::result::Result<Response<ReleaseBlobResponse>, Status> {
        Ok(Response::new(ReleaseBlobResponse {}))
    }
}

fn delta(text: &str) -> pb::CompleteResponse {
    pb::CompleteResponse {
        event: Some(pb::complete_response::Event::TextDelta(pb::TextDelta {
            index: 0,
            text: text.into(),
        })),
    }
}

fn answer_events() -> Vec<std::result::Result<pb::CompleteResponse, Status>> {
    use pb::complete_response::Event;
    [
        Event::BlockStart(pb::BlockStart {
            index: 0,
            kind: wire::BlockKind::Text.into(),
            tool: None,
        }),
        Event::TextDelta(pb::TextDelta {
            index: 0,
            text: "hello".into(),
        }),
        Event::BlockStop(pb::BlockStop {
            index: 0,
            block: Some(wire::Block {
                block: Some(wire::block::Block::Text(wire::TextBlock {
                    text: "hello".into(),
                })),
            }),
        }),
        Event::Usage(wire::Usage {
            input_tokens: 3,
            output_tokens: 1,
            ..wire::Usage::default()
        }),
        Event::Stop(pb::Stop {
            reason: wire::StopReason::EndTurn.into(),
        }),
    ]
    .into_iter()
    .map(|event| Ok(pb::CompleteResponse { event: Some(event) }))
    .collect()
}

#[async_trait]
impl ProviderService for Fake {
    type CompleteStream = BoxStream<'static, std::result::Result<pb::CompleteResponse, Status>>;

    async fn list_models(
        &self,
        _: Request<ListModelsRequest>,
    ) -> std::result::Result<Response<ListModelsResponse>, Status> {
        Ok(Response::new(ListModelsResponse {
            models: state(self).models.clone(),
        }))
    }

    async fn complete(
        &self,
        request: Request<CompleteRequest>,
    ) -> std::result::Result<Response<Self::CompleteStream>, Status> {
        let answer = {
            let mut state = state(self);
            state.completes.push(request.into_inner());
            state.answer.clone()
        };
        match answer {
            Answer::Text => Ok(Response::new(stream::iter(answer_events()).boxed())),
            Answer::Fails(status) => Err(status),
            Answer::FailsInTheStream(status) => Ok(Response::new(
                stream::iter([Ok(delta("par")), Err(status)]).boxed(),
            )),
            Answer::HangsBeforeTheStream => std::future::pending().await,
            Answer::HangsInTheStream => Ok(Response::new(
                stream::iter([Ok(delta("par"))])
                    .chain(stream::pending())
                    .boxed(),
            )),
            Answer::Invalid => Ok(Response::new(
                stream::iter([Ok(pb::CompleteResponse { event: None })]).boxed(),
            )),
        }
    }
}

struct Harness {
    provider: RemoteProvider,
    fake: Fake,
    blobs: BlobStore,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn new(limits: ProviderLimits) -> Self {
        let (core_end, plugin_end) = StdUnixStream::pair().unwrap();
        plugin_end.set_nonblocking(true).unwrap();
        let io = tokio::net::UnixStream::from_std(plugin_end).unwrap();
        let fake = Fake(Arc::default());
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(PluginServiceServer::new(fake.clone()))
                .add_service(ProviderServiceServer::new(fake.clone()))
                .serve_with_incoming(
                    stream::iter([Ok::<_, std::io::Error>(io)]).chain(stream::pending()),
                ),
        );
        let connection = PluginConnection::connect(core_end, &Secret::new("token"))
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("doozers.db")).await.unwrap();
        let blobs = BlobStore::open(dir.path().join("blobs"), store)
            .await
            .unwrap();
        let provider = RemoteProvider::from_parts(
            &InstanceName::new("fake").unwrap(),
            &connection,
            Secrets::new(vec![Secret::new(SECRET)]),
            &tracing::Span::none(),
            blobs.clone(),
            limits,
        );
        Self {
            provider,
            fake,
            blobs,
            _dir: dir,
        }
    }

    fn answer(&self, answer: Answer) {
        state(&self.fake).answer = answer;
    }

    /// A blob in the store, as a media reference.
    async fn media(&self, content: &'static [u8], media_type: &str) -> doozers_types::MediaRef {
        let meta = BlobMeta {
            media_type: media_type.into(),
            name: Some("pic".into()),
        };
        self.blobs
            .put(content, 1000, meta, Timestamp::now())
            .await
            .unwrap()
    }
}

fn request(content: Vec<Block>) -> CompletionRequest {
    CompletionRequest {
        model: "m1".into(),
        system: vec![Block::text("be brief")],
        messages: vec![Message {
            role: Role::User,
            content,
            meta: MessageMeta::new(Timestamp::now()),
        }],
        tools: vec![],
        params: GenerationParams::default(),
    }
}

async fn collect(
    provider: &RemoteProvider,
    request: CompletionRequest,
) -> Result<Vec<CompletionEvent>> {
    provider
        .complete(request)
        .await?
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

#[tokio::test]
async fn the_models_come_from_the_plugin() {
    let h = Harness::new(ProviderLimits::default()).await;
    state(&h.fake).models = vec![pb::ModelInfo {
        id: "m1".into(),
        display_name: Some("Model one".into()),
        context_window: Some(8000),
        max_output_tokens: None,
        media_types: vec!["image/png".into()],
        reasoning: true,
    }];
    let models = h.provider.list_models().await.unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "m1");
    assert_eq!(models[0].context_window, Some(8000));
    assert!(models[0].accepts("image/png") && models[0].reasoning);

    // A model with no id breaks the protocol.
    state(&h.fake).models = vec![pb::ModelInfo::default()];
    let error = h.provider.list_models().await.unwrap_err();
    assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
}

#[tokio::test]
async fn a_completion_streams_the_plugins_events() {
    let h = Harness::new(ProviderLimits::default()).await;
    let events = collect(&h.provider, request(vec![Block::text("hi")]))
        .await
        .unwrap();
    assert_eq!(
        events,
        vec![
            CompletionEvent::BlockStart {
                index: 0,
                kind: BlockKind::Text,
                tool: None
            },
            CompletionEvent::TextDelta {
                index: 0,
                text: "hello".into()
            },
            CompletionEvent::BlockStop {
                index: 0,
                block: Block::text("hello")
            },
            CompletionEvent::Usage(Usage {
                input_tokens: 3,
                output_tokens: 1,
                ..Usage::default()
            }),
            CompletionEvent::Stop(StopReason::EndTurn),
        ]
    );
    let sent = &state(&h.fake).completes[0];
    assert_eq!(sent.model, "m1");
    assert_eq!(sent.messages.len(), 1);
    assert_eq!(sent.system.len(), 1);
}

#[tokio::test]
async fn media_is_uploaded_once_and_the_request_carries_the_plugins_handles() {
    let h = Harness::new(ProviderLimits::default()).await;
    let image = h.media(b"png-bytes", "image/png").await;
    let request = request(vec![
        Block::text("look"),
        Block::Image {
            media: image.clone(),
        },
        Block::Image {
            media: image.clone(),
        },
    ]);
    collect(&h.provider, request).await.unwrap();
    let state = state(&h.fake);
    // The same blob twice is one upload, whose header carries the core's id.
    assert_eq!(state.puts.len(), 1);
    let (header, data) = &state.puts[0];
    assert_eq!(header.id, image.id.as_str());
    assert_eq!(header.media_type, "image/png");
    assert_eq!(data, b"png-bytes");
    // And the request has the plugin's handle for it, in both blocks.
    let handles: Vec<&str> = state.completes[0].messages[0]
        .content
        .iter()
        .filter_map(|block| match &block.block {
            Some(wire::block::Block::Image(wire::ImageBlock { media: Some(media) })) => {
                Some(media.id.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(handles, ["put-1", "put-1"]);
}

#[tokio::test]
async fn media_that_isnt_stored_fails_the_completion_before_it_is_sent() {
    let h = Harness::new(ProviderLimits::default()).await;
    let mut image = h.media(b"png-bytes", "image/png").await;
    image.id = doozers_types::MediaId::new("0".repeat(64)).unwrap();
    let error = h
        .provider
        .complete(request(vec![Block::Image { media: image }]))
        .await
        .err()
        .expect("an error");
    assert!(matches!(error, Error::NotFound(_)), "{error:?}");
    assert!(state(&h.fake).completes.is_empty());
}

#[tokio::test]
async fn unavailable_is_retryable_and_the_secret_is_scrubbed() {
    let h = Harness::new(ProviderLimits::default()).await;
    h.answer(Answer::Fails(Status::unavailable(format!(
        "overloaded, key {SECRET}"
    ))));
    let error = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .err()
        .expect("an error");
    assert!(error.is_retryable(), "{error:?}");
    let text = error.to_string();
    assert!(text.contains("overloaded"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
}

#[tokio::test]
async fn the_plugins_own_failures_are_not_retried() {
    let h = Harness::new(ProviderLimits::default()).await;
    h.answer(Answer::Fails(Status::internal("the key is refused")));
    let error = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .err()
        .expect("an error");
    assert!(!error.is_retryable(), "{error:?}");
    assert!(error.to_string().contains("the key is refused"), "{error}");

    h.answer(Answer::Fails(Status::invalid_argument("bad model")));
    let error = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .err()
        .expect("an error");
    assert!(matches!(error, Error::InvalidRequest(_)), "{error:?}");
}

#[tokio::test]
async fn a_stream_that_fails_part_way_ends_with_the_error() {
    let h = Harness::new(ProviderLimits::default()).await;
    h.answer(Answer::FailsInTheStream(Status::unavailable(format!(
        "rate limited {SECRET}"
    ))));
    let mut events = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .unwrap();
    assert!(matches!(
        events.next().await,
        Some(Ok(CompletionEvent::TextDelta { .. }))
    ));
    let error = events.next().await.unwrap().unwrap_err();
    assert!(error.is_retryable(), "{error:?}");
    assert!(!error.to_string().contains(SECRET), "{error}");
    // Nothing follows an error.
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn an_event_that_breaks_the_protocol_ends_the_stream() {
    let h = Harness::new(ProviderLimits::default()).await;
    h.answer(Answer::Invalid);
    let mut events = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .unwrap();
    let error = events.next().await.unwrap().unwrap_err();
    assert!(!error.is_retryable(), "{error:?}");
    assert!(events.next().await.is_none());
}

fn limits(deadline_secs: u64, concurrency: usize) -> ProviderLimits {
    ProviderLimits {
        deadline: Duration::from_secs(deadline_secs),
        concurrency,
    }
}

#[tokio::test(start_paused = true)]
async fn a_call_that_doesnt_answer_in_time_is_unavailable() {
    let h = Harness::new(limits(10, 4)).await;
    h.answer(Answer::HangsBeforeTheStream);
    let start = Instant::now();
    let error = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .err()
        .expect("an error");
    assert_eq!(start.elapsed(), Duration::from_secs(10));
    assert!(error.is_retryable(), "{error:?}");
}

#[tokio::test(start_paused = true)]
async fn the_deadline_covers_the_whole_stream() {
    let h = Harness::new(limits(10, 4)).await;
    h.answer(Answer::HangsInTheStream);
    let start = Instant::now();
    let mut events = h
        .provider
        .complete(request(vec![Block::text("hi")]))
        .await
        .unwrap();
    assert!(matches!(
        events.next().await,
        Some(Ok(CompletionEvent::TextDelta { .. }))
    ));
    let error = events.next().await.unwrap().unwrap_err();
    // One deadline from the call, not one per event.
    assert_eq!(start.elapsed(), Duration::from_secs(10));
    assert!(error.is_retryable(), "{error:?}");
    assert!(events.next().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn completions_beyond_the_limit_wait_for_a_stream_to_be_dropped() {
    let h = Harness::new(limits(10, 1)).await;
    h.answer(Answer::HangsInTheStream);
    let first = h
        .provider
        .complete(request(vec![Block::text("one")]))
        .await
        .unwrap();
    // The one permit is held until the stream is dropped, so the second waits out its deadline
    // and never reaches the plugin.
    let error = h
        .provider
        .complete(request(vec![Block::text("two")]))
        .await
        .err()
        .expect("an error");
    assert!(error.is_retryable(), "{error:?}");
    assert_eq!(state(&h.fake).completes.len(), 1);
    drop(first);
    h.answer(Answer::Text);
    let events = collect(&h.provider, request(vec![Block::text("three")]))
        .await
        .unwrap();
    assert!(matches!(events.last(), Some(CompletionEvent::Stop(_))));
}

//! `doozers-provider-echo`: a provider plugin for testing the plugin host, never for real use.
//!
//! It serves models that reply with what they were asked, or with what a test scripted. Tests
//! drive it through files in its data directory (`DOOZERS_PLUGIN_DATA`):
//!
//! - `script/*.json`: the completions to give, one file for each, in file-name order. A completion
//!   takes the first file and deletes it. Write the file elsewhere and rename it in. With none
//!   left, a completion replies `echo: <the last user message's text>`, adding a line for each
//!   attachment of that message (`[<media type>, <n> bytes: <text>]`). A script is one of:
//!   - `{"blocks": [<Block as doozers-types JSON>], "stop": "end_turn"}`: those blocks, each
//!     streamed in two deltas. `stop` is optional: `tool_use` if there is a tool use block, else
//!     `end_turn`.
//!   - `{"fail": {"kind": "unavailable", "message": "...", "after_text": "..."}}`: the call fails,
//!     with `UNAVAILABLE` (`unavailable`), `INTERNAL` (`other`), or `INVALID_ARGUMENT`
//!     (`invalid`). With `after_text`, the stream first sends that text and fails after it.
//!   - `{"hang": true}`: the stream starts and then sends nothing, until the call is dropped.
//! - `requests.jsonl`: one line for each completion, `{"model": ..., "system": [...], "tools": [...],
//!   "messages": [{"role": "user", "blocks": [...]}]}`, with each attachment's bytes read back
//!   through the SDK as UTF-8 (lossy).
//! - `completions.jsonl`: one line for each completion that ended: `{"ended": "done" | "dropped"}`.
//!
//! Config (all optional): `models` (default `["echo-1"]`), `media_types` (default `["image/png",
//! "text/plain"]`), and `token`, a secret that nothing uses, so tests can see where secrets go.
//! Unknown keys are refused.
//!
//! Run as a remote plugin (PLAN section 7.6) with the SDK's `serve` subcommand, e.g.
//! `doozers-provider-echo serve --listen 127.0.0.1:0 --data <dir> --no-auth`. It prints
//! `listening on <address>` to stdout once it listens (useful with port 0). Doozers launches it
//! with `socket`.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::task::{Context, Poll};

use doozers_plugin_sdk::doozers_types::{
    Block, BlockKind, CompletionEvent, CompletionRequest, Error, InstanceField, MediaRef,
    ModelInfo, Provider, Result, Role, StopReason, Usage,
};
use doozers_plugin_sdk::{Blobs, Configure, ProviderPlugin, async_trait};
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, Stream, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tracing_subscriber::EnvFilter;

/// Where tests drop the completions to give.
const SCRIPT_DIR: &str = "script";
/// Where requests are recorded.
const REQUESTS_FILE: &str = "requests.jsonl";
/// Where the end of each completion is recorded.
const COMPLETIONS_FILE: &str = "completions.jsonl";

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_env("DOOZERS_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    ProviderPlugin::new("echo", env!("CARGO_PKG_VERSION"))
        .media_types(default_media_types())
        .reasoning(true)
        .instance_fields(instance_fields())
        .run(Echo::configure)
        .await
}

/// The settings of an instance, as `Describe` declares them: the keys of [`Config`].
fn instance_fields() -> Vec<InstanceField> {
    vec![
        InstanceField::string_list("models")
            .label("Models")
            .help("The ids of the models the provider serves. Default: `echo-1`."),
        InstanceField::string_list("media_types")
            .label("Media types")
            .help("What every model accepts as input blocks. Default: `image/png`, `text/plain`."),
        InstanceField::string("token")
            .label("Token")
            .help("Unused: a secret setting, so tests can see where secrets go.")
            .secret(),
    ]
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_models")]
    models: Vec<String>,
    #[serde(default = "default_media_types")]
    media_types: Vec<String>,
    /// Unused. Declared as a secret so tests can see where the core keeps secrets.
    #[serde(default)]
    #[allow(dead_code)]
    token: Option<String>,
}

fn default_models() -> Vec<String> {
    vec!["echo-1".into()]
}

fn default_media_types() -> Vec<String> {
    vec!["image/png".into(), "text/plain".into()]
}

/// One `script/*.json` file.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Script {
    Blocks(Blocks),
    Fail(Fail),
    /// `{"hang": true}`: only the shape is read.
    #[allow(dead_code)]
    Hang(Hang),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Blocks {
    blocks: Vec<Block>,
    #[serde(default)]
    stop: Option<StopReason>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fail {
    fail: Failure,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hang {
    #[allow(dead_code)]
    hang: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    kind: FailureKind,
    message: String,
    #[serde(default)]
    after_text: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FailureKind {
    Unavailable,
    Other,
    Invalid,
}

impl Failure {
    fn error(&self) -> Error {
        match self.kind {
            FailureKind::Unavailable => Error::unavailable(self.message.clone()),
            FailureKind::Other => Error::other(self.message.clone()),
            FailureKind::Invalid => Error::InvalidRequest(self.message.clone()),
        }
    }
}

/// One `completions.jsonl` line.
#[derive(Serialize)]
struct Ended {
    ended: &'static str,
}

struct Echo {
    config: Config,
    data_dir: PathBuf,
    blobs: Blobs,
}

impl Echo {
    async fn configure(ctx: Configure) -> Result<Self> {
        let config: Config = ctx.parse_config()?;
        let data_dir = ctx.data_dir().to_owned();
        tokio::fs::create_dir_all(data_dir.join(SCRIPT_DIR))
            .await
            .map_err(Error::other)?;
        tracing::info!(
            instance = ctx.instance(),
            ?config,
            "echo provider configured"
        );
        Ok(Self {
            config,
            data_dir,
            blobs: ctx.blobs().clone(),
        })
    }

    /// The first script, taken out of `script/`.
    async fn take_script(&self) -> Result<Option<Script>> {
        let dir = self.data_dir.join(SCRIPT_DIR);
        let mut first: Option<PathBuf> = None;
        let mut entries = tokio::fs::read_dir(&dir).await.map_err(Error::other)?;
        while let Some(entry) = entries.next_entry().await.map_err(Error::other)? {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && first.as_ref().is_none_or(|first| path < *first)
            {
                first = Some(path);
            }
        }
        let Some(path) = first else {
            return Ok(None);
        };
        let bytes = tokio::fs::read(&path).await.map_err(Error::other)?;
        tokio::fs::remove_file(&path).await.map_err(Error::other)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Error::other(format!("bad script {}: {e}", path.display())))
    }

    /// `block` as JSON, with an attachment's bytes read back.
    fn summarize<'a>(&'a self, block: &'a Block) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            Ok(match block {
                Block::Text { text } => json!({"type": "text", "text": text}),
                Block::Image { media } | Block::Audio { media } | Block::Document { media, .. } => {
                    self.media(block.kind(), media).await?
                }
                Block::ToolUse { id, name, input } => {
                    json!({"type": "tool_use", "id": id, "name": name, "input": input})
                }
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let mut inner = Vec::new();
                    for block in content {
                        inner.push(self.summarize(block).await?);
                    }
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "is_error": is_error,
                        "content": inner,
                    })
                }
                other => serde_json::to_value(other).map_err(Error::other)?,
            })
        })
    }

    async fn media(&self, kind: BlockKind, media: &MediaRef) -> Result<Value> {
        let bytes = self.blobs.read(media).await?;
        Ok(json!({
            "type": serde_json::to_value(kind).map_err(Error::other)?,
            "media_type": media.media_type,
            "size": bytes.len(),
            "text": String::from_utf8_lossy(&bytes),
        }))
    }

    /// Records `request` in `requests.jsonl`, and returns what an unscripted completion says.
    async fn record(&self, request: &CompletionRequest) -> Result<String> {
        let mut system = Vec::new();
        for block in &request.system {
            system.push(self.summarize(block).await?);
        }
        let mut messages = Vec::new();
        let mut reply = String::new();
        for message in &request.messages {
            let mut blocks = Vec::new();
            for block in &message.content {
                blocks.push(self.summarize(block).await?);
            }
            if message.role == Role::User {
                reply = echo_of(&blocks);
            }
            messages.push(json!({"role": message.role, "blocks": blocks}));
        }
        let line = json!({
            "model": request.model,
            "system": system,
            "tools": request.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(),
            "messages": messages,
        });
        append_line(&self.data_dir.join(REQUESTS_FILE), &line).await?;
        Ok(reply)
    }
}

/// What an unscripted completion says to a user message made of `blocks` (as summarized): its text,
/// and a line for each attachment.
fn echo_of(blocks: &[Value]) -> String {
    let mut text = Vec::new();
    let mut attachments = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => text.push(block["text"].as_str().unwrap_or_default().to_owned()),
            Some("image" | "audio" | "document") => attachments.push(format!(
                "[{}, {} bytes: {}]",
                block["media_type"].as_str().unwrap_or_default(),
                block["size"],
                block["text"].as_str().unwrap_or_default(),
            )),
            _ => {}
        }
    }
    let mut reply = format!("echo: {}", text.join(" "));
    for attachment in attachments {
        reply.push('\n');
        reply.push_str(&attachment);
    }
    reply
}

#[async_trait]
impl Provider for Echo {
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Ok(self
            .config
            .models
            .iter()
            .map(|id| ModelInfo {
                id: id.clone(),
                display_name: Some(format!("Echo {id}")),
                context_window: Some(8192),
                max_output_tokens: Some(1024),
                media_types: self.config.media_types.clone(),
                reasoning: true,
            })
            .collect())
    }

    async fn complete(
        &self,
        req: CompletionRequest,
    ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
        if !self.config.models.contains(&req.model) {
            return Err(Error::InvalidRequest(format!("no model {:?}", req.model)));
        }
        let echo = self.record(&req).await?;
        let ended = self.data_dir.join(COMPLETIONS_FILE);
        match self.take_script().await? {
            None => Ok(guard(
                stream::iter(events_of(vec![Block::text(echo)], StopReason::EndTurn))
                    .map(Ok)
                    .boxed(),
                ended,
            )),
            Some(Script::Blocks(Blocks { blocks, stop })) => {
                let stop = stop.unwrap_or_else(|| {
                    if blocks.iter().any(|b| b.kind() == BlockKind::ToolUse) {
                        StopReason::ToolUse
                    } else {
                        StopReason::EndTurn
                    }
                });
                Ok(guard(
                    stream::iter(events_of(blocks, stop)).map(Ok).boxed(),
                    ended,
                ))
            }
            Some(Script::Fail(Fail { fail: failure })) => match &failure.after_text {
                None => Err(failure.error()),
                Some(text) => {
                    let start = [
                        CompletionEvent::BlockStart {
                            index: 0,
                            kind: BlockKind::Text,
                            tool: None,
                        },
                        CompletionEvent::TextDelta {
                            index: 0,
                            text: text.clone(),
                        },
                    ];
                    Ok(guard(
                        stream::iter(start)
                            .map(Ok)
                            .chain(stream::once(async move { Err(failure.error()) }))
                            .boxed(),
                        ended,
                    ))
                }
            },
            Some(Script::Hang(_)) => Ok(guard(
                stream::iter([CompletionEvent::BlockStart {
                    index: 0,
                    kind: BlockKind::Text,
                    tool: None,
                }])
                .map(Ok)
                .chain(stream::pending())
                .boxed(),
                ended,
            )),
        }
    }
}

/// The events that stream `blocks` and end with `stop`: each block starts, is streamed in two
/// deltas, and ends with the complete block.
fn events_of(blocks: Vec<Block>, stop: StopReason) -> Vec<CompletionEvent> {
    let mut events = Vec::new();
    for (index, block) in (0..).zip(blocks) {
        match &block {
            Block::Text { text } => {
                events.push(CompletionEvent::BlockStart {
                    index,
                    kind: BlockKind::Text,
                    tool: None,
                });
                for part in halves(text) {
                    events.push(CompletionEvent::TextDelta { index, text: part });
                }
            }
            Block::ToolUse { id, name, input } => {
                events.push(CompletionEvent::BlockStart {
                    index,
                    kind: BlockKind::ToolUse,
                    tool: Some((id.clone(), name.clone())),
                });
                for part in halves(&input.to_string()) {
                    events.push(CompletionEvent::ToolInputDelta {
                        index,
                        partial_json: part,
                    });
                }
            }
            Block::Reasoning {
                text: Some(text), ..
            } => {
                events.push(CompletionEvent::BlockStart {
                    index,
                    kind: BlockKind::Reasoning,
                    tool: None,
                });
                for part in halves(text) {
                    events.push(CompletionEvent::ReasoningDelta { index, text: part });
                }
            }
            other => events.push(CompletionEvent::BlockStart {
                index,
                kind: other.kind(),
                tool: None,
            }),
        }
        events.push(CompletionEvent::BlockStop { index, block });
    }
    events.push(CompletionEvent::Usage(Usage {
        input_tokens: 10,
        output_tokens: 5,
        ..Usage::default()
    }));
    events.push(CompletionEvent::Stop(stop));
    events
}

/// `text` in two parts, split at a character boundary near the middle.
fn halves(text: &str) -> [String; 2] {
    let mid = text
        .char_indices()
        .map(|(i, _)| i)
        .nth(text.chars().count() / 2)
        .unwrap_or(0);
    let (a, b) = text.split_at(mid);
    [a.to_owned(), b.to_owned()]
}

/// `events`, recording in `ended` how the completion ended: `done` once it has sent its `Stop` or
/// an error, or been read to its end, and `dropped` when the core drops it first.
fn guard(
    events: BoxStream<'static, Result<CompletionEvent>>,
    ended: PathBuf,
) -> BoxStream<'static, Result<CompletionEvent>> {
    Guarded {
        events,
        ending: Ending { path: ended },
        finished: false,
    }
    .boxed()
}

struct Guarded {
    events: BoxStream<'static, Result<CompletionEvent>>,
    ending: Ending,
    finished: bool,
}

impl Stream for Guarded {
    type Item = Result<CompletionEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = self.events.poll_next_unpin(cx);
        if !self.finished
            && let Poll::Ready(item) = &polled
            && matches!(item, None | Some(Err(_) | Ok(CompletionEvent::Stop(_))))
        {
            self.finished = true;
            self.ending.record("done");
        }
        polled
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        if !self.finished {
            self.ending.record("dropped");
        }
    }
}

/// Where the end of a completion is recorded.
struct Ending {
    path: PathBuf,
}

impl Ending {
    fn record(&self, how: &'static str) {
        let mut line = serde_json::to_vec(&Ended { ended: how }).unwrap_or_default();
        line.push(b'\n');
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| io::Write::write_all(&mut file, &line));
        if let Err(error) = appended {
            tracing::warn!(path = %self.path.display(), %error, "cannot record a completion's end");
        }
    }
}

/// Appends one JSON line and syncs it, so a test reading the file sees whole lines.
async fn append_line(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value).map_err(Error::other)?;
    line.push(b'\n');
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(Error::other)?;
    file.write_all(&line).await.map_err(Error::other)?;
    file.sync_data().await.map_err(Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_has_defaults_and_refuses_unknown_keys() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.models, ["echo-1"]);
        assert_eq!(config.media_types, ["image/png", "text/plain"]);
        let err = serde_json::from_str::<Config>(r#"{"model": ["x"]}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field `model`"), "{err}");
    }

    #[test]
    fn the_declared_fields_are_the_configs_keys() {
        use doozers_plugin_sdk::doozers_types::{
            check_fields, example_settings, validate_settings,
        };

        let fields = instance_fields();
        check_fields(&fields).unwrap();
        let config: Config = serde_json::from_value(example_settings(&fields)).unwrap();
        assert!(!config.models.is_empty());
        assert_eq!(validate_settings(&fields, &json!({})), Ok(()));
        assert!(validate_settings(&fields, &json!({ "model": ["x"] })).is_err());
    }

    #[test]
    fn scripts_parse() {
        let blocks: Script = serde_json::from_value(
            json!({"blocks": [{"type": "text", "text": "hi"}], "stop": "end_turn"}),
        )
        .unwrap();
        assert!(matches!(
            blocks,
            Script::Blocks(Blocks { stop: Some(_), .. })
        ));
        let fail: Script = serde_json::from_value(
            json!({"fail": {"kind": "unavailable", "message": "busy", "after_text": "par"}}),
        )
        .unwrap();
        let Script::Fail(Fail { fail: failure }) = fail else {
            panic!("not a failure");
        };
        assert!(failure.error().is_retryable());
        assert!(matches!(
            serde_json::from_value::<Script>(json!({"hang": true})),
            Ok(Script::Hang(_))
        ));
        assert!(serde_json::from_value::<Script>(json!({"hang": true, "blocks": []})).is_err());
    }

    #[test]
    fn events_stream_each_block_in_two_deltas() {
        let events = events_of(
            vec![
                Block::text("hello"),
                Block::ToolUse {
                    id: "t1".into(),
                    name: "met__weather".into(),
                    input: json!({"city": "Oslo"}),
                },
            ],
            StopReason::ToolUse,
        );
        let deltas = events
            .iter()
            .filter(|e| matches!(e, CompletionEvent::TextDelta { .. }))
            .count();
        assert_eq!(deltas, 2);
        assert!(matches!(
            &events[events.len() - 1],
            CompletionEvent::Stop(StopReason::ToolUse)
        ));
        let input: String = events
            .iter()
            .filter_map(|e| match e {
                CompletionEvent::ToolInputDelta { partial_json, .. } => Some(partial_json.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(input, r#"{"city":"Oslo"}"#);
    }

    #[test]
    fn a_reply_names_the_text_and_each_attachment() {
        let blocks = [
            json!({"type": "text", "text": "look"}),
            json!({"type": "image", "media_type": "image/png", "size": 3, "text": "abc"}),
        ];
        assert_eq!(echo_of(&blocks), "echo: look\n[image/png, 3 bytes: abc]");
        assert_eq!(halves("héllo"), ["hé".to_owned(), "llo".to_owned()]);
    }
}

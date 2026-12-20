//! Conversions between `doozers-types`' provider types and the `doozers.provider.v1` and
//! `doozers.types.v1` wire types, by moving fields, following the mapping tables in
//! `Docs/technical/protocols.md`.
//!
//! The same rules as the rest of [`convert`](super): wire to domain validates (ids are checked,
//! unspecified enum values and unset `oneof`s are refused, as [`Error::InvalidRequest`] or
//! [`Error::InvalidId`]), and domain to wire fails only for a variant of a `#[non_exhaustive]`
//! domain enum this version doesn't know. The SDK uses the plugin's direction of each (requests
//! from the wire, responses to it); the other is public for the core's `RemoteProvider` adapter
//! and for tests.
//!
//! Media are converted as the SDK's handles ([`media_to_proto`](super::media_to_proto) and
//! [`media_from_proto`](super::media_from_proto)): a request's blocks carry the core's SHA-256 ids.
//! An adapter that uploads each blob with `PutBlob` replaces the ids with the handles it got back
//! ([`replace_media`]) before it sends the request.
//!
//! `MessageMeta::job` isn't on the wire: it only tells a channel that a message was a job's prompt,
//! which a provider has no use for. A message read from the wire has none.

use std::collections::HashMap;

use doozers_proto::provider::v1 as pb;
use doozers_proto::types::v1 as wire;
use doozers_types::{
    Block, BlockKind, CacheRetention, CompletionEvent, CompletionRequest, GenerationParams,
    MediaId, MediaRef, Message, MessageMeta, ModelInfo, Opaque, Result, Role, StopReason, ToolSpec,
    Usage, UserId,
};

use super::{invalid, media_from_proto, media_to_proto, timestamp_from_proto, timestamp_to_proto};

/// `ModelInfo` to its wire form.
pub fn model_to_proto(model: ModelInfo) -> pb::ModelInfo {
    pb::ModelInfo {
        id: model.id,
        display_name: model.display_name,
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
        media_types: model.media_types,
        reasoning: model.reasoning,
    }
}

/// A wire `ModelInfo` to the domain type. The id must not be empty.
pub fn model_from_proto(model: pb::ModelInfo) -> Result<ModelInfo> {
    if model.id.is_empty() {
        return Err(invalid("a model has no id"));
    }
    Ok(ModelInfo {
        id: model.id,
        display_name: model.display_name,
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
        media_types: model.media_types,
        reasoning: model.reasoning,
    })
}

/// A completion request to its wire form. Media keep the core's ids ([`replace_media`]).
pub fn request_to_proto(request: CompletionRequest) -> Result<pb::CompleteRequest> {
    Ok(pb::CompleteRequest {
        model: request.model,
        system: blocks_to_proto(request.system)?,
        messages: request
            .messages
            .into_iter()
            .map(message_to_proto)
            .collect::<Result<_>>()?,
        tools: request.tools.into_iter().map(tool_to_proto).collect(),
        params: Some(params_to_proto(&request.params)),
    })
}

/// A wire request to the domain type. The model must not be empty.
pub fn request_from_proto(request: pb::CompleteRequest) -> Result<CompletionRequest> {
    if request.model.is_empty() {
        return Err(invalid("model: missing"));
    }
    Ok(CompletionRequest {
        model: request.model,
        system: blocks_from_proto(request.system)?,
        messages: request
            .messages
            .into_iter()
            .map(message_from_proto)
            .collect::<Result<_>>()?,
        tools: request
            .tools
            .into_iter()
            .map(tool_from_proto)
            .collect::<Result<_>>()?,
        params: request.params.map(params_from_proto).unwrap_or_default(),
    })
}

/// The ids of the media in `request`, each once, in order of first use: what an adapter uploads
/// before it sends the request, and what the plugin keeps until the call ends.
pub fn request_media(request: &CompletionRequest) -> Vec<MediaRef> {
    fn walk<'a>(blocks: &'a [Block], found: &mut Vec<&'a MediaRef>) {
        for block in blocks {
            match block {
                Block::Image { media } | Block::Audio { media } | Block::Document { media, .. } => {
                    found.push(media);
                }
                Block::ToolResult { content, .. } => walk(content, found),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    walk(&request.system, &mut found);
    for message in &request.messages {
        walk(&message.content, &mut found);
    }
    let mut seen = std::collections::HashSet::new();
    found
        .into_iter()
        .filter(|media| seen.insert(&media.id))
        .cloned()
        .collect()
}

/// Replaces the id of each media reference in `request`, which carries the core's id, with the id
/// of the handle in `handles` for it. The rest of the reference stays as the block had it, since
/// blocks that share bytes can differ in name and media type. Fails for a reference that has no
/// handle, and leaves `request` as it was then.
///
/// # Errors
///
/// [`Error::InvalidRequest`](doozers_types::Error::InvalidRequest) naming the id.
pub fn replace_media(
    request: &mut pb::CompleteRequest,
    handles: &HashMap<MediaId, wire::BlobRef>,
) -> Result<()> {
    fn each(blocks: &[wire::Block], handles: &HashMap<MediaId, wire::BlobRef>) -> Result<()> {
        for block in blocks {
            match &block.block {
                Some(
                    wire::block::Block::Image(wire::ImageBlock { media: Some(media) })
                    | wire::block::Block::Audio(wire::AudioBlock { media: Some(media) })
                    | wire::block::Block::Document(wire::DocumentBlock {
                        media: Some(media), ..
                    }),
                ) => {
                    if !media_id(media).is_some_and(|id| handles.contains_key(&id)) {
                        return Err(invalid(format!("no upload for the media {}", media.id)));
                    }
                }
                Some(wire::block::Block::ToolResult(result)) => each(&result.content, handles)?,
                _ => {}
            }
        }
        Ok(())
    }
    fn apply(blocks: &mut [wire::Block], handles: &HashMap<MediaId, wire::BlobRef>) {
        for block in blocks {
            match &mut block.block {
                Some(
                    wire::block::Block::Image(wire::ImageBlock { media: Some(media) })
                    | wire::block::Block::Audio(wire::AudioBlock { media: Some(media) })
                    | wire::block::Block::Document(wire::DocumentBlock {
                        media: Some(media), ..
                    }),
                ) => {
                    if let Some(handle) = media_id(media).and_then(|id| handles.get(&id)) {
                        // Only the id: the blocks that share these bytes keep their own names and
                        // media types.
                        media.id.clone_from(&handle.id);
                    }
                }
                Some(wire::block::Block::ToolResult(result)) => {
                    apply(&mut result.content, handles);
                }
                _ => {}
            }
        }
    }
    each(&request.system, handles)?;
    for message in &request.messages {
        each(&message.content, handles)?;
    }
    apply(&mut request.system, handles);
    for message in &mut request.messages {
        apply(&mut message.content, handles);
    }
    Ok(())
}

fn media_id(media: &wire::BlobRef) -> Option<MediaId> {
    MediaId::new(media.id.as_str()).ok()
}

fn blocks_to_proto(blocks: Vec<Block>) -> Result<Vec<wire::Block>> {
    blocks.into_iter().map(block_to_proto).collect()
}

fn blocks_from_proto(blocks: Vec<wire::Block>) -> Result<Vec<Block>> {
    blocks.into_iter().map(block_from_proto).collect()
}

/// `Message` to its wire form.
pub fn message_to_proto(message: Message) -> Result<wire::Message> {
    let role = match message.role {
        Role::User => wire::Role::User,
        Role::Assistant => wire::Role::Assistant,
        other => return Err(invalid(format!("unsupported role {other:?}"))),
    };
    Ok(wire::Message {
        role: role.into(),
        content: blocks_to_proto(message.content)?,
        meta: Some(wire::MessageMeta {
            provider: message.meta.provider,
            model: message.meta.model,
            usage: message.meta.usage.map(usage_to_proto),
            at: Some(timestamp_to_proto(message.meta.at)),
            sender: message.meta.sender.map(|sender| sender.to_string()),
        }),
    })
}

/// A wire `Message` to the domain type. The role and `meta.at` must be set.
pub fn message_from_proto(message: wire::Message) -> Result<Message> {
    let role = match wire::Role::try_from(message.role) {
        Ok(wire::Role::User) => Role::User,
        Ok(wire::Role::Assistant) => Role::Assistant,
        _ => {
            return Err(invalid(format!(
                "message.role: unspecified or unknown value {}",
                message.role
            )));
        }
    };
    let meta = message
        .meta
        .ok_or_else(|| invalid("message.meta: missing"))?;
    let at = meta.at.ok_or_else(|| invalid("message.meta.at: missing"))?;
    Ok(Message {
        role,
        content: blocks_from_proto(message.content)?,
        meta: MessageMeta {
            provider: meta.provider,
            model: meta.model,
            usage: meta.usage.map(usage_from_proto),
            at: timestamp_from_proto(at)?,
            sender: meta.sender.map(UserId::new).transpose()?,
            job: None,
        },
    })
}

/// `Block` to its wire form.
pub fn block_to_proto(block: Block) -> Result<wire::Block> {
    use wire::block::Block as Wire;
    let block = match block {
        Block::Text { text } => Wire::Text(wire::TextBlock { text }),
        Block::Image { media } => Wire::Image(wire::ImageBlock {
            media: Some(media_to_proto(media)),
        }),
        Block::Audio { media } => Wire::Audio(wire::AudioBlock {
            media: Some(media_to_proto(media)),
        }),
        Block::Document { media, name } => Wire::Document(wire::DocumentBlock {
            media: Some(media_to_proto(media)),
            name,
        }),
        Block::ToolUse { id, name, input } => Wire::ToolUse(wire::ToolUseBlock {
            id,
            name,
            input_json: input.to_string(),
        }),
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => Wire::ToolResult(wire::ToolResultBlock {
            tool_use_id,
            content: blocks_to_proto(content)?,
            is_error,
        }),
        Block::Reasoning { text, opaque } => Wire::Reasoning(wire::ReasoningBlock {
            text,
            opaque: opaque.map(opaque_to_proto),
        }),
        Block::Opaque(opaque) => Wire::Opaque(opaque_to_proto(opaque)),
        other => return Err(invalid(format!("unsupported block {:?}", other.kind()))),
    };
    Ok(wire::Block { block: Some(block) })
}

/// A wire `Block` to the domain type. A block with no variant (one this version doesn't know) is
/// an error, since dropping it could break the transcript's invariant that every tool use has a
/// result.
pub fn block_from_proto(block: wire::Block) -> Result<Block> {
    use wire::block::Block as Wire;
    let media = |media: Option<wire::BlobRef>| {
        media
            .ok_or_else(|| invalid("block.media: missing"))
            .and_then(media_from_proto)
    };
    Ok(match block.block {
        Some(Wire::Text(text)) => Block::Text { text: text.text },
        Some(Wire::Image(image)) => Block::Image {
            media: media(image.media)?,
        },
        Some(Wire::Audio(audio)) => Block::Audio {
            media: media(audio.media)?,
        },
        Some(Wire::Document(document)) => Block::Document {
            media: media(document.media)?,
            name: document.name,
        },
        Some(Wire::ToolUse(tool)) => Block::ToolUse {
            input: serde_json::from_str(&tool.input_json).map_err(|e| {
                invalid(format!(
                    "the input of the tool use {}: not JSON: {e}",
                    tool.id
                ))
            })?,
            id: tool.id,
            name: tool.name,
        },
        Some(Wire::ToolResult(result)) => Block::ToolResult {
            tool_use_id: result.tool_use_id,
            content: blocks_from_proto(result.content)?,
            is_error: result.is_error,
        },
        Some(Wire::Reasoning(reasoning)) => Block::Reasoning {
            text: reasoning.text,
            opaque: reasoning.opaque.map(opaque_from_proto).transpose()?,
        },
        Some(Wire::Opaque(opaque)) => Block::Opaque(opaque_from_proto(opaque)?),
        None => return Err(invalid("block: unknown variant")),
    })
}

fn opaque_to_proto(opaque: Opaque) -> wire::Opaque {
    wire::Opaque {
        api: opaque.api,
        data_json: opaque.data.to_string(),
    }
}

fn opaque_from_proto(opaque: wire::Opaque) -> Result<Opaque> {
    Ok(Opaque {
        data: serde_json::from_str(&opaque.data_json).map_err(|e| {
            invalid(format!(
                "the opaque data of {:?}: not JSON: {e}",
                opaque.api
            ))
        })?,
        api: opaque.api,
    })
}

/// `Usage` to its wire form.
pub fn usage_to_proto(usage: Usage) -> wire::Usage {
    wire::Usage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
    }
}

/// A wire `Usage` to the domain type.
pub fn usage_from_proto(usage: wire::Usage) -> Usage {
    Usage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
    }
}

fn tool_to_proto(tool: ToolSpec) -> wire::ToolSpec {
    wire::ToolSpec {
        name: tool.name,
        description: tool.description,
        input_schema_json: tool.input_schema.to_string(),
    }
}

fn tool_from_proto(tool: wire::ToolSpec) -> Result<ToolSpec> {
    Ok(ToolSpec {
        input_schema: serde_json::from_str(&tool.input_schema_json).map_err(|e| {
            invalid(format!(
                "the input schema of the tool {}: not JSON: {e}",
                tool.name
            ))
        })?,
        name: tool.name,
        description: tool.description,
    })
}

/// `GenerationParams` to its wire form.
pub fn params_to_proto(params: &GenerationParams) -> wire::GenerationParams {
    wire::GenerationParams {
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        reasoning_budget: params.reasoning_budget,
        cache_retention: match params.cache_retention {
            CacheRetention::Long => wire::CacheRetention::Long,
            // The default, and a retention this version doesn't know.
            _ => wire::CacheRetention::Short,
        }
        .into(),
    }
}

/// A wire `GenerationParams` to the domain type. An unspecified or unknown cache retention is the
/// short one, as the protocol says.
pub fn params_from_proto(params: wire::GenerationParams) -> GenerationParams {
    GenerationParams {
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        reasoning_budget: params.reasoning_budget,
        cache_retention: match wire::CacheRetention::try_from(params.cache_retention) {
            Ok(wire::CacheRetention::Long) => CacheRetention::Long,
            _ => CacheRetention::Short,
        },
    }
}

fn kind_to_proto(kind: BlockKind) -> Result<wire::BlockKind> {
    Ok(match kind {
        BlockKind::Text => wire::BlockKind::Text,
        BlockKind::Image => wire::BlockKind::Image,
        BlockKind::Audio => wire::BlockKind::Audio,
        BlockKind::Document => wire::BlockKind::Document,
        BlockKind::ToolUse => wire::BlockKind::ToolUse,
        BlockKind::ToolResult => wire::BlockKind::ToolResult,
        BlockKind::Reasoning => wire::BlockKind::Reasoning,
        BlockKind::Opaque => wire::BlockKind::Opaque,
        other => return Err(invalid(format!("unsupported block kind {other:?}"))),
    })
}

fn kind_from_proto(kind: i32) -> Result<BlockKind> {
    Ok(match wire::BlockKind::try_from(kind) {
        Ok(wire::BlockKind::Text) => BlockKind::Text,
        Ok(wire::BlockKind::Image) => BlockKind::Image,
        Ok(wire::BlockKind::Audio) => BlockKind::Audio,
        Ok(wire::BlockKind::Document) => BlockKind::Document,
        Ok(wire::BlockKind::ToolUse) => BlockKind::ToolUse,
        Ok(wire::BlockKind::ToolResult) => BlockKind::ToolResult,
        Ok(wire::BlockKind::Reasoning) => BlockKind::Reasoning,
        Ok(wire::BlockKind::Opaque) => BlockKind::Opaque,
        _ => {
            return Err(invalid(format!(
                "block kind: unspecified or unknown value {kind}"
            )));
        }
    })
}

fn stop_to_proto(reason: StopReason) -> Result<wire::StopReason> {
    Ok(match reason {
        StopReason::EndTurn => wire::StopReason::EndTurn,
        StopReason::ToolUse => wire::StopReason::ToolUse,
        StopReason::MaxTokens => wire::StopReason::MaxTokens,
        StopReason::Refusal => wire::StopReason::Refusal,
        other => return Err(invalid(format!("unsupported stop reason {other:?}"))),
    })
}

fn stop_from_proto(reason: i32) -> Result<StopReason> {
    Ok(match wire::StopReason::try_from(reason) {
        Ok(wire::StopReason::EndTurn) => StopReason::EndTurn,
        Ok(wire::StopReason::ToolUse) => StopReason::ToolUse,
        Ok(wire::StopReason::MaxTokens) => StopReason::MaxTokens,
        Ok(wire::StopReason::Refusal) => StopReason::Refusal,
        _ => {
            return Err(invalid(format!(
                "stop reason: unspecified or unknown value {reason}"
            )));
        }
    })
}

/// `CompletionEvent` to a `CompleteResponse`. A variant this version doesn't know is an error.
pub fn event_to_proto(event: CompletionEvent) -> Result<pb::CompleteResponse> {
    use pb::complete_response::Event;
    let event = match event {
        CompletionEvent::BlockStart { index, kind, tool } => Event::BlockStart(pb::BlockStart {
            index,
            kind: kind_to_proto(kind)?.into(),
            tool: tool.map(|(id, name)| pb::ToolUseStart { id, name }),
        }),
        CompletionEvent::TextDelta { index, text } => {
            Event::TextDelta(pb::TextDelta { index, text })
        }
        CompletionEvent::ToolInputDelta {
            index,
            partial_json,
        } => Event::ToolInputDelta(pb::ToolInputDelta {
            index,
            partial_json,
        }),
        CompletionEvent::ReasoningDelta { index, text } => {
            Event::ReasoningDelta(pb::ReasoningDelta { index, text })
        }
        CompletionEvent::BlockStop { index, block } => Event::BlockStop(pb::BlockStop {
            index,
            block: Some(block_to_proto(block)?),
        }),
        CompletionEvent::Usage(usage) => Event::Usage(usage_to_proto(usage)),
        CompletionEvent::Stop(reason) => Event::Stop(pb::Stop {
            reason: stop_to_proto(reason)?.into(),
        }),
        other => return Err(invalid(format!("unsupported completion event {other:?}"))),
    };
    Ok(pb::CompleteResponse { event: Some(event) })
}

/// A `CompleteResponse` to a `CompletionEvent`. A response with no variant (one this version
/// doesn't know) is an error.
pub fn event_from_proto(response: pb::CompleteResponse) -> Result<CompletionEvent> {
    use pb::complete_response::Event;
    Ok(match response.event {
        Some(Event::BlockStart(start)) => CompletionEvent::BlockStart {
            index: start.index,
            kind: kind_from_proto(start.kind)?,
            tool: start.tool.map(|tool| (tool.id, tool.name)),
        },
        Some(Event::TextDelta(delta)) => CompletionEvent::TextDelta {
            index: delta.index,
            text: delta.text,
        },
        Some(Event::ToolInputDelta(delta)) => CompletionEvent::ToolInputDelta {
            index: delta.index,
            partial_json: delta.partial_json,
        },
        Some(Event::ReasoningDelta(delta)) => CompletionEvent::ReasoningDelta {
            index: delta.index,
            text: delta.text,
        },
        Some(Event::BlockStop(stop)) => CompletionEvent::BlockStop {
            index: stop.index,
            block: block_from_proto(
                stop.block
                    .ok_or_else(|| invalid("block_stop.block: missing"))?,
            )?,
        },
        Some(Event::Usage(usage)) => CompletionEvent::Usage(usage_from_proto(usage)),
        Some(Event::Stop(stop)) => CompletionEvent::Stop(stop_from_proto(stop.reason)?),
        None => return Err(invalid("completion event: unknown variant")),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn media(n: u8) -> MediaRef {
        MediaRef {
            id: MediaId::from_digest([n; 32]),
            media_type: "image/png".into(),
            size: 5,
            name: n.is_multiple_of(2).then(|| "a.png".into()),
        }
    }

    fn at() -> doozers_types::Timestamp {
        "2026-10-22T12:00:00.5Z".parse().unwrap()
    }

    fn request() -> CompletionRequest {
        let mut user = MessageMeta::new(at());
        user.sender = Some(UserId::new("alice").unwrap());
        let mut assistant = MessageMeta::new(at());
        assistant.provider = Some("echo".into());
        assistant.model = Some("m1".into());
        assistant.usage = Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_read_tokens: 3,
            cache_write_tokens: 4,
        });
        CompletionRequest {
            model: "m1".into(),
            system: vec![Block::text("You are Jeeves."), Block::text("About: Alice")],
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![
                        Block::text("look"),
                        Block::Image { media: media(1) },
                        Block::Audio { media: media(2) },
                        Block::Document {
                            media: media(3),
                            name: Some("report".into()),
                        },
                    ],
                    meta: user,
                },
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Reasoning {
                            text: Some("hm".into()),
                            opaque: Some(Opaque {
                                api: "anthropic".into(),
                                data: json!({"signature": "abc", "n": 1}),
                            }),
                        },
                        Block::Reasoning {
                            text: None,
                            opaque: None,
                        },
                        Block::ToolUse {
                            id: "t1".into(),
                            name: "met__weather".into(),
                            input: json!({"city": "London"}),
                        },
                        Block::Opaque(Opaque {
                            api: "anthropic".into(),
                            data: json!([1, 2, {"a": null}]),
                        }),
                    ],
                    meta: assistant,
                },
                Message {
                    role: Role::User,
                    content: vec![Block::ToolResult {
                        tool_use_id: "t1".into(),
                        content: vec![Block::text("drizzle"), Block::Image { media: media(1) }],
                        is_error: true,
                    }],
                    meta: MessageMeta::new(at()),
                },
            ],
            tools: vec![ToolSpec {
                name: "met__weather".into(),
                description: "Today's weather.".into(),
                input_schema: json!({"type": "object"}),
            }],
            params: GenerationParams {
                max_tokens: Some(1024),
                temperature: Some(0.5),
                reasoning_budget: Some(2048),
                cache_retention: CacheRetention::Long,
            },
        }
    }

    #[test]
    fn a_request_round_trips() {
        let request = request();
        let wire = request_to_proto(request.clone()).unwrap();
        assert_eq!(request_from_proto(wire).unwrap(), request);
    }

    #[test]
    fn default_params_round_trip_and_missing_params_are_the_default() {
        let mut bare = request();
        bare.params = GenerationParams::default();
        let wire = request_to_proto(bare.clone()).unwrap();
        assert_eq!(request_from_proto(wire.clone()).unwrap(), bare);
        let mut missing = wire;
        missing.params = None;
        assert_eq!(request_from_proto(missing).unwrap(), bare);
    }

    #[test]
    fn a_request_names_its_media_once_each_in_order() {
        let ids: Vec<MediaId> = request_media(&request())
            .into_iter()
            .map(|media| media.id)
            .collect();
        let expected: Vec<MediaId> = [1, 2, 3].iter().map(|n| media(*n).id).collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn media_are_replaced_by_their_handles_even_in_tool_results() {
        let mut wire = request_to_proto(request()).unwrap();
        let handles: HashMap<MediaId, wire::BlobRef> = [1, 2, 3]
            .iter()
            .map(|n| {
                (
                    media(*n).id,
                    wire::BlobRef {
                        id: format!("handle-{n}"),
                        media_type: "image/png".into(),
                        size: 5,
                        name: None,
                    },
                )
            })
            .collect();
        replace_media(&mut wire, &handles).unwrap();
        let mut ids = Vec::new();
        fn collect(blocks: &[wire::Block], ids: &mut Vec<String>) {
            for block in blocks {
                match block.block.as_ref().unwrap() {
                    wire::block::Block::Image(wire::ImageBlock { media })
                    | wire::block::Block::Audio(wire::AudioBlock { media })
                    | wire::block::Block::Document(wire::DocumentBlock { media, .. }) => {
                        ids.push(media.as_ref().unwrap().id.clone());
                    }
                    wire::block::Block::ToolResult(result) => collect(&result.content, ids),
                    _ => {}
                }
            }
        }
        for message in &wire.messages {
            collect(&message.content, &mut ids);
        }
        assert_eq!(ids, ["handle-1", "handle-2", "handle-3", "handle-1"]);
    }

    #[test]
    fn blocks_that_share_bytes_keep_their_own_name_and_media_type() {
        let id = media(1).id;
        let reference = |media_type: &str, name: &str| MediaRef {
            id: id.clone(),
            media_type: media_type.into(),
            size: 5,
            name: Some(name.into()),
        };
        let mut request = request();
        request.messages[0].content = vec![
            Block::Document {
                media: reference("application/pdf", "a.pdf"),
                name: None,
            },
            Block::Document {
                media: reference("application/x-pdf", "b.pdf"),
                name: None,
            },
        ];
        request.messages[1].content.clear();
        let mut wire = request_to_proto(request).unwrap();
        let handles = HashMap::from([(
            id,
            wire::BlobRef {
                id: "handle".into(),
                media_type: "application/pdf".into(),
                size: 5,
                name: Some("a.pdf".into()),
            },
        )]);
        replace_media(&mut wire, &handles).unwrap();
        let found: Vec<_> = wire.messages[0]
            .content
            .iter()
            .map(|block| match block.block.as_ref().unwrap() {
                wire::block::Block::Document(wire::DocumentBlock { media, .. }) => {
                    media.clone().unwrap()
                }
                other => panic!("{other:?}"),
            })
            .collect();
        let described: Vec<_> = found
            .iter()
            .map(|media| {
                (
                    media.id.as_str(),
                    media.media_type.as_str(),
                    media.name.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            described,
            [
                ("handle", "application/pdf", Some("a.pdf")),
                ("handle", "application/x-pdf", Some("b.pdf")),
            ]
        );
    }

    #[test]
    fn a_reference_with_no_upload_is_refused_before_anything_changes() {
        let mut wire = request_to_proto(request()).unwrap();
        let before = wire.clone();
        let handles = HashMap::new();
        let err = replace_media(&mut wire, &handles).unwrap_err();
        assert!(err.to_string().contains("no upload"), "{err}");
        assert_eq!(wire, before);
    }

    #[test]
    fn a_job_is_not_on_the_wire() {
        let mut message = request().messages.remove(0);
        message.meta.job = Some(doozers_types::JobRun {
            label: "#1".into(),
            config: false,
            prompt: "p".into(),
        });
        let back = message_from_proto(message_to_proto(message.clone()).unwrap()).unwrap();
        assert_eq!(back.meta.job, None);
        message.meta.job = None;
        assert_eq!(back, message);
    }

    #[test]
    fn invalid_requests_are_refused_with_the_field() {
        let wire = request_to_proto(request()).unwrap();
        let invalid = |wire: pb::CompleteRequest| request_from_proto(wire).unwrap_err().to_string();

        let mut no_model = wire.clone();
        no_model.model.clear();
        assert!(invalid(no_model).contains("model"));

        let mut no_role = wire.clone();
        no_role.messages[0].role = 0;
        assert!(invalid(no_role).contains("message.role"));

        let mut no_time = wire.clone();
        no_time.messages[0].meta.as_mut().unwrap().at = None;
        assert!(invalid(no_time).contains("meta.at"));

        let mut bad_sender = wire.clone();
        bad_sender.messages[0].meta.as_mut().unwrap().sender = Some(String::new());
        assert!(invalid(bad_sender).contains("empty"));

        let mut unknown_block = wire.clone();
        unknown_block.system.push(wire::Block { block: None });
        assert!(invalid(unknown_block).contains("unknown variant"));

        let mut bad_input = wire.clone();
        bad_input.messages[1].content[2] = wire::Block {
            block: Some(wire::block::Block::ToolUse(wire::ToolUseBlock {
                id: "t9".into(),
                name: "x".into(),
                input_json: "{".into(),
            })),
        };
        assert!(invalid(bad_input).contains("t9"));

        let mut no_media = wire.clone();
        no_media.messages[0].content[1] = wire::Block {
            block: Some(wire::block::Block::Image(wire::ImageBlock { media: None })),
        };
        assert!(invalid(no_media).contains("media"));

        let mut bad_schema = wire.clone();
        bad_schema.tools[0].input_schema_json = "nope".into();
        assert!(invalid(bad_schema).contains("met__weather"));

        let mut bad_handle = wire;
        bad_handle.messages[0].content[1] = wire::Block {
            block: Some(wire::block::Block::Image(wire::ImageBlock {
                media: Some(wire::BlobRef {
                    id: "not-a-sha".into(),
                    media_type: "image/png".into(),
                    size: 1,
                    name: None,
                }),
            })),
        };
        assert!(invalid(bad_handle).contains("media id"));
    }

    #[test]
    fn events_round_trip() {
        let events = [
            CompletionEvent::BlockStart {
                index: 0,
                kind: BlockKind::Text,
                tool: None,
            },
            CompletionEvent::TextDelta {
                index: 0,
                text: "hi".into(),
            },
            CompletionEvent::BlockStop {
                index: 0,
                block: Block::text("hi"),
            },
            CompletionEvent::BlockStart {
                index: 1,
                kind: BlockKind::ToolUse,
                tool: Some(("t1".into(), "met__weather".into())),
            },
            CompletionEvent::ToolInputDelta {
                index: 1,
                partial_json: "{\"ci".into(),
            },
            CompletionEvent::BlockStop {
                index: 1,
                block: Block::ToolUse {
                    id: "t1".into(),
                    name: "met__weather".into(),
                    input: json!({"city": "London"}),
                },
            },
            CompletionEvent::BlockStart {
                index: 2,
                kind: BlockKind::Reasoning,
                tool: None,
            },
            CompletionEvent::ReasoningDelta {
                index: 2,
                text: "hm".into(),
            },
            CompletionEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 20,
                cache_read_tokens: 30,
                cache_write_tokens: 40,
            }),
            CompletionEvent::Stop(StopReason::EndTurn),
            CompletionEvent::Stop(StopReason::ToolUse),
            CompletionEvent::Stop(StopReason::MaxTokens),
            CompletionEvent::Stop(StopReason::Refusal),
        ];
        for event in events {
            let wire = event_to_proto(event.clone()).unwrap();
            assert_eq!(event_from_proto(wire).unwrap(), event);
        }
    }

    #[test]
    fn invalid_events_are_refused() {
        let invalid =
            |response: pb::CompleteResponse| event_from_proto(response).unwrap_err().to_string();
        assert!(invalid(pb::CompleteResponse { event: None }).contains("unknown variant"));
        let start = |kind: i32| pb::CompleteResponse {
            event: Some(pb::complete_response::Event::BlockStart(pb::BlockStart {
                index: 0,
                kind,
                tool: None,
            })),
        };
        assert!(invalid(start(0)).contains("block kind"));
        assert!(invalid(start(99)).contains("block kind"));
        let stop = |reason: i32| pb::CompleteResponse {
            event: Some(pb::complete_response::Event::Stop(pb::Stop { reason })),
        };
        assert!(invalid(stop(0)).contains("stop reason"));
        let no_block = pb::CompleteResponse {
            event: Some(pb::complete_response::Event::BlockStop(pb::BlockStop {
                index: 0,
                block: None,
            })),
        };
        assert!(invalid(no_block).contains("block_stop.block"));
    }

    #[test]
    fn models_round_trip_and_need_an_id() {
        let model = ModelInfo {
            id: "m1".into(),
            display_name: Some("Model 1".into()),
            context_window: Some(200_000),
            max_output_tokens: Some(8192),
            media_types: vec!["image/png".into()],
            reasoning: true,
        };
        let wire = model_to_proto(model.clone());
        assert_eq!(model_from_proto(wire).unwrap(), model);
        let bare = ModelInfo {
            id: "m2".into(),
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            media_types: Vec::new(),
            reasoning: false,
        };
        assert_eq!(
            model_from_proto(model_to_proto(bare.clone())).unwrap(),
            bare
        );
        assert!(model_from_proto(pb::ModelInfo::default()).is_err());
    }

    #[test]
    fn unknown_cache_retention_is_short() {
        let params = wire::GenerationParams {
            cache_retention: 42,
            ..wire::GenerationParams::default()
        };
        assert_eq!(
            params_from_proto(params).cache_retention,
            CacheRetention::Short
        );
    }
}

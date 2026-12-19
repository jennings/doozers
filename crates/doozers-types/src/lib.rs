//! Domain types and component traits (`Provider`, `Channel`, `Toolset`, `Environment`) shared by
//! the Doozers core and its plugins.
//!
//! - [`message`]: the content-block message model stored in transcripts (PLAN section 5).
//! - [`provider`]: the [`Provider`] trait and the completion request and event stream.
//! - [`channel`]: the [`Channel`] trait and the messages channels exchange with the core.
//! - [`toolset`]: the [`Toolset`] trait, tool calls, approvals, and skills.
//! - [`environment`]: the [`Environment`] trait: workspaces, commands, and file calls.
//! - [`fields`]: the settings an instance of a component has, and the check of an instance's
//!   settings against them.
//! - [`id`]: validated identifier newtypes.
//! - [`Kind`]: the kinds of component instance.
//!
//! Every type is re-exported at the crate root. `prost`-generated types never appear here; the
//! gRPC adapters convert at the boundary.

pub mod channel;
pub mod environment;
mod error;
pub mod fields;
pub mod id;
mod kind;
pub mod message;
pub mod provider;
pub mod toolset;
mod units;

pub use channel::{
    AuthChallenge, Channel, ChannelEvent, ChannelInfo, ChannelStatus, ConversationKind,
    ConversationRef, DeltaSink, DeltaWriter, InboundMessage, LiveToolCall, OutboundMessage,
    OutputMode, SendTarget, ToolCallWriter,
};
pub use environment::{
    AgentClosed, AgentReply, AgentRequest, Environment, EnvironmentInfo, ExecEvent, ExecExit,
    ExecRequest, FindRequest, FindResult, GrepMatch, GrepRequest, GrepResult, KnownHostsReply,
    KnownHostsRequest, MAX_AGENT_MESSAGE, MAX_HOST_KEY, MAX_KNOWN_HOST, MAX_KNOWN_HOST_KEYS,
    ReadFile, RelayReply, RelayRequest, StartOutcome, Workspace, WorkspaceDetail, WorkspaceList,
    WorkspaceState,
};
pub use error::{Error, Result};
pub use fields::{
    FieldType, InstanceField, SettingError, SettingProblem, check_fields, example_settings,
    validate_settings, without_blank,
};
pub use id::{
    AgentId, ApprovalId, ConversationId, EventId, IdError, MediaId, MessageId, NativeId, UserId,
    WorkspaceId,
};
/// An instant in time (UTC), used for message and event times. Serialized as RFC 3339.
pub use jiff::Timestamp;
pub use kind::Kind;
pub use message::{
    Block, BlockKind, JobRun, MediaRef, Message, MessageMeta, Opaque, Role, StopReason, Usage,
};
pub use provider::{
    CacheRetention, CompletionEvent, CompletionRequest, GenerationParams, ModelInfo, Provider,
    ToolSpec,
};
pub use toolset::{
    ApprovalAnswer, ApprovalDecision, CallContext, ChannelConversation, Skill, SkillSummary,
    ToolCall, ToolCallEvent, ToolCallHandle, Toolset,
};
pub use units::{parse_duration, parse_size};

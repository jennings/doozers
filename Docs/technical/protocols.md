# gRPC protocols

The core talks to provider, channel, and environment plugins over gRPC, and serves an admin service
to the CLI and the web admin pages (PLAN section 8). Toolsets speak MCP instead and have no `.proto`
contract. The contracts are Protobuf files under `proto/`, checked with `buf` and compiled into the
`doozers-proto` crate.

## Packages

Each package lives in `proto/doozers/<package>/v1/<package>.proto`; the `buf` module root is
`proto/`.

| Package             | Contents                                                              | Rust module                   |
| ------------------- | --------------------------------------------------------------------- | ----------------------------- |
| `doozers.types.v1`  | Shared types mirroring `doozers-types`: messages, blocks, `BlobRef`   | `doozers_proto::types::v1`    |
| `doozers.plugin.v1` | `PluginService` (`Describe`, `Configure`, `Shutdown`, blob transfer)  | `doozers_proto::plugin::v1`   |
| `doozers.provider.v1` | `ProviderService` (`ListModels`, `Complete`), `ProviderCapabilities`, and `ModelInfo` | `doozers_proto::provider::v1` |
| `doozers.channel.v1` | `ChannelService` (`Events`, `Send`) and `ChannelCapabilities`          | `doozers_proto::channel::v1`  |
| `doozers.environment.v1` | `EnvironmentService` (workspaces, `Exec`, files, `Find`, `Grep`, `Relay`, `ScanHostKey`) and `EnvironmentCapabilities` | `doozers_proto::environment::v1` |
| `doozers.admin.v1`  | `AdminService`, served by the core on `run/admin.sock`                | `doozers_proto::admin::v1`    |

Every gRPC plugin serves `doozers.plugin.v1.PluginService`, `grpc.health.v1.Health` (from the
`tonic-health` crate, not from these files), and exactly one kind service. The core is always the
client.

`doozers.admin.v1` has the RPCs of v1: `Status`, `ListPlugins`, `RestartPlugin`, `ListSessions`,
`ResetSession`, `CreateLoginLink`, `UsageReport`, `Backup`, and the toolset RPCs `ListToolsets`,
`GetToolset`, `SetToolset`, `RemoveToolset`, and `RenameToolset`. The user and pairing RPCs of PLAN
section 8.7 belong to multi-user support and are added when it is built. Beyond PLAN section 8.7's
sketch, `StatusResponse` also reports the host's sandbox (`SandboxHost`) and every configured
channel with its last status (`ChannelInstance`), so built-in channels show up too. The core's side
is described in [Admin service](admin.md).

`PluginKind` has `PLUGIN_KIND_ENVIRONMENT = 4` (3 stays reserved for toolsets), and
`DescribeResponse` reports `EnvironmentCapabilities` in `environment = 13` (12 stays reserved).
`InstanceKind` in the admin package has `INSTANCE_KIND_ENVIRONMENT = 4`. `SandboxGrants` also has
`unix` (field 5), the Unix sockets a plugin wants to connect to, such as a container engine's.

`DescribeResponse` also has `instance_fields = 6`, the settings an instance of the plugin has, and
`declares_instance_fields = 7`, which announces that the plugin fills the list in. An empty list
with the announcement means the plugin has no settings, and without it an empty list says nothing,
as for a plugin built before the field existed. A non-empty list counts as declared either way. The
core checks an instance's settings against the list only for a plugin that declared one, so a plugin
built before the field existed isn't refused for settings it never declared.

An `InstanceField` has a `key`, a `label`, `help`, a `type`, `required`, `default_json`, `secret`,
`choices`, `multiline`, and `choice_labels`:

| `doozers_types::FieldType` | `InstanceFieldType`                  | A value is                                |
| -------------------------- | ------------------------------------ | ----------------------------------------- |
| `String`                   | `INSTANCE_FIELD_TYPE_STRING`         | a JSON string                             |
| `Integer`                  | `INSTANCE_FIELD_TYPE_INTEGER`        | a JSON integer that fits 64 signed bits   |
| `Boolean`                  | `INSTANCE_FIELD_TYPE_BOOLEAN`        | a JSON boolean                            |
| `Enum { choices }`         | `INSTANCE_FIELD_TYPE_ENUM`           | a JSON string, one of `choices`           |
| `StringList`               | `INSTANCE_FIELD_TYPE_STRING_LIST`    | a JSON array of strings                   |
| `ByteSize`                 | `INSTANCE_FIELD_TYPE_BYTE_SIZE`      | a non-negative JSON integer, or a string `parse_size` reads (`"50 MiB"`) |
| `Duration`                 | `INSTANCE_FIELD_TYPE_DURATION`       | a string `parse_duration` reads (`"1h30m"`) |
| `StringMap`                | `INSTANCE_FIELD_TYPE_STRING_MAP`     | a JSON object whose values are strings    |
| `Unknown`                  | any other number, or unspecified     | not checked                               |

`default_json` is empty for no default, and otherwise JSON of the field's type. A key is a name in
the instance's config object, or a dotted path to a name in nested objects. A secret is a string or
a string map. `multiline` says a string can span lines, such as a PEM certificate, so a form offers
a text area. `choice_labels` is empty, or has one label for each choice, in the order of `choices`,
for a form to show instead of the value. The rules a list of fields must follow are in
`doozers_types::check_fields`.

A receiver that doesn't know a field's type (a type added after it was built) reads it as `Unknown`
and doesn't check the value's type. The field is kept, can still be required, and its key isn't
unknown. A new type is therefore an additive change like any other.

A blank value, `null` or a string of only whitespace, means the setting is unset, for every type.

## Conventions

- `buf` `STANDARD` lint, with no exceptions:
  - Service names end in `Service`, and every RPC has its own `<Rpc>Request` and `<Rpc>Response`
    messages, streaming RPCs included. Shared payloads are fields of those messages, e.g.
    `PutBlobRequest.chunk` and `GetBlobResponse.chunk` both carry a `BlobChunk`.
  - Enum values carry the enum's name as a prefix, and value 0 is `<ENUM>_UNSPECIFIED`. Where a
    value is required, an unspecified or unknown one is invalid (`INVALID_ARGUMENT`), except
    `CacheRetention`, whose unspecified value means the default, `SHORT`.
- `optional` scalars stand exactly where `doozers-types` has an `Option`, so `prost` generates the
  same `Option` and set-but-empty stays distinct from unset. Message-typed fields are always
  optional in proto3; the ones the domain requires say "Always set" in their comment, and a missing
  one is `INVALID_ARGUMENT`.
- Ids are plain strings on the wire. The receiver validates them when converting to `doozers-types`
  (non-empty, or SHA-256 hex for media).
- JSON values are JSON text in `string` fields named `*_json`: tool input, tool input schemas,
  `Opaque` data, instance config. `google.protobuf.Struct` would not do: it holds only objects and
  turns every number into a double, and `Opaque` data has to round-trip exactly.
- Times are `google.protobuf.Timestamp`.
- Attachments travel as `doozers.types.v1.BlobRef`, never as bytes inside messages. On the wire the
  id is a plugin-local handle; the `Remote*` adapter moves the bytes with `GetBlob` and `PutBlob`
  and swaps the handle for the core's SHA-256 `MediaId` (PLAN section 8.3). A `BlobChunk` carries at
  most 1 MiB of data.
- Messages are limited to 16 MiB instead of `tonic`'s 4 MiB default. Clients and servers set it from
  `doozers_proto::MAX_MESSAGE_SIZE`.

## Launch handshake

Before any gRPC call, the core and a plugin agree on a few fixed values (PLAN section 7.4). Both
sides take them from `doozers_proto::handshake`, so they can't drift apart:

| Constant                       | Value                                                        |
| ------------------------------ | ------------------------------------------------------------ |
| `MAGIC_COOKIE_ENV`             | `DOOZERS_PLUGIN_MAGIC`, set to `MAGIC_COOKIE`                |
| `MAGIC_COOKIE`                 | `doozers-plugin:5b2f0c7e9a1d4836`; never changes             |
| `PROTOCOLS_ENV`                | `DOOZERS_PLUGIN_PROTOCOLS`: the majors the core speaks, comma-separated, e.g. `1` |
| `DATA_ENV`                     | `DOOZERS_PLUGIN_DATA`: the instance's data directory         |
| `PLUGIN_FD`                    | 3, the plugin's end of the socket pair                       |
| `PROTOCOL_MAJOR`               | 1, the major of the `v1` packages                            |
| `HANDSHAKE_VERSION`            | 1, the first field of the handshake line                     |
| `EXIT_NO_SHARED_PROTOCOL`      | 76 (`EX_PROTOCOL`): the plugin shares no protocol major; don't retry until the binary changes |

`HandshakeLine` formats and parses the line the plugin prints on stdout once it serves,
`1|<protocol>|fd|3|grpc`. The parser accepts one trailing `\n` or `\r\n` and nothing else: no
spaces, no leading zeros or signs in the protocol, no other transport. Protocol majors are plain
decimal (`parse_major`). [Plugin SDK](plugin-sdk.md) describes the plugin side.

## Mapping to `doozers-types`

`doozers-proto` holds only the wire types. The plugin SDK and the core's `Remote*` adapters convert
between them and `doozers-types`, moving fields.

| `doozers-types`                              | `doozers.types.v1`                                        |
| -------------------------------------------- | --------------------------------------------------------- |
| `Message { role, content, meta }`            | `Message { role, content, meta }`                          |
| `Role::{User, Assistant}`                    | `Role` `ROLE_USER`, `ROLE_ASSISTANT`                       |
| `MessageMeta`                                | `MessageMeta`; `at` always set, `sender` is the user id   |
| `Block`                                      | `Block`, with a `oneof block` of one message per variant  |
| `Block::Text { text }`                       | `TextBlock { text }`                                      |
| `Block::Image`, `Block::Audio { media }`     | `ImageBlock`, `AudioBlock { media: BlobRef }`             |
| `Block::Document { media, name }`            | `DocumentBlock { media, optional name }`                  |
| `Block::ToolUse { id, name, input }`         | `ToolUseBlock { id, name, input_json }`                   |
| `Block::ToolResult { tool_use_id, content, is_error }` | `ToolResultBlock` with the same fields          |
| `Block::Reasoning { text, opaque }`          | `ReasoningBlock { optional text, opaque }`                |
| `Block::Opaque(Opaque { api, data })`        | `Block.opaque`: `Opaque { api, data_json }`               |
| `BlockKind`                                  | `BlockKind`                                               |
| `MediaRef { id, media_type, size, name }`    | `BlobRef { id, media_type, size, optional name }`         |
| `Usage`                                      | `Usage`, the same four counts                             |
| `StopReason`                                 | `StopReason`                                              |
| `ToolSpec { name, description, input_schema }` | `ToolSpec { name, description, input_schema_json }`     |
| `GenerationParams`                           | `GenerationParams`, `optional` numbers                    |
| `CacheRetention::{Short, Long}`              | `CacheRetention`; `UNSPECIFIED` means `SHORT`             |
| `ConversationRef { id, kind, title }`        | `ConversationRef { id, kind, optional title }`            |
| `ConversationKind::{Direct, Group}`          | `ConversationKind`                                        |

The channel types map onto `doozers.channel.v1`:

| `doozers-types`                                | `doozers.channel.v1`                                        |
| ---------------------------------------------- | ----------------------------------------------------------- |
| `ChannelInfo { output, can_initiate }`         | `ChannelCapabilities`, in `DescribeResponse.channel`        |
| `ChannelInfo.identity_namespace`               | `doozers.plugin.v1.ConfigureResponse.identity_namespace`    |
| `OutputMode`                                   | `OutputMode`                                                |
| `Channel::events`                              | `Events`: `EventsResponse.event` from plugin to core        |
| `Channel::ack`                                 | `Events`: `EventsRequest.ack` from core to plugin           |
| `ChannelEvent::{Message, Status} { id, .. }`   | `ChannelEvent { event_id, oneof event }`                    |
| `ChannelStatus::{Connected, NeedsAuth, Error}` | `ChannelStatus` `oneof state`; `Error`'s message is `error` |
| `AuthChallenge::{QrCode, PairCode, Url}`       | `NeedsAuth` `oneof challenge`: `qr_code`, `pair_code`, `url` |
| `InboundMessage`                               | `InboundMessage`; attachments are `BlobRef`s                |
| `Channel::send(OutboundMessage)`               | `Send(SendRequest)`; returns `SendResponse.message_id`      |
| `SendTarget::{Conversation, Recipient}`        | `SendRequest` `oneof target`: `conversation_id`, `recipient` |

`doozers.provider.v1.ProviderCapabilities { media_types, reasoning }` describes a provider plugin as
a whole, in `DescribeResponse.provider`.

The provider types map onto `doozers.provider.v1`. The `Provider` trait takes and returns
`doozers-types` values, and `doozers_plugin_sdk::convert::provider` has the conversions in both
directions: the SDK serves the trait over the service, and the core's `RemoteProvider` adapter calls
the service and implements the trait.

| `doozers-types`                                  | `doozers.provider.v1`                                      |
| ------------------------------------------------ | ---------------------------------------------------------- |
| `Provider::list_models`                          | `ListModels`; `ListModelsResponse.models`                  |
| `ModelInfo`                                      | `ModelInfo`; the numbers and `display_name` are `optional` |
| `Provider::complete(CompletionRequest)`          | `Complete(CompleteRequest)`: server stream of `CompleteResponse` |
| `CompletionRequest { model, system, messages, tools, params }` | `CompleteRequest`, the same fields; `Block`, `Message`, `ToolSpec`, and `GenerationParams` are the `doozers.types.v1` ones |
| `CompletionEvent::BlockStart { index, kind, tool }` | `BlockStart { index, kind, optional ToolUseStart { id, name } }` |
| `TextDelta`, `ToolInputDelta`, `ReasoningDelta`  | `TextDelta`, `ToolInputDelta { partial_json }`, `ReasoningDelta`, each with the block's `index` |
| `CompletionEvent::BlockStop { index, block }`    | `BlockStop { index, block }`, the complete `Block`          |
| `CompletionEvent::Usage`, `CompletionEvent::Stop` | `CompleteResponse.usage`, `Stop { reason }`                |

A request's media are blob handles: the core uploads each blob the request refers to with `PutBlob`
before it calls `Complete`, puts the handles the plugin returned in the blocks' `BlobRef`s, and the
plugin keeps them until the call ends, as a channel plugin does for a `Send`. `MessageMeta.job`
isn't on the wire. A provider has no use for it, and a message read from the wire has none.

Errors are gRPC statuses, converted the way the channel kind's are, except for a plugin's own
failures. `UNAVAILABLE` is `Error::Unavailable`, a failure that may pass on its own, whether the
call fails to start or the stream ends in it. The core treats `CANCELLED`, `DEADLINE_EXCEEDED`, and
`UNKNOWN` the same, because that is what a plugin that dies or restarts mid-call gives it. The SDK
therefore sends a provider's own `Error::Other` as `INTERNAL`, which arrives as `Error::Other`, and
isn't retryable. `INVALID_ARGUMENT` is `Error::InvalidRequest` and `NOT_FOUND` is `Error::NotFound`.

The environment types map onto `doozers.environment.v1`. The `Environment` trait takes and returns
`doozers-types` values, and `doozers_plugin_sdk::convert::environment` has the conversions in both
directions: the SDK serves the trait over the service, and the core's `RemoteEnvironment` adapter
calls the service and implements the trait.

| `doozers-types`                                  | `doozers.environment.v1`                                   |
| ------------------------------------------------ | ---------------------------------------------------------- |
| `Environment::info`                              | `Info`; `InfoResponse.options_schema_json` is the schema   |
| `Environment::create_workspace(id, options)`     | `CreateWorkspace`; `options_json` is a JSON object, `""` is `{}` |
| `delete_workspace`, `stop_workspace`             | `DeleteWorkspace`, `StopWorkspace`                         |
| `Environment::start_workspace`                   | `StartWorkspace`; the response is the `StartOutcome`       |
| `StartOutcome::{Running, Started, Recreated}`    | `StartOutcome` enum, with `detail` for the last two        |
| `WorkspaceId`                                    | `workspace_id` string: 1 to 64 of `a-z`, `0-9`, `-`        |
| `Workspace`, `WorkspaceState`                    | `Workspace`, `WorkspaceState`; `created_at` and the state are required |
| `Workspace::details`, `WorkspaceDetail`          | `repeated WorkspaceDetail`: display-ready `{label, value}` rows, shown to the operator as they are |
| `WorkspaceList { workspaces, free_bytes }`       | `ListWorkspacesResponse`, `optional free_bytes`            |
| `Environment::exec(id, ExecRequest)`             | `Exec`: server stream of `ExecResponse`                    |
| `ExecEvent::{Stdout, Stderr, Exit}`              | `ExecResponse` `oneof event`: `stdout`, `stderr`, `exit`   |
| `ExecRequest { command, timeout, output_limit }` | `ExecRequest`; `timeout` is a required `google.protobuf.Duration` |
| `ExecExit { code, timed_out, dropped_bytes }`    | `ExecExit`                                                 |
| `read_file`, `write_file`                        | `ReadFile`, `WriteFile`; contents are `bytes`              |
| `find`, `grep`                                   | `Find`, `Grep`; a `None` path is `""`, `glob` is `optional` |
| `Environment::relay(id, replies)`                | `Relay`: bidirectional stream of `RelayReply` (core to plugin) and `RelayRequest` (plugin to core) |
| `RelayReply::Agent`, `RelayRequest::{Agent, AgentClosed}` | `AgentReply`, `AgentRequest`, `AgentClosed`: `connection` and the message `bytes` |
| `RelayRequest::KnownHosts`, `RelayReply::KnownHosts` | `KnownHostsRequest { id, host, port, key_type, key }`, `KnownHostsReply { id, keys }` |
| `Environment::scan_host_key(id, host, port, key_type)` | `ScanHostKey`: `ScanHostKeyRequest { workspace_id, host, port, key_type }` to `ScanHostKeyResponse { key }` |

Errors are gRPC statuses, converted the way the channel kind's are: `INVALID_ARGUMENT` is
`Error::InvalidRequest` (a refused request, or options the environment rejects), `NOT_FOUND` is
`Error::NotFound`, `UNAVAILABLE` is `Error::Unavailable`, and anything else is `Error::Other`. The
core may show the message to the model.

`Relay` carries the ssh-agent requests of a running workspace's clients, and the known-hosts lookups
of its `ssh`, to the core. It exists only for a plugin whose `EnvironmentCapabilities.ssh_relay` is
set, and the core never calls it otherwise. The core's first message is
`RelayOpen { workspace_id }`, which `Environment::relay` takes as its `id` argument, so the domain
`RelayReply` has only the replies. The plugin then sends `AgentRequest { connection, message }` for
each message a client of the workspace's `SSH_AUTH_SOCK` sends, and `AgentClosed { connection }`
when that client disconnects. The core answers each request with an `AgentReply` for the same
`connection`; a reply for a connection that has closed is dropped.

- A message is one ssh-agent protocol message without its 4-byte length, at most 256 KiB (OpenSSH's
  limit). The SDK's conversions refuse a longer one.
- The plugin chooses `connection` and never reuses it within a relay.
- Ending either side ends the relay, and so does dropping the stream on the core's side, which
  cancels the call. The core opens a relay again on the workspace's next use. The first message must
  be `open`, and the SDK answers `INVALID_ARGUMENT` otherwise. A workspace that doesn't exist is
  `NOT_FOUND` and one that isn't running is `INVALID_ARGUMENT`.
- The message names follow the direction of the traffic, which is why `buf lint` is told to accept
  them as the RPC's request and response type.

A known-hosts lookup is a `KnownHostsRequest` from the plugin, one for each call of `ssh`'s
`KnownHostsCommand`, and the core answers it with a `KnownHostsReply` of the same `id`. Lookups are
answered concurrently, so replies may come in any order. [SSH](ssh.md#known-hosts) says what the
core answers.

- `host` is exactly what `ssh` gave as `%H`: a name or address, or `[host]:port` for a port other
  than 22. `port` is `%p`. `key_type` and `key` are the algorithm name and the SSH wire blob the
  server offered, or both empty when `ssh` only asks which keys are stored.
- The reply's `keys` are SSH wire blobs, none if the core trusts none, which makes `ssh` refuse the
  connection.
- The plugin chooses `id` and never reuses it within a relay. A reply for an id the plugin doesn't
  wait for is dropped.
- A host is at most 270 bytes and a key at most 16 KiB, and a reply has at most 64 keys. The SDK's
  conversions refuse more, and a request that doesn't convert is an error on the stream, which ends
  the relay.

`ScanHostKey` is a unary call for the same capability. The core calls it on a workspace's first
connection to a host, to learn the key the plugin sees for `host:port` from where the workspace
runs, as `ssh-keyscan` would, with `key_type` the only host key algorithm offered. It answers with
the key blob. Errors use the usual mapping: the Docker plugin answers `INVALID_ARGUMENT` for a key
type it doesn't scan, `NOT_FOUND` for a workspace it doesn't hold, and `UNAVAILABLE` for a scan that
fails. The core records the host only if the blob equals the key `ssh` was offered.

`Exec` ends in one `exit` event. A plugin's stream that ends without one is a plugin bug, which the
SDK reports as `INTERNAL`. Cancelling the call, which is how the core stops a command, drops the
plugin's stream, and the plugin must then kill the command and everything it started.

## Versioning

The package name carries the major version (PLAN section 7.8). Within `v1`, changes are additive
only, and `buf breaking` enforces it:

- Add fields, messages, enum values, `oneof` variants, and RPCs. Never renumber, rename, retype, or
  remove one, and never move a field into or out of a `oneof`.
- A removed field's number (and name) is `reserved`. Numbers that the design set aside are reserved
  already, e.g. `DescribeResponse` 4 (an earlier config schema, replaced by `instance_fields`) and
  12 (toolsets).
- Receivers ignore unknown fields. An unknown `oneof` variant decodes as no variant set: the core
  acks such a `ChannelEvent` by id and ignores it, so the plugin doesn't resend it forever.
- More generally, a `ChannelEvent` that fails conversion on the `Events` stream (an unknown nested
  variant or enum value, a missing "Always set" message, an empty id) is logged, acked by
  `event_id`, and dropped. A stream item can't be answered with `INVALID_ARGUMENT`, and leaving it
  unacked would make the plugin resend it forever.
- New optional behavior is announced, not assumed: plugins report typed capabilities in `Describe`,
  and the core sends its protocol minor version and feature names in `DescribeRequest`.
- A breaking change is a new package, `doozers.<package>.v2`, in its own directory, served next to
  `v1` for as long as the core supports both.

## Code generation

`crates/doozers-proto/build.rs` compiles every package with `tonic-prost-build`. Since `tonic` 0.14,
`prost` support lives in separate crates: `tonic-prost-build` generates the code, and the generated
code uses `tonic-prost`'s codec at run time.

- `protoc` comes from `PROTOC` if set, else from the `protoc-bin-vendored` crate, which bundles
  Google's binaries for Linux and macOS on x86-64 and ARM64. Building needs no system `protoc`. The
  well-known types (`google/protobuf/timestamp.proto`) come from the vendored include directory
  either way.
- Messages, and a client and a server for every service, are generated into `OUT_DIR` and included
  in one module per package, `doozers_proto::<package>::v1`, marked
  `#[allow(missing_docs, clippy::all, clippy::pedantic)]`. Comments in the `.proto` files become the
  Rust docs. Well-known types map to `prost-types`.
- `doozers_proto::FILE_DESCRIPTOR_SET` is the encoded descriptor set of every package, with its
  imports, for gRPC server reflection.
- `crates/doozers-proto/proto` is a symlink to the repository's `proto/`. Cargo follows it when
  packaging, so the published crate contains the `.proto` files and builds on its own.

## Checks

`buf.yaml` at the repository root declares the module (`proto/`), the `STANDARD` lint rules, and the
`FILE` breaking rules, the strictest set, which also catches changes that only break generated code,
such as a renamed field. From the repository root:

```sh
buf lint
buf format --diff --exit-code   # `buf format -w` fixes it
buf breaking --against '<base>' # e.g. a directory or '.git#ref=<commit>'
```

CI runs all three in the Protobuf job, comparing each pull request against its base and each push to
`main` against the previous tip of `main` (see [Continuous integration](ci.md)).

A deliberate break that can't be a new major version, such as renaming every package, carries the
commit trailer `Protobuf-Breaking: allow`, and CI skips `buf breaking` for it.

## Deviations from the PLAN snippets

The PLAN's Protobuf snippets (sections 8.2 to 8.7) were written before `buf` lint; they're updated
to match these files. The changes:

- Service names end in `Service`: `Plugin` became `PluginService`, `Admin` became `AdminService`.
- Streaming RPCs have their own request and response messages:
  `PutBlob(stream PutBlobRequest) returns (PutBlobResponse)`,
  `GetBlob(GetBlobRequest) returns (stream GetBlobResponse)`, both carrying a `BlobChunk`, and
  `Events(stream EventsRequest) returns (stream EventsResponse)`, with the `EventAck` in
  `EventsRequest`'s `oneof request` and the `ChannelEvent` in `EventsResponse`. Besides satisfying
  the lint, each stream direction can now gain fields independently.
- `InboundMessage.conversation` is a `doozers.types.v1.ConversationRef`, which the admin service's
  sessions use too.
- Fields that are `Option`s in `doozers-types` are `optional`: `BlobRef.name`,
  `InboundMessage.sender_display_name`, `reply_to`, and `message_id`, and `SendRequest.reply_to`.
- `DescribeResponse` reserves 12 (toolsets) at message level, since a `oneof` can't hold
  reservations, and `SandboxGrants` is defined in `doozers.plugin.v1`.
- `CreateWorkspace` reports an id already in use as `INVALID_ARGUMENT`, like refused options, since
  `Error` has no "already exists" variant and the core chooses unique ids.
- `ProviderService` (PLAN section 8.4) follows the same rules: `Complete` streams `CompleteResponse`
  messages, `GenerationParams` is `doozers.types.v1.GenerationParams`, and a tool use that starts
  has its call id and name in `BlockStart.tool`, a message of its own (`ToolUseStart`) because
  `optional` doesn't apply to a pair.

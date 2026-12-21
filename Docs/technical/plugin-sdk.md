# Plugin SDK

`doozers-plugin-sdk` is the plugin side of PLAN sections 7.4 and 8: everything a gRPC plugin must do
between being launched by the core and serving its kind service. The core side (launch, supervision,
the `Remote*` adapters) lives in `doozers-core`. The wire setup it builds on is in
[Plugin transport](plugin-transport.md); the shared constants are `doozers_proto::handshake` (see
[gRPC Protocols](protocols.md#launch-handshake)).

## Command line

A plugin's `main` calls `ChannelPlugin::run(configure)`, `ProviderPlugin::run(configure)`, or
`EnvironmentPlugin::run(configure)`, which parse the binary's command line (`cli.rs`, shared through
`run.rs`) with a hand-written parser, so the SDK needs no `clap`:

- `socket` is how the core launches the plugin (`doozers_proto::handshake::SOCKET_COMMAND`, the
  plugin's only argument). It runs `serve` below, so [Startup](#startup) applies. Nobody runs it by
  hand; run so, it still says that it's a Doozers plugin. It takes no further argument.
- `serve` runs the plugin as a [remote plugin](#remote-plugins). Its transport settings are flags,
  each also a key of a TOML file given with `--config` (unknown keys refused, flags win), the same
  for every plugin.
- No command, or `--help`, `-h`, or `help`, prints the usage for both. A mistake (an unknown command
  or option, a missing value, a repeated flag) names itself and exits with status 2, as does a
  `serve` setting that can't be used.

`ChannelPlugin::serve` and `serve_remote` stay for authors who want their own command line. Call
`run` first thing in `main`, because `socket` adopts fd 3.

### Version skew

The core passes `socket` to every plugin it launches. A plugin built before `run` ignores the
argument and keeps working with a newer core, so `DOOZERS_PLUGIN_PROTOCOLS` stays at 1. In the other
direction, a plugin built on `run` that an older core launches with no argument and with
`DOOZERS_PLUGIN_MAGIC` set prints that the core is older than the plugin and exits with status 1.
The core reports the exit and its stderr as a failed launch.

### Transport settings of `serve`

| Key (flag `--<key>` with `-` for `_`) | Meaning                                                        |
| ------------------------------------- | -------------------------------------------------------------- |
| `listen`                              | The address `tokio::net::TcpListener` binds. Required.         |
| `data`                                | The data directory `RemoteServer` creates if missing. Required. |
| `tls_cert`, `tls_key`                 | PEM certificate chain and private key. Both or neither.        |
| `token_file`                          | A regular file holding the bearer token                         |
| `config` (environment plugins only)   | The plugin's own settings, a TOML table. See below.            |

`--no-auth` is a flag only, never a file key, so every start says that it accepts any caller.

- Relative paths in the file are relative to the working directory, not to the file.
- The settings here are the plugin's transport. A channel's own settings, which a launched channel
  also gets, come from the instance's `config` in the core's `doozers.toml` through `Configure`, in
  both modes (PLAN section 7.7). `serve` has no file for them, so one place defines an instance.
  Their secrets therefore travel to a remote plugin, which is why the core wants TLS off loopback. A
  channel's file with a `[config]` table is refused.
- An environment plugin is the exception (PLAN section 7.6): its own settings are the `[config]`
  table of the `--config` file, handed to `configure` as `Configure::config()` (`{}` without the
  table; dates become RFC 3339 strings), and the core sends none. The core refuses `config` next to
  `address` for an environment instance, and the SDK refuses, with `INVALID_ARGUMENT` explaining
  that a remote environment's settings live in its own config file, a `Configure` whose
  `config_json` is a non-empty object. An environment's settings are largely credentials for
  something on the plugin's host, such as a container engine, and don't belong on the core's side.
- The token is `RemoteAuth::Bearer`. It comes from `token_file`, or from the environment variable
  `DOOZERS_<KIND>_<NAME>_TOKEN` (the kind and the plugin name in capitals, anything but a letter or
  digit in the name as `_`), e.g. `DOOZERS_CHANNEL_DISCORD_TOKEN` and
  `DOOZERS_ENVIRONMENT_DOCKER_TOKEN`. There's no flag for the token, as it would show in the process
  list. Both sources, or either with `--no-auth`, is an error, as is neither without `--no-auth`. A
  token must be one non-empty line of visible ASCII, the same rule as a launched plugin's; its
  trailing newline is dropped. A token file with any `0o077` mode bit set is refused, as the core
  refuses a secret key file inside the data root that others can read.
- OAuth (`RemoteAuth::Verify`) needs issuer and key settings that differ per deployment, so `serve`
  supports only a static token. A plugin that wants OAuth calls `serve_remote` itself.
- After binding, `serve` prints `listening on <address>` to stdout (useful with port 0), then runs
  `serve_remote`. Errors after the settings check (a failed bind, an unreadable certificate) exit
  with status 1.

## Startup

With `socket`, the SDK does these steps in order, and any failure ends the process with a message on
stderr:

1. Magic cookie: `DOOZERS_PLUGIN_MAGIC` must equal `doozers_proto::handshake::MAGIC_COOKIE`. Without
   it, someone ran the binary by hand: the plugin says that it's a Doozers plugin, launched by
   Doozers, and exits with status 1. Nothing else is touched, fd 3 included.
2. Protocol: `DOOZERS_PLUGIN_PROTOCOLS` is a comma-separated list of majors (spaces around entries
   are allowed). The SDK picks the highest one it also speaks (now only 1). A missing or malformed
   list exits with status 1; a list with no shared major exits with status 76
   (`EXIT_NO_SHARED_PROTOCOL`), naming both sides' versions, so the core knows not to retry the same
   binary.
3. Data directory: `DOOZERS_PLUGIN_DATA` must be an absolute path to an existing directory.
4. Fd 3: adopted as described in [Plugin transport](plugin-transport.md). Before taking ownership,
   the SDK checks with `F_GETFD` that it's open and with `fstat` that it's a socket, so a missing fd
   3 (whose number the runtime may already have reused for its own kqueue or epoll descriptor) is
   reported instead of being closed. It then sets `FD_CLOEXEC` and non-blocking mode, and checks
   `peer_addr()` to refuse a socket that isn't a Unix socket.
5. Token: the first line of stdin, ended by `\n` (or `\r\n`), 1 to 1024 visible ASCII characters, so
   `Bearer <token>` is a valid header value. Stdin ending first is an error.

A dedicated thread (`doozers-plugin-stdin`) reads the token and then keeps reading stdin until
end-of-file. It's a plain thread, not tokio's blocking pool: a blocking read can't be cancelled, and
a pending blocking task would hold up the runtime's shutdown. End-of-file means the core is gone,
and it's the only time the plugin exits on its own (PLAN section 7.4).

Once the server runs, the SDK prints `1|<protocol>|fd|3|grpc` on stdout and flushes it. After that
the SDK never writes to stdout; the core drains and ignores it.

## Authentication

A `tonic` interceptor layered over the whole server, health included, requires the metadata
`authorization: Bearer <token>`; anything else gets `UNAUTHENTICATED` without affecting the
connection. The comparison doesn't exit early on the first differing byte. A remote plugin checks
the token its `RemoteAuth` names instead ([Remote plugins](#remote-plugins)).

## State in the data directory

The SDK keeps its own state in `doozers-sdk/` inside `DOOZERS_PLUGIN_DATA`; plugin authors use the
rest of the directory. A remote channel plugin has this layout in the directory of each instance,
under `instances/` ([Remote plugins](#remote-plugins)).

```text
doozers-sdk/
  blobs/<sha256>       blobs the plugin put, until no unacked event refers to them
  blobs/<sha256>.json  their media type and file name
  outbound/<sha256>    blobs the core put, until the Send that uses them ends
  events/<seq>.pb      events the core hasn't acked yet
  tmp/                 partial writes
```

At startup the SDK empties `outbound/` and `tmp/`: a blob the core put is valid only until the RPC
that uses it ends, which can't outlive the process, and a file left in `tmp/` is an interrupted
write. It also deletes the inbound blobs in `blobs/` that no event in `events/` refers to (see
[Blobs](#blobs)). Every file reaches its final name by a rename from `tmp/`, so no reader ever sees
a partial one.

## Base service

`PluginService` delegates `Describe` and `Configure` to the kind (see [Channels](#channels)).
`Configure` parses `config_json` first and answers `INVALID_ARGUMENT` if it isn't JSON. `Shutdown`
answers at once and then starts the bounded shutdown described under [Lifecycle](#lifecycle); in a
remote plugin it only ends the core's open `Events` stream ([Remote plugins](#remote-plugins)).

### Blobs

Blob handles are the SHA-256 of the content, as 64 lowercase hex digits, the same form as the core's
blob ids (PLAN section 8.3). That's this SDK's choice of plugin-local handle, not a protocol
guarantee: the protocol allows any handle, and an id a plugin sends is only its claim about the
content. The core's `RemoteChannel` never trusts it: it always fetches with `GetBlob` and hashes
what arrives ([Plugin Host](plugin-host.md#inbound-attachments)).

- Inbound: the plugin calls `Blobs::put` (or `put_reader`) and puts the returned `MediaRef` in
  `InboundMessage::attachments`. The blob and its `.json` sidecar (media type and name) are synced
  to disk before `put` returns, so a persisted event never refers to a blob a crash could lose. The
  sidecar is written first and deleted last. Putting the same bytes again keeps the one file, and
  the last media type and name win.
- `GetBlob` serves only those blobs: the header (`BlobRef` with the file's actual size), then the
  data in chunks of at most 1 MiB. An unknown id is `NOT_FOUND`; a malformed one is
  `INVALID_ARGUMENT`. A blob whose sidecar is missing is served as `application/octet-stream`.
- Inbound blobs live as long as something refers to them. Identical bytes share one file, so the SDK
  counts, in memory, the attachments of spooled (unacked) events and the `put`s whose event hasn't
  reached the spool yet (counted before the files are written, so an ack of another event with the
  same bytes can't delete a blob a new event is about to use). Acking an event deletes each of its
  blobs that nothing else refers to; that is what frees inbound blobs. An event that never reaches
  the spool (a repeat of one already pending, or one the protocol can't carry) gives its `put`s up
  the same way. A crash between deleting the acked event's file and deleting its blobs, or a blob
  put and never sent, leaves files no spooled event refers to, and startup deletes them: the core
  acks only after storing an event and its attachments, so an unspooled blob is never needed again.
- `ReleaseBlob` deletes the named inbound blobs that nothing refers to and leaves the rest:
  releasing one an unacked event still carries (a second event with the same bytes, or the event
  whose ack hasn't arrived yet) does nothing, and the ack deletes it later. It never touches
  `outbound/`. Unknown ids are fine (releasing is idempotent); a malformed id fails the whole call
  before anything is deleted. The core's `RemoteChannel` releases an event's handles right after
  acking it (PLAN section 8.3), so the release usually finds them gone already.
- Outbound: `PutBlob` must send the header first, then data chunks of at most 1 MiB, exactly the
  header's `size` in total; anything else is `INVALID_ARGUMENT` and leaves nothing behind. A
  non-empty header id must equal the SHA-256 of the data. The blob lands in `outbound/` (not synced:
  it's transient) and the response carries its handle. Uploads of the same bytes share the file and
  are counted: each `PutBlob` adds a reference, and each `Send` that used the handle drops one when
  it ends, however it ends; the file goes with the last reference, so overlapping `Send`s with the
  same attachment don't break each other. An inbound blob with the same bytes is a separate file
  with its own lifetime. The channel's `send` reads it with `Blobs::open`, `read`, or `path`, and
  the next start empties `outbound/`.

## Public API

```rust
#[tokio::main]
async fn main() -> ExitCode {
    ChannelPlugin::new("irc", env!("CARGO_PKG_VERSION"))
        .output(OutputMode::Blocks)
        .can_initiate(true)
        .requested_grants(Grants::default())
        .run(|ctx: Configure| async move {
            let config: IrcConfig = ctx.parse_config()?;
            IrcChannel::connect(config, ctx.data_dir(), ctx.blobs().clone()).await
        })
        .await
}
```

- `ChannelPlugin::new(name, version)` with builder methods `output`, `can_initiate`,
  `requested_grants` (a `Grants { network_all, network_ports, read, write, unix }`, mirroring
  `SandboxGrants`), and `instance_fields` (a list of `doozers_types::InstanceField`, see
  [Instance settings](#instance-settings)). These answer `Describe` before the channel exists.
- `run(configure)` takes `Fn(Configure) -> impl Future<Output = Result<impl Channel>>` and returns
  the process's `ExitCode`. It parses the [command line](#command-line) and runs `serve` or a remote
  plugin. It uses the ambient tokio runtime; `#[tokio::main]` is enough. `serve(configure)` is its
  `socket` half: fd 3 is adopted after the runtime started, which is why step 4 above checks it's a
  socket before taking ownership. `serve_remote(RemoteServer, configure)` runs the same channel as a
  remote plugin ([Remote plugins](#remote-plugins)); `RemoteServer` and `RemoteAuth` are re-exported
  at the crate root.
- `Configure` gives `instance()`, `config()` (the JSON `Value`), `parse_config::<T>()` (serde,
  errors as `Error::InvalidRequest("invalid config: ...")` naming the key), `data_dir()`, and
  `blobs()`.
- `EnvironmentPlugin::new(name, version).requested_grants(grants)`, then `run`, `serve`, or
  `serve_remote(server, config, configure)`, each taking
  `Fn(Configure) -> impl Future<Output = Result<impl Environment>>`. `Configure` is shared by every
  kind.
- `Blobs`: `put`, `put_reader`, `open`, `read`, `path`.
- `convert`: the `doozers-types` and wire conversions in both directions, plus the `Error` and
  `Status` mapping (below), public so the core's adapters and tests can share them.
- `config`: `parse_duration` and `parse_size` (re-exported from `doozers_types`), and the serde
  field types `HumanDuration` and `ByteSize` built on them, so a plugin's `config` table writes
  durations (`"10m"`) and sizes (`"50 MiB"`) like `doozers.toml` does. The core's own config uses
  the same functions ([Configuration](config.md#values)).
- Re-exports `doozers_types` and `async_trait`, so a plugin uses the same versions as the SDK.

## Lifecycle

`serve` runs the server on its own task, prints the handshake line, and then waits for one of:

- stdin end-of-file: the core is gone;
- `Shutdown`: the core asks the plugin to stop (PLAN section 7.5's drain hint).

Either way it cancels the shutdown token (ending every `Events` stream and the event pump), marks
the server `NOT_SERVING` in health, and starts `tonic`'s graceful shutdown. Calls in flight get
`DRAIN_TIMEOUT` (5 s) to finish; open streams that the core doesn't end (a health `Watch`) are cut
after that, and `serve` returns. The SDK never exits for any other reason, and `serve` installs no
signal handlers: the core's SIGTERM and SIGKILL keep their default effect, which is safe because
unacked events are already on disk. (`serve_remote` stops on `SIGINT` or `SIGTERM` by default, with
the same drain.)

Health (`grpc.health.v1`): the overall service `""` and `doozers.plugin.v1.PluginService` are
`SERVING` from the start; the kind's service (`doozers.channel.v1.ChannelService`,
`doozers.provider.v1.ProviderService`, or `doozers.environment.v1.EnvironmentService`) is
`NOT_SERVING` until `Configure` succeeds. At shutdown `""` becomes `NOT_SERVING`.

## Channels

### Configure

`Configure` calls the plugin's `configure` closure with the parsed config, under a lock so calls
don't overlap. On success the SDK checks the channel against what `Describe` promised: its
`Channel::info()` must have the same `output` and `can_initiate`, and its `identity_namespace` must
follow the core's rule (`doozers_core::identity::validate_namespace`): the plugin name itself or
`<name>:...` (so plugin `echo` may report `echo` or `echo:test`, but not `echoer`), with every
`:`-separated part non-empty and free of whitespace and control characters. A mismatch is a plugin
bug and fails with `INTERNAL`, naming the namespace. It returns the namespace and marks
`ChannelService` serving. A failed `Configure` can be retried. After a successful one, any other
`Configure` on the connection is refused with `FAILED_PRECONDITION`, the same one included: a
connection configures one channel (a remote plugin's core opens another connection for another
instance, [Remote plugins](#remote-plugins)). `Events` and `Send` before the first are refused the
same way.

`Configure::parse_config` deserializes through `serde_path_to_error`, so every error names the key
path, e.g. `invalid config: tls.verify: invalid type: string "yes", expected a boolean`.

### Instance settings

`instance_fields` makes `Describe` report the fields (`DescribeResponse.instance_fields`) and set
`declares_instance_fields`. The SDK doesn't check the fields or the config: a plugin tests its list
with `doozers_types::check_fields`, and the core runs `check_fields` and then `validate_settings` on
every launch ([Plugin host](plugin-host.md#instance-settings)). A plugin that never calls
`instance_fields` leaves `declares_instance_fields` unset and the list empty, which tells the core
to skip its check. `convert::fields` converts a field in both directions.

### Events and persistence

Delivery is at least once (PLAN section 8.5), and the SDK makes it durable for every channel:

1. The first `Events` call starts the pump: it calls `Channel::events()` once and moves each event
   into the spool. An event the wire can't carry (a newer `doozers-types` variant) is logged and
   dropped. A stream error item is logged, and the pump waits before polling again (100 ms, doubling
   to 10 s while errors continue, reset by the next event), so a broken source doesn't spin. If the
   channel's stream ends, the pump stops and the next `Events` call calls `Channel::events()` again.
2. The spool writes each event, encoded as the wire `ChannelEvent`, to `events/<seq>.pb` (via
   `tmp/`, synced, renamed, directory synced) before offering it to any stream. The pump persists an
   event before it polls the channel's stream for the next one, so a channel whose stream is polled
   again knows the previous event is on disk: a push source can drop its own copy then. Persisting
   retries with backoff (100 ms to 10 s) rather than losing the event.
3. An event whose id is already pending is not stored again (a channel resending after its stream
   restarted). Once acked, the same id would be stored and sent again; the core deduplicates.
4. Each `Events` stream first sends every pending event in order, including those left by earlier
   streams and earlier processes, then new ones as they're persisted. A newer `Events` call ends the
   older stream, so there's one at a time.
5. An ack deletes the event's file and then calls `Channel::ack`. Acks for unknown ids are ignored.
   `Channel::ack` may therefore name an event emitted by an earlier run of the plugin.

At startup the spool loads `events/`. A file that doesn't decode is renamed to `<name>.corrupt` and
logged rather than deleted; a second file with an id already loaded is deleted; numbering continues
after the highest file seen.

### Send

`Send` converts the request (`INVALID_ARGUMENT` for a missing target or a bad id), checks that every
attachment handle exists (`INVALID_ARGUMENT` otherwise), refuses a `recipient` if the plugin didn't
declare `can_initiate`, and calls `Channel::send`. The returned message id goes back in
`SendResponse`. When the RPC ends, however it ends, it releases its reference to each distinct blob
the core put for it (see [Blobs](#blobs)).

### Conversions and errors

`convert` moves fields between `doozers-types` and `doozers.channel.v1` following the tables in
[gRPC Protocols](protocols.md#mapping-to-doozers-types). Wire to domain validates ids, requires
"Always set" fields, and refuses unspecified enum values and unknown `oneof` variants. Timestamps
keep nanoseconds in `0..1e9`, so a time before 1970 has negative seconds and positive nanoseconds.

The blob conversions assume this SDK's handles: a wire `BlobRef` id must parse as a SHA-256
`MediaId`. The protocol allows any plugin-local handle (see [gRPC Protocols](protocols.md)), so the
helpers refuse plugins with other handles, and a parsed id is only the plugin's claim about the
content. The core's `RemoteChannel` uses these helpers but takes a message's attachments out before
converting it, so it accepts any handle, and it never trusts one: it fetches the bytes with
`GetBlob` and hashes them.

| `doozers_types::Error`        | gRPC status        | Back to `Error` (`error_from_status`) |
| ----------------------------- | ------------------ | ------------------------------------- |
| `InvalidId`, `InvalidRequest` | `INVALID_ARGUMENT` | `InvalidRequest`                      |
| `NotFound`                    | `NOT_FOUND`        | `NotFound`                            |
| `Unavailable`                 | `UNAVAILABLE`      | `Unavailable` (no `retry_after`)      |
| anything else                 | `UNKNOWN`          | `Other`, carrying the status          |

`Unavailable`'s `retry_after` doesn't cross the wire in v1; the outbox retries with its own backoff.

## Environments

`EnvironmentPlugin` has the same entry points as `ChannelPlugin` (`new`, `requested_grants`,
`serve`, `serve_remote`, `run`) and serves `doozers.environment.v1.EnvironmentService` by adapting
the `doozers_types::Environment` its `configure` closure returns. The closure gets the same
`Configure` as a channel's. `Describe` reports `PLUGIN_KIND_ENVIRONMENT` and the plugin's
`EnvironmentCapabilities`: the builder method `EnvironmentPlugin::ssh_relay()` sets `ssh_relay`, and
nothing else is set. The capability means the plugin serves `Relay` for ssh-agent requests and
known-hosts lookups, and `ScanHostKey`; the SDK has no separate switch for them.

- `Configure` calls the closure under a lock, as for channels, answers with an empty identity
  namespace, and marks `EnvironmentService` serving. A repeated identical `Configure` (same instance
  name and settings) is answered without calling the closure; any other is `FAILED_PRECONDITION`,
  and so is every `EnvironmentService` call before the first.
- Requests are validated before the plugin sees them: a workspace id must be 1 to 64 of `a-z`,
  `0-9`, `-`; `options_json` must be a JSON object (`""` is `{}`); `Exec` needs its `timeout`; an
  unknown enum or `oneof` value is `INVALID_ARGUMENT`. `CreateWorkspace` also refuses a workspace
  the plugin returns under another id (`INTERNAL`).
- `Exec` streams what the plugin's stream yields. It owns that stream, so when the core cancels the
  call (tonic drops the response stream) the plugin's stream is dropped, and that is the plugin's
  cue to kill the command and everything it started. The SDK also drops it right after the exit
  event, which is always the last message, and after an error. A stream that ends without an exit
  event is reported as `INTERNAL`, naming a plugin bug.
- `Relay` reads the core's first message, which must be `open` (anything else is
  `INVALID_ARGUMENT`), and calls `Environment::relay` with the workspace id and the rest of the
  core's messages as a stream of `RelayReply`s. That stream ends when the core ends its side, and a
  message the SDK can't convert ends it too. What the plugin's stream yields is sent to the core,
  and dropping it, which tonic does when the core cancels the call, is the plugin's cue to stop. The
  default `Environment::relay` refuses with `InvalidRequest`, so a plugin without the capability
  needs nothing. The replies include a `KnownHostsReply` for each `KnownHostsRequest` the plugin
  sent. The conversions refuse a lookup or a reply over the
  [size limits](protocols.md#mapping-to-doozers-types) of the messages.
- `ScanHostKey` calls `Environment::scan_host_key` with the workspace id, host, port, and key type
  and returns the key blob. An empty or over-long host or key type, and a port outside 1 to 65535,
  are `INVALID_ARGUMENT`. The default refuses with `InvalidRequest`, so a plugin without the
  capability needs nothing, and a plugin with it usually calls
  [`scan_host_key`](#ssh-host-key-scan).
- Errors map as in [Conversions and errors](#conversions-and-errors). `convert::environment` has the
  field conversions in both directions (see
  [gRPC Protocols](protocols.md#mapping-to-doozers-types)).
- There is no persistence to manage: workspaces belong to the plugin's backend, and `ListWorkspaces`
  is how the core finds them again after a restart. Blobs aren't used, but `Configure::blobs()`
  exists for every kind.

## Providers

`ProviderPlugin` has the same entry points as `ChannelPlugin` (`new`, `requested_grants`,
`instance_fields`, `serve`, `serve_remote`, `run`) and serves `doozers.provider.v1.ProviderService`
by adapting the `doozers_types::Provider` its `configure` closure returns. The closure gets the same
`Configure` as a channel's. `Describe` reports `PLUGIN_KIND_PROVIDER` and the plugin's
`ProviderCapabilities`, which the builder methods `media_types` and `reasoning` set. They are what
the plugin as a whole can do. What each model accepts is in the `ModelInfo` of `list_models`, which
is what the core goes by.

- `Configure` works as for channels (a lock, one provider per connection, a failed one can be tried
  again) and answers with an empty identity namespace. There is nothing to check against `Describe`:
  a provider has no `info`.
- `ListModels` calls `Provider::list_models`, and a failure is its status.
- `Complete` converts the request (`convert::provider`, which refuses what the protocol forbids: an
  empty model, a block with no variant, a tool input that isn't JSON), checks that every media
  handle in it exists (`INVALID_ARGUMENT` otherwise), and calls `Provider::complete`. A failure
  before the stream is the call's status. The response stream converts each event as the plugin
  yields it, and ends with the status of the first error item (an `Unavailable` from the provider is
  `UNAVAILABLE`, the rest as in [Conversions and errors](#conversions-and-errors)). Nothing the
  plugin yields after an error is sent. The stream also ends with `UNAVAILABLE` when the connection
  or the plugin stops, which the core counts as retryable.
- The plugin owns the stream it returns. When the core cancels the call, tonic drops the response
  stream, which drops the plugin's, and that is its cue to abandon the request to the model API.
- **Media are the core's blobs.** The core uploads each distinct blob a request refers to with
  `PutBlob` before `Complete`, and the request carries the handles. The plugin reads them with
  `Configure::blobs()` (`Blobs::read` or `Blobs::open`) while it builds its request or streams the
  response. The call holds a reference to each distinct blob (`OutboundBlobs`) until its response
  stream is dropped, however it ended, and then releases it, so a blob is deleted when the last call
  that uses it ends. A handle that no `PutBlob` made, or one a finished call released, is
  `INVALID_ARGUMENT`.
- A provider keeps no state of its own that the SDK manages: no spool, no inbound blobs.
  `Configure::data_dir()` is the instance's directory, which the plugin may use for a cache.
- Errors map as in [Conversions and errors](#conversions-and-errors), except that a provider's own
  `Error::Other` is `INTERNAL` (`provider_status`) and not `UNKNOWN`. The core takes `UNKNOWN` from
  a plugin that died mid-call to be retryable, and a refused API key isn't.

## Remote plugins

A plugin someone runs themselves, which the core connects to over TCP (PLAN section 7.6, the core
side in [Plugin Host](plugin-host.md#remote-plugins)), is
`ChannelPlugin::serve_remote(server, configure)` instead of `serve`. The `serve` subcommand of
[`run`](#command-line) builds the `RemoteServer` from its settings and calls it. The services and
`Configure` are the same, once for each connection; what differs:

- `RemoteServer::new(listener, data_dir, auth)` takes a bound `tokio::net::TcpListener`, the data
  directory (created with mode 0700 if missing; `doozers-sdk/` inside it as above), and a
  `RemoteAuth`: `Bearer(token)` (exact match, as for a launched plugin; an empty token refuses every
  call, with a warning, so an unset setting can't open the plugin), `Verify(fn)` (the token after
  `Bearer `, never empty, for tokens an OAuth server issued to the core), or `None`. There are no
  startup checks, no fd 3, no stdin, and no handshake line.
- `.tls(rustls::ServerConfig)` serves TLS (`tls` feature), setting the `h2` ALPN protocol. Each
  connection's handshake runs on its own task with a 10 s limit, so a slow or failing client doesn't
  hold up the accept loop; failures are logged at info level with the peer address, as is every
  accepted connection. Without it, the server speaks HTTP/2 over plain TCP.
- `.shutdown_on(future)` replaces the default stop signal, `SIGINT` or `SIGTERM`. Then the server
  drains as under [Lifecycle](#lifecycle) and `serve_remote` returns `Ok(())`; it returns an
  `io::Error` if the data directory or the SDK's state can't be opened or the server fails.
- **One channel per connection.** The core opens one connection for each instance and sends it that
  instance's `Configure`. `serve_remote` builds the services of a channel (the channel service,
  `PluginService`, and health) for each accepted connection, in the module `server::connections`,
  and serves that connection with a tonic server of its own, so each connection has its own `Shared`
  state, health status, and `Shutdown` token. The `Configure` of the connection builds the channel
  (`configure` runs once per connection, and another `Configure` on it is refused), the settings of
  one instance never reach another's channel, and a `GetBlob` for another connection's blob is
  `NOT_FOUND`. One connection's event backlog or slow `Send` doesn't hold up another's, because they
  share no queue.
- **A connection has no state until `Configure`.** The spool, the blobs, and `ctx.data_dir()` are
  opened by the connection's `Configure`, which is an authenticated call like any other, so a peer
  that can't authenticate, or a core that only calls `Describe`, makes no directories. The blob
  calls of a connection that hasn't configured fail with `FAILED_PRECONDITION`.
- **State is the instance's, found by its key.** `ConfigureRequest.instance_key` is 128 random bits
  the core gives the instance for life, and the SDK keeps the instance's state in
  `<data>/instances/<hex(sha256(key))>/` (`instance_data_dir`, in `server::instances`): the spool,
  the blobs, and `ctx.data_dir()` with the SDK's `doozers-sdk/` inside it. The hash keeps the key
  out of paths and logs and makes any key a safe directory name. The directory survives the
  connection, so the next connection of the instance, with new settings or none, finds what the last
  channel left and the events the core hadn't acked, which `Events` sends again. The core stores
  events by id, so the ones it had stored are dropped. A key longer than 256 bytes is refused with
  `INVALID_ARGUMENT`. A `Configure` with no key (a core that predates it) gets
  `<data>/connections/<n>/`, deleted when the connection ends, and the directories a crash left
  there are deleted when the plugin starts. That is the only place the startup cleanup touches.
- **The newest connection wins a key.** `server::instances::Instances` holds one gate for each key
  that some connection holds or waits for. A `Configure` cancels the `taken_over` token of the
  connection that asked for the key before, and waits up to 15 s for the gate. The older connection
  stops its server, cancels the channel's tasks, waits `DRAIN_TIMEOUT` for them, drops the channel,
  and only then lets go of the gate (`Kind::ended`), so the new `configure` runs with the old
  channel gone and its pump stopped. The core opens one connection per instance, so the older
  connection is stale or half open. This also keeps one login to the instance's network (an IRC
  nick, a Discord Gateway session, an IMAP idle) and one pump writing the spool. A `Configure` that
  was overtaken while it waited fails with `ABORTED`, and one the older connection never released in
  time with `UNAVAILABLE`, which the core retries. A `Configure` still running when its connection
  ends is waited for (`configure_lock`, bounded by `DRAIN_TIMEOUT`): it sees the cancelled token,
  drops the channel it built, lets go of the claim, and fails with `UNAVAILABLE`, so the key never
  has a second channel. Tasks that don't stop within `DRAIN_TIMEOUT` are aborted and awaited before
  the channel is dropped and the key released.
- **Closing the connection ends the channel, not the state.** The connection's stream is wrapped
  (`Tracked`) so that dropping it, which hyper does when the HTTP/2 connection ends for any reason,
  cancels the connection's token. That ends the channel's pump, its `Events` streams, and its acking
  tasks, stops the connection's server, and drops the channel. The directory stays. The plugin pings
  an idle connection every 30 s and closes it after 20 s without an answer, so a core that vanished
  doesn't keep its channel, and the settings in it, forever. Stopping the plugin cancels every
  connection's token the same way and drains each for `DRAIN_TIMEOUT`.
- **When the state is deleted.** `ShutdownRequest.forget`, which the core sends on a connection it
  is closing because it removed the instance, deletes the connection's directory once the channel is
  dropped, unless a newer connection has taken the key since. The core sends it best effort, so a
  sweep deletes a directory nothing has used for 30 days. A connection touches
  `doozers-sdk/last-used` in its directory when it configures and when it ends, and the sweep, at
  startup and daily, deletes the directories whose marker is older, leaving the ones a connection
  holds or waits for. It moves a directory aside before it deletes it, so a connection that claims
  the key meanwhile finds none.
- **Old state isn't read.** Before the state was kept by key, a remote channel plugin kept the SDK's
  state at the top of its data directory (`doozers-sdk/`, with the plugin's own files beside it).
  Nothing reads or deletes that now. The plugin logs a warning at startup that names what it finds
  there other than `instances/` and `connections/`, and the
  [user documentation](../user/remote-plugins.md#upgrade-from-an-earlier-version) says to delete it
  once nothing needs it. Moving it into an instance's directory would take the key of an instance
  that doesn't exist yet when the plugin starts.
- **A probe is a connection.** The core's `Describe` of a plugin without an instance (to build the
  form for a new one) is a connection that calls `Describe`, maybe `Shutdown`, and closes. It
  configures nothing, shares nothing with the connections that run instances, and makes no
  directory, so it can't disturb them.
- **Isolation is the plugin's.** All the connections run in one process, and the plugin holds every
  connected instance's settings, secrets included, in memory. The SDK keeps the instances' state
  apart, but code that shares statics or a client between the channels it builds shares it between
  instances, and so does anyone who runs the plugin. An operator launches plugins whose users don't
  trust each other.
- `Shutdown` (`base::OnShutdown::Detach`) ends the connection's current `Events` stream, and with
  `forget` marks the connection's state for deletion. Nothing else: the core is disconnecting, and
  the plugin keeps serving its other connections. The health status of the connection stays
  `SERVING`.
- A remote environment plugin is the exception to the connection-per-component model: it has one
  environment, built by the first `Configure` and shared by every connection, and it has no config
  from the core. `EnvironmentPlugin::serve_remote` takes the plugin's own settings as an extra
  `config` argument (the `[config]` table of `serve --config` when `run` calls it), and refuses a
  `Configure` that carries any ([Transport settings of `serve`](#transport-settings-of-serve)).
  `Shutdown` is a no-op for it: the core is disconnecting, and an open `Exec` ends with the
  connection.
- `ProviderPlugin::serve_remote` is built like the channel's: one provider per connection, state
  found by the instance key (the blobs and `ctx.data_dir()`, with no spool), the newest connection
  winning a key, `forget` deleting the state, and the same sweep. A `Complete` that is open when its
  connection ends is cut with `UNAVAILABLE`, and the blobs it held are released with the
  connection's state kept.

`crates/doozers-plugin-sdk/tests/remote_instances.rs` serves a channel on loopback and opens several
connections to it as a core does: two instances with different settings, each with its own events,
blobs, and data directory and unable to fetch the other's blobs; closing one connection dropping its
channel and keeping its state while the other keeps working; a connection that only calls `Describe`
and `Shutdown`, or never authenticates, making no state; a reconnect with new settings getting the
events the core hadn't acked, their blobs, and the files the channel left; an instance with another
key seeing none of that; a newer connection taking a key from an open older one, with the old
channel dropped before the new `configure` runs; a core that sends no key getting a directory that
goes with its connection; `forget` deleting the state of one instance and a plain `Shutdown` keeping
another's; stopping the plugin ending every channel and keeping the state; and startup deleting what
a crash left and the directories nothing has used for 30 days. The unit tests of
`server/instances.rs` cover the gate, the sweep, and the legacy-state report.

## TLS

The SDK makes no TLS connections of its own: the core reaches a launched plugin over a private
socket pair. Channel plugins make their own (IRC, IMAP, SMTP, WhatsApp), so the default `tls`
feature exposes `doozers_plugin_sdk::tls`: `root_store()` (the Mozilla roots compiled in from
`webpki-root-certs`), `client_config()` (a `rustls::ClientConfig` with those roots, the safe default
protocol versions, and the `aws-lc-rs` provider named explicitly), and
`client_config_with_roots(roots)` (the same with other roots), and re-exports `rustls`. This is the
same trust store as the core's built-in providers, never the OS store, which a sandboxed plugin may
not be able to read. `server_config(cert_chain_pem, key_pem)` is a remote plugin's server config
(the chain with the server's certificate first; a PKCS #8, PKCS #1, or SEC1 key that must match it;
no client certificates). A plugin that needs no TLS can turn the feature off.

## SSH host key scan

`doozers_plugin_sdk::ssh::scan_host_key(host, port, key_type, timeout)` fetches the host key an SSH
server presents, as `ssh-keyscan` does, and returns the key blob (the SSH wire encoding that
`known_hosts` holds in base64). An environment plugin uses it to implement
`Environment::scan_host_key`, which the core calls to check a workspace's first use of a host: it
scans the host and the core compares the result with the key the workspace's `ssh` was offered.
`key_type` is what OpenSSH's `KnownHostsCommand` passes as `%t`: `ssh-ed25519`,
`ecdsa-sha2-nistp256`, `ecdsa-sha2-nistp384`, `ecdsa-sha2-nistp521`, or `ssh-rsa`. Certificates,
`sk-` keys, DSA, and every other name are refused before anything is sent.

The scan runs from the machine the plugin runs on. A plugin shouldn't scan through the workspace's
own network, because a workspace's root controls name resolution there and could make the scan
confirm a fake key ([Docker environment](environment-docker.md#host-key-scans)). A host that only
the workspace's network reaches can't be scanned, and an admin pins its key.

The scan is a minimal SSH client over tokio TCP. It exchanges identification strings (RFC 4253
section 4.2, skipping lines before the server's, with a cap on their length and number), sends a
`KEXINIT` offering only `curve25519-sha256` and its `@libssh.org` alias and only the host key
algorithms for `key_type`, and answers with `KEX_ECDH_INIT` carrying an X25519 key from `aws-lc-rs`.
For `ssh-rsa` it offers `rsa-sha2-512` and `rsa-sha2-256`, never SHA-1. The packets are the
unencrypted binary packets of RFC 4253 section 6, and a packet longer than 35000 bytes is refused.
`IGNORE` and `DEBUG` messages are skipped, and `DISCONNECT` ends the scan with the server's reason.

The scan then computes the exchange hash over both identification strings, both `KEXINIT` payloads,
the host key, both ephemeral keys, and the shared secret (RFC 8731 section 3.1), and verifies the
server's signature over it with the host key, using `ssh-key`. That proves the server holds the
key's private half, so a server can't present a key it saw elsewhere. The key's type must also be
the one asked for. The scan sends `DISCONNECT` as soon as the signature checks out, without
`NEWKEYS`, and authenticates nothing.

- The whole call is bounded by `timeout`, connecting included for `scan_host_key`.
- Each error names its step: `connect`, `banner`, `key exchange`, `no common algorithm`,
  `disconnected by the server`, `host key`, `bad signature`, or a timeout. Text the server sent
  appears only as an excerpt of at most 64 bytes with everything but printable ASCII escaped.
- A scan only reports which key the server holds. The caller decides whether to trust it.
- **RSA host key sizes.** The scan reads and verifies keys with `ssh-key`, which refuses an RSA host
  key under 2048 bits and builds the verifying key with `rsa`'s default limit of 4096 bits. A server
  whose RSA host key is outside 2048 to 4096 bits, or that only offers `ssh-rsa` with SHA-1, fails
  the scan, though OpenSSH's client accepts such a key. The check fails closed: the plugin can't
  confirm the key, so the workspace's `ssh` refuses the host. Other key types have no such limit.
- The tests run the scan against a fake server over an in-memory stream, against the exchange hash
  of a vector computed with an independent implementation, and against a throwaway OpenSSH `sshd` on
  loopback with a host key of every type (skipped, with a printed reason, when `sshd` or
  `ssh-keygen` is missing; `DOOZERS_REQUIRE_SSHD=1` makes that a failure).

## The echo plugin

`plugins/doozers-channel-echo` (`publish = false`) is a channel plugin for tests of the plugin host,
built on the SDK. It talks to nobody; tests drive it through files in its data directory:

| Path            | Meaning                                                                     |
| --------------- | --------------------------------------------------------------------------- |
| `inject/*.json` | Inbound events to emit, in file-name order (write elsewhere, rename in)     |
| `sent.jsonl`    | One line per `Send`: `message_id` (`echo-<n>`), `message`, `attachment_texts` |
| `acks.jsonl`    | One line per event the core acked: `event_id`                               |

An injection is `{"event": <ChannelEvent>, "attachments": [{"text", "media_type", "name"}]}`, the
event in `doozers-types` JSON and `attachments` optional (message events only; each is stored with
`Blobs::put` and appended to the message's attachments, so `GetBlob` and `ReleaseBlob` can be
exercised). The plugin deletes an injection when the SDK polls its stream again, that is once the
event is persisted, so after that only the SDK's spool has it: killing the plugin then shows that
the SDK resends it. A file that doesn't parse is renamed to `*.bad`.

Config, all optional, unknown keys refused: `namespace` (default `"echo"`); `echo` (default `false`;
when set, every sent message comes back as an inbound message from `echo_sender`, default
`"echo-user"`, in the same conversation, with event and message id `echo-<n>` and the attachments
stored again as the plugin's own blobs); `unavailable` (recipients whose sends fail with
`UNAVAILABLE`). The files are in the data directory, which for a remote instance is its directory
under `instances/` (`doozers_plugin_sdk::instance_data_dir`). It reports `output = blocks` and
`can_initiate = true`.

It's built on `run` like the shipped plugins, so `doozers-channel-echo serve` runs it as a remote
plugin, with the token in `DOOZERS_CHANNEL_ECHO_TOKEN` or `--no-auth`.
`plugins/doozers-channel-echo/tests/cli.rs` tests the command line through the binary.

Its integration tests (`plugins/doozers-channel-echo/tests/plugin.rs`) launch the binary exactly as
the core will: the `socket` argument, a `socketpair`, the plugin's end made fd 3 with `dup2` in
`pre_exec`, the token on stdin, the scrubbed environment, then the handshake line, then every RPC
through the generated clients with a bearer interceptor and 16 MiB limits.

### Using it from other tests

Cargo gives integration tests the path of a binary (`env!("CARGO_BIN_EXE_doozers-channel-echo")`)
only within the binary's own package, and builds the binary before running them. So tests that
launch the echo plugin through the real host (plugin launch, supervision, `RemoteChannel`) belong in
`plugins/doozers-channel-echo/tests/`, with `doozers-core` as a dev-dependency of the echo crate;
that works for `cargo test --workspace`, `cargo test -p doozers-channel-echo`, and any target or
build directory. A discovery test can symlink that path into `<root>/plugins/`.

From another package there's no reliable path: test executables live in the build directory
(`CARGO_BUILD_BUILD_DIR`), binaries in the target directory, and `cargo test -p doozers-core`
doesn't build the echo binary at all.

## The echo provider plugin

`plugins/doozers-provider-echo` (`publish = false`) is a provider plugin for the same kind of test,
built on `ProviderPlugin::run`. Its models reply with what they were asked, or with what a test
scripted. Tests drive it through files in its data directory:

| Path               | Meaning                                                                    |
| ------------------ | -------------------------------------------------------------------------- |
| `script/*.json`    | The completions to give, one file each, in file-name order (rename in)     |
| `requests.jsonl`   | One line per completion: `model`, `system`, `tools`, and `messages`        |
| `completions.jsonl` | One line per completion that ended: `done`, or `dropped` if the core hung up |

A completion takes the first script and deletes it. A script is `{"blocks": [<Block>], "stop": ...}`
(each block streams in two deltas, and `stop` is `tool_use` if there is a tool use block),
`{"fail": {"kind": "unavailable" | "other" | "invalid", "message": "...", "after_text": "..."}}` (a
call that fails with `UNAVAILABLE`, `INTERNAL`, or `INVALID_ARGUMENT`, or with `after_text` a stream
that fails after that text), or `{"hang": true}` (a stream that starts and then waits for the core
to hang up). Without a script, the reply is `echo: <text of the last user message>` and a line
`[<media type>, <n> bytes: <text>]` for each of its attachments, which the plugin read through
`Blobs`. `requests.jsonl` has each attachment's bytes as text too.

Config, all optional, unknown keys refused: `models` (default `["echo-1"]`), `media_types` (default
`["image/png", "text/plain"]`), and `token`, a secret that nothing uses, so tests can see where a
secret goes. A model the instance doesn't list is `INVALID_ARGUMENT`. `doozers-provider-echo serve`
runs it as a remote plugin, with the token in `DOOZERS_PROVIDER_ECHO_TOKEN` or `--no-auth`.

Its tests (`plugins/doozers-provider-echo/tests/`) run it through the real plugin host, for the
reason given [above](#using-it-from-other-tests). They are listed in
[Plugin host](plugin-host.md#tests).

# Plugin host

Code: `crates/doozers-core/src/plugin_host/` (`doozers_core::plugin_host`). Design: PLAN sections
4.3, 7.3, 7.4, 7.5, 7.6, 7.7, 7.8, 7.9, 8.3, 8.5, 11.6, 12.1, 12.4, and 13.4. The plugin side of the
same steps is the [Plugin SDK](plugin-sdk.md); the wire setup is
[Plugin transport](plugin-transport.md); the trampoline is the [Plugin sandbox](sandbox.md).

The plugin host launches gRPC channel, provider, and environment plugins. A channel plugin is a
`[channel.<plugin>]` table of `doozers.toml`, and its instances are in the database
([Instances](instances.md#channel-instances)). The host takes an instance of a table without
`address` from the plugin's binary to a configured plugin, wraps the result in a `RemoteChannel`,
registers that with the registry and the session manager, and supervises it: health checks,
relaunches with backoff, and the stop sequence. A table with `address` is a remote plugin that
someone else runs: the host connects to it instead ([Remote plugins](#remote-plugins)), and
supervises the connection the same way. Each instance has its own process (or connection) and its
own supervisor.

Launching, connecting, the `Describe` check, supervision, and the `Describe` cache work on a
`PluginInstance` (`plugin_host::instance`): the kind, name, key, plugin, component, `config`, and
either a launched binary with its sandbox or a remote address. A `KindSpec` holds what differs
between the kinds of gRPC plugin: the kind `Describe` must report, the capabilities it checks,
whether `Configure` returns an identity namespace, and the service whose health supervision checks.
A kind's configuration converts to a `PluginInstance` and supplies the `Attach` that registers a
plugin that came up.

## Launch

`Launcher::launch_channel(&ChannelInstance)` runs these steps under a `launch` span, inside the
supervisor's `channel{name=<name>}` span. Any failure after the spawn kills the plugin's whole
process group before the error returns.

1. Sandboxed instances are refused at once if the startup host check failed (`Launcher::new` takes
   its result): one clear error instead of each launch failing in the trampoline.
2. Discovery: `config::discover_plugin` (`<root>/plugins/`, then `PATH`), the same lookup the config
   loader used, so the binary checked is the binary run. The path is then resolved (`canonicalize`):
   the file granted in the spec, recorded in the pid file, and run is one file.
3. Orphan cleanup (below).
4. The data directory `data/channel/<key>/` (the instance's id) and its `tmp/` are created with mode
   0700. A data directory that is a symbolic link is refused, as the trampoline does.
5. The sandbox spec (below), validated.
6. A per-launch token: 32 bytes from the OS (`getrandom`), as 64 hex digits.
7. The spawn (below). The token is written to stdin as one line, and stdin stays open.
8. The handshake line: one line of at most 256 bytes from stdout within 10 s, parsed with
   `doozers_proto::handshake::HandshakeLine::parse`; the protocol it names must be one the core
   offered. After the line, a task drains stdout and ignores it.
9. The gRPC connection over the core's end of the socket pair (below).
10. `Describe` (10 s): `core_protocol_minor` 0 and no `core_features` (v1 has no optional features
    yet; they announce additions within `v1`). The kind must be `PLUGIN_KIND_CHANNEL`, the name must
    be the binary's `<name>`, and the channel capabilities must be present with an output mode the
    core knows.
11. The instance settings ([below](#instance-settings)): when `Describe` announces
    `declares_instance_fields`, the declared fields must be well formed and the instance's config
    must fit them.
12. `Configure` (60 s, since plugins connect to their service in it) with the instance name and
    `PluginConfig::to_json()`, secrets resolved.
13. The returned identity namespace must pass `identity::validate_namespace(component, namespace)`.

## Instance settings

A plugin that sets `declares_instance_fields` in `Describe` lists the settings an instance has in
`instance_fields` ([Protocols](protocols.md)). After `Describe` and before `Configure`,
`describe_and_configure` converts the list (`doozers_plugin_sdk::convert::fields`), runs
`doozers_types::check_fields` on it, and runs `doozers_types::validate_settings` on
`PluginConfig::to_json()`, so a secret reference has already become the string the plugin will get.
The two failures are `LaunchError::InvalidFields` and `LaunchError::Settings`. `Settings` holds one
entry per problem: a required field with no value, a value of the wrong type, or a key no field
declares (a key inside a table counts by its dotted path). The entries name keys and never contain a
value, so a secret can't leak through them. `Configure` isn't called after either failure.

A plugin that doesn't declare its fields isn't checked, and the plugin's own validation in
`Configure` is all there is. A plugin declares them by setting `declares_instance_fields` or by
listing some, so one that fills in the list and forgets the announcement is still checked. An
announced empty list means the plugin has no settings, and any key in the config is refused.

A field of a type the core doesn't know (`FieldType::Unknown`) is kept, and only its value goes
unchecked: it can still be required, and its key isn't unknown. A blank value (`null`, or a string
of only whitespace) is no value: it fails `required`, and `without_blank` leaves it out of the
`config_json` the plugin gets, so the plugin applies its default. The plugin's own validation still
runs after the core's check, for what a field can't say.

## Failures

`LaunchError`, with `is_retryable()` for supervision. Non-retryable means not until the binary or
the configuration changes. Every message is safe to log: plugin-provided text (status messages, the
namespace, stderr) has the instance's secret values and the token replaced by `<redacted>`
(`config::scrub`).

| Failure | Variant | Retryable |
| ------- | ------- | --------- |
| Sandbox check failed at startup, instance sandboxed | `SandboxUnavailable` | no |
| No binary in `<root>/plugins/` or on `PATH` | `NotFound` | no |
| Data directory, spec file, pid file, token | `Prepare`, `Paths`, `Spec` | `Prepare` yes |
| The process can't be started | `Spawn` | yes |
| Exit status 125 from the trampoline, or 71 from macOS `sandbox-exec` (sandboxed only) | `Sandbox` | no |
| Exit status 76 before the line | `NoSharedProtocol` | no |
| Any other exit (or stdout closed) before the line | `Exited` | yes |
| No line within 10 s | `HandshakeTimeout` | yes |
| A malformed line | `Handshake` | yes |
| A protocol the core didn't offer | `Protocol` | no |
| The connection can't be set up (for a remote plugin also TCP, TLS, and 10 s for both) | `Connect` | yes |
| A remote plugin's OAuth token request fails | `Auth` | yes |
| `Describe` fails or times out | `Rpc` | yes |
| `Configure` fails | `Rpc` | no for `INVALID_ARGUMENT`, `FAILED_PRECONDITION`, `INTERNAL`, `UNIMPLEMENTED`; else yes |
| Wrong kind or name, no channel capabilities, unknown output mode | `Mismatch` | no |
| Declared instance settings that are malformed | `InvalidFields` | no |
| An instance config that doesn't fit the declared settings | `Settings` | no |
| A namespace that isn't the plugin's own | `Namespace` | no |
| `connect_remote` on an instance without `address` (or `launch_channel` on one with it) | `NotRemote` (`NotLaunched`) | no |

Supervision retries every failure of a remote plugin anyway ([Remote plugins](#remote-plugins)).

The failures before the handshake completes carry the plugin's last stderr lines (`stderr()`), and
their message ends with the last non-empty one, so a trampoline failure reads like
`the sandbox trampoline failed (exit status: 125): Error: ...`. Those lines were also logged as they
arrived.

## Spawning

The program is the trampoline,
`<doozers exe> sandbox-exec run/sandbox/channel/<key>.json -- <binary> socket`. The trampoline
inherits the core's environment and builds the plugin's scrubbed one itself. With
`unsandboxed = true` the host skips the trampoline, logs `running the plugin unsandboxed` at warn
level on every launch, and runs `<binary> socket` itself with exactly the environment the trampoline
would give it (`sandbox::scrubbed_env`) and the data directory as working directory.

`socket` (`doozers_proto::handshake::SOCKET_COMMAND`) is the plugin's only argument. It tells a
plugin built on `ChannelPlugin::run` that the core launched it and that fd 3 is its socket; the same
binary run with `serve` is a [remote plugin](#remote-plugins). A plugin built before `run` ignores
the argument ([Plugin SDK](plugin-sdk.md#version-skew)).

In the child, between `fork` and `exec` (`pre_exec`, async-signal-safe calls only):

- `setsid()`: the plugin leads a new session and process group, so the host can signal the whole
  group and a terminal's Ctrl-C doesn't reach plugins directly.
- The plugin's end of the socket pair becomes fd 3 with `dup2` (or, if it already is fd 3, its
  close-on-exec flag is cleared). Everything else the core opens is close-on-exec, and the
  trampoline passes fds 0 to 3 through `exec` (including macOS `sandbox-exec`).

The pid survives both `exec`s, so the spawned process is the plugin.

## The sandbox spec

Written with `Spec::to_json` to `run/sandbox/channel/<key>.json`, mode 0600 (via a temporary file
and a rename), outside every plugin's grants. From PLAN section 12.4:

| Field | Value |
| ----- | ----- |
| `data_dir` | `data/channel/<key>/` |
| `read` | the resolved plugin binary, then the `sandbox.read` grants |
| `write`, `unix`, `min_abi` | the grants as configured |
| `network` | the grant; the config loader already applied the channel default (on) |
| `execute` | none: the backends always allow the command itself |
| `unsandboxed` | the instance's `unsandboxed` |
| `env` | `DOOZERS_PLUGIN_MAGIC` (the cookie) and `DOOZERS_PLUGIN_PROTOCOLS` (`1`) |

The binary's directory isn't granted: a binary installed in, say, a home directory would expose the
whole directory. The trampoline adds `DOOZERS_PLUGIN_DATA`, `HOME`, `TMPDIR`, `PATH`, and `LANG`.

## The process

`PluginProcess` owns the child, its stdin, its pid file, and the stderr task:

- stderr is read line by line (lines cut at 4 KiB), scrubbed, and logged with target
  `doozers_core::plugin_host::stderr` under the launch's span, so the target marks the line as the
  plugin's text. A line that starts with a timestamp and a level
  (`2026-10-29T16:04:17.522027Z  WARN doozers_core::x: text`) is logged at that level with the
  timestamp dropped, e.g.
  `WARN channel{name=irc}:launch: doozers_core::plugin_host::stderr: doozers_core::x: text`. Any
  other line is logged at `info`. The last 20 lines are kept for error messages (`stderr_tail`).
- `wait()` and `exit_status()`: when the plugin has exited, `SIGKILL` to the rest of its process
  group, then reap it. Children can outlive the plugin, and this is the only moment the group can be
  signalled safely after the plugin is gone: the exit is observed without reaping (`waitid` with
  `WNOWAIT`), so the unreaped plugin still holds its pid, which is the group id, and no other
  process or group can have it. Once reaped, the group id could be reused, so the host never signals
  the group again. `wait` wakes on `SIGCHLD` (checking every second as a safety net) and is
  cancel-safe.
- `close_stdin()`: the plugin sees end-of-file, which a Doozers plugin takes as the core being gone.
- `terminate(grace)`: `SIGTERM` to the process group, up to `grace` for the plugin to exit, then
  `kill()`.
- `kill()`: `SIGKILL` to the process group if the plugin is still unreaped, then waits for it (5 s
  at most, which kills the rest of the group as above) and removes the pid file.
- Dropping it while the plugin is unreaped sends `SIGKILL` to the group; dropping it always removes
  the pid file. A plugin seen to exit has already taken its group with it, so supervision can wait
  for a crash, drop the handle, and relaunch without leaving children behind.

A child that calls `setsid` itself leaves the group and escapes all of this; fully containing a
plugin's descendants needs more (a cgroup on Linux), as [Plugin sandbox](sandbox.md) notes.

## Pid files and orphans

`run/pids/channel/<key>.pid`, mode 0600, written right after the spawn: the pid and the resolved
binary path, one per line. A clean stop or a failed launch removes it.

If the core dies without stopping its plugins, each plugin sees stdin close and exits. For a plugin
that doesn't, the next launch of the instance first reads the pid file and kills the recorded
process (its group, if it leads one, else just it) only if both:

- the file recorded the binary about to be launched, and
- the process's executable is that binary: `/proc/<pid>/exe` on Linux (a binary replaced since,
  shown as `<path> (deleted)`, still counts), `proc_pidpath` on macOS.

So a pid reused by an unrelated program is never touched. The host then waits up to 5 s for the
orphan to go, so two copies never share the data directory, and removes the file either way.

The path includes the instance's kind, so a channel and a toolset with the same name have separate
pid files. A pid file an earlier release left in `run/pids/<instance>.pid` is never read, so a
plugin that outlived a core of that release isn't found.

## gRPC

`PluginConnection` is the one HTTP/2 connection, made with the one-shot connector from
[Plugin transport](plugin-transport.md) (no reconnect). `plugin()`, `channel()`, and `health()`
build clients with the 16 MiB limits; `transport()` is the intercepted channel for others.

`CallMetadata`, the interceptor on every client, adds `authorization: Bearer <token>` (marked
sensitive) and a W3C `traceparent`. PLAN section 13.4 asks for trace context in gRPC metadata, but
the core has no OpenTelemetry layer yet, so `tracing` spans have no trace ids to propagate. Until it
does, each call gets a fresh random trace id and parent id with the sampled flag off
(`00-<32 hex>-<16 hex>-00`), and the value is logged at debug level in the caller's span, which ties
the core's log of a call to anything the plugin logs for it. With OpenTelemetry, the interceptor
injects the current span's context instead; the SDK doesn't read the header yet.

## Handle

```rust
pub struct LaunchedPlugin {
    pub instance: InstanceName,
    pub component: String,
    pub binary: PathBuf,              // resolved
    pub sandboxed: bool,
    pub describe: DescribeResponse,   // checked
    pub identity_namespace: String,   // from Configure, checked
    pub connection: PluginConnection,
    pub process: PluginProcess,
    pub secrets: Arc<[Secret]>,       // the instance's secrets and the token, for `scrub`
    pub span: tracing::Span,          // launch
}
```

`LaunchedPlugin::stop(grace)` is the stop sequence of PLAN section 7.5: `Shutdown` and closing
stdin, up to `grace` (`STOP_GRACE`, 10 s: the SDK drains for up to 5 s) for the plugin to exit, then
`terminate(TERM_GRACE)` (5 s), which also kills what's left of the group and removes the pid file.

## Remote plugins

A `[channel.<instance>]` with `address` (PLAN section 7.6) is a plugin someone runs themselves; the
config loader already checked the URL (`http` or `https`, no credentials, plain `http` only to
loopback unless `insecure = true`) ([Configuration](config.md)). How the core authenticates isn't in
the file: see [Connection credentials](#connection-credentials). The SDK side is
`ChannelPlugin::serve_remote` ([Plugin SDK](plugin-sdk.md#remote-plugins)), which every shipped
plugin's `serve` subcommand calls ([Command line](plugin-sdk.md#command-line)).

`Launcher::connect_remote(&ChannelInstance, Option<Auth>)` (module `remote`), under a `launch` span
inside the supervisor's `channel{name=<name>}` span:

1. Credentials, the `Auth` it is given. `Auth::Bearer`: `authorization: Bearer <token>` (marked
   sensitive) on every call. `Auth::OAuth`: a token request first (`oauth::TokenClient`, below),
   whose access token is the bearer token. `None`: no `authorization` header.
2. TCP to the URL's host and port (80 or 443 by default; a domain's addresses in turn), with
   `TCP_NODELAY`, then for `https` a TLS handshake with `tokio-rustls`: the SDK's
   `tls::client_config()` (the bundled Mozilla roots, never the OS store;
   `Launcher:: remote_tls_roots` replaces them, for tests) with ALPN `h2`, and the URL's host as the
   server name, a domain or an IP address. `insecure` never turns certificate checks off. Both steps
   together get `REMOTE_CONNECT_TIMEOUT` (10 s).
3. The gRPC connection over that one stream, made like a launched plugin's (the same one-shot
   connector, 16 MiB limits, `CallMetadata`), with HTTP/2 keepalive pings every 30 s while idle, 20
   s to answer, so a dead peer or path closes the connection between health checks. The `:authority`
   is the URL's `host:port`; the `:scheme` is `http` even over TLS, because the TLS is the
   connector's, not tonic's.
4. `Describe`, `Configure`, and the namespace check, exactly as for a launched plugin.

The result is a
`RemotePlugin { instance, component, url, describe, identity_namespace, connection, secrets, span }`.
`secrets` is a `Secrets`, a shared, updatable list for scrubbing: the instance's secret values, the
bearer token or the OAuth client secret and the current access tokens (`keep_fresh` adds each
refreshed one, below); the `RemoteChannel` and the health check scrub with its current contents.

The stream hyper gets is a wrapper (`Tracked`) with two tokens:

- `closed`, cancelled when hyper drops the stream, which it does when the HTTP/2 connection ends,
  however it ends (the plugin exits, the network fails, a keepalive goes unanswered, the core
  disconnects). `RemotePlugin::closed()` resolves then.
- `disconnect`, cancelled when the `RemotePlugin` is dropped (a `DropGuard` it owns). From then on
  every read and write fails with `ConnectionAborted`, and a pending read is woken (the wrapper
  polls the token's cancellation future in `poll_read`), so hyper ends the connection at once.
  Dropping the `PluginConnection` alone wouldn't: the registered `RemoteChannel` (and its release
  task, and the session manager's event pump) hold clones, and tonic keeps the connection alive
  while any clone exists, so the old connection would go on carrying traffic (the pump would reopen
  `Events` on it) next to the new one.

There is no reconnect on the same `RemotePlugin`; supervision connects again, and calls through an
old `RemoteChannel` fail.

`RemotePlugin::stop(grace)` is all the stopping the core does: `Shutdown`, waiting up to `grace`
(`REMOTE_SHUTDOWN_TIMEOUT`, 5 s) for the answer, then dropping the `RemotePlugin`, which closes the
connection as above. The SDK takes `Shutdown` as the core disconnecting, ends that connection's
`Events` stream, and keeps serving its other connections. Dropping a `RemotePlugin` disconnects the
same way without `Shutdown`.

### One connection for each instance

Every channel instance of a remote plugin has its own supervisor, so its own `RemotePlugin`: its own
TCP (and TLS) connection, `Configure` with that instance's settings, event stream, `GetBlob` and
`PutBlob` calls, health checks, and `Secrets`. Nothing is shared between two instances of one plugin
except the address and the credentials of the plugin's page. The SDK builds a channel for each
connection ([Remote plugins](plugin-sdk.md#remote-plugins)), so an instance's backlog can't hold up
another's, and one can't fetch another's blobs. Closing an instance's connection (a settings change,
a restart, a loss) drops its channel in the plugin and leaves the others running.

The instance's state doesn't go with the connection. `Configure` carries the instance's key
(`doozers_store::Instance::key`, 128 random bits the store gives every instance when its row is
created and never changes, so a rename keeps it and a new instance of a removed one's name gets
another), and the plugin keeps the instance's spool, blobs, and data directory under it. The
connection that reconnects gets the instance's current settings in its `Configure` and finds the
state: the events the core hadn't acked are sent again, the inbox drops the ones it stored by event
id, and the outbox sends again what was cut off. A launched plugin isn't sent the key: its data
directory is the core's, `data/channel/<id>/`. If the plugin still holds an older connection of the
instance (a half-open one), it closes that one first, so the instance has one channel.

Removing the instance tells the plugin to forget. `InstanceManager::remove` calls
`InstanceHost::stop_removed`, and `ChannelHost` passes `forget` down through
`PluginHost::remove_channel` and `Supervision::remove` to `Launch::forget`. The `Connected` plugin
then sends `Shutdown` with `forget` set as it disconnects. This is best effort. An instance that
isn't connected when it is removed leaves its state to the plugin's sweep of directories nothing
used for 30 days, and so does a plugin that can't be reached. A stop for a settings change, a
rename, or a disabled instance never sets it.

`describe_channel_plugin`, which asks a plugin what it is before there is an instance, launches a
process for a launched plugin. For a remote plugin it opens a connection of its own and closes it.
It never calls `Configure`, so it doesn't disturb the connections that run instances.

**Isolation is the plugin's, not the core's.** One remote plugin server holds the settings of every
connected instance in its memory, secrets included. Only the plugin's code and whoever runs it keep
users apart, and the core can't check either. Plugins whose users don't trust each other should be
launched, so that each instance has a process, a data directory, and a sandbox.

### Connection credentials

The credentials of a remote channel, environment, or provider plugin are set on its page in the web
UI and kept by `doozers_core::plugins::Plugins`, which `Runtime` builds (`Runtime::plugins`) and the
host is given (`PluginHost::new(launcher, wiring, plugins)`). The settings (the auth method, and for
OAuth the token URL, client id, and scopes) are a `plugins` row
([Storage](storage.md#plugin-connections)) and the values are in the
[secret store](secret-store.md#plugin-credentials). `RemoteLaunch::launch` asks
`Plugins::connection(kind, name)` before each connection, so it always connects with what is stored
now:

- A method with its secrets: `Some(Auth::Bearer(token))`, `Some(Auth::OAuth(credentials))`, or
  `None` for "no authentication".
- No row, a method whose secret is missing or can't be opened, or a row that doesn't parse:
  `ConnectionError::NeedsCredentials`. The launch fails with `LaunchFailure::until_restart`. The
  supervisor doesn't connect, back off, or watch for a new binary: it stays in `Failed` with
  `needs connection credentials: ...; set them on the plugin's page in the web UI (Admin → Plugins)`
  as the last error, until a restart request. Nothing connects to the plugin meanwhile.
- The database or the secret store failing: `ConnectionError::Unavailable`, retried with backoff.

`Plugins::set` stores a change (validating it first, so a bad value changes nothing; secrets first,
then the row, then the secrets the new method doesn't use are deleted) and calls `restart` on the
plugin host, which `serve` gives it with `Plugins::reconnect_through` (a weak reference: the host
holds the `Plugins`). The supervisor stops the plugin's connection, and connects again with the new
credentials without a backoff, so a plugin that was `Failed` for lack of them, or backing off
because the old ones were refused, connects at once. Work that was in flight on the old connection
fails with it, as for any restart. Setting the same credentials again also reconnects.

### OAuth client credentials

`oauth::TokenClient` (RFC 6749 section 4.4) posts `grant_type=client_credentials` (and `scope`, the
scopes joined by spaces, if any) as a form to `token_url`, authenticated with HTTP Basic, the client
id and secret each form-encoded first (section 2.3.1), over `net::tls_client_builder()` (bundled
roots, no redirects) with a 30 s timeout. The answer, at most 64 KiB, must be a JSON object with
`access_token` (visible ASCII, so it fits a header), `token_type` `Bearer` (any case) if present,
and `expires_in` in seconds if present (a number, or digits in a string as some servers send). A
non-2xx answer becomes `the token endpoint answered <status>: <error> (<error_description>)`, its
text without control characters and scrubbed of the client secret.

`oauth::keep_fresh` refreshes the token for as long as the connection lasts: `refresh_delay` after
each token (60 s before it expires, or halfway through its life if that's shorter, at least 1 s),
retrying failures after 1 s doubling to 60 s while calls go on with the old token. The interceptor
reads the current header through a shared `RwLock`. Each new token is added to the plugin's
`Secrets`, which keep the current and the previous token (an older one has been out of use for a
whole refresh period). A token without `expires_in` is kept until the connection ends. If the old
token expires before a refresh succeeds, calls fail with `UNAUTHENTICATED`, the next health check
fails, and supervision reconnects, which requests a new token first.

### Supervision of remote plugins

`PluginHost::start_channel` supervises remote instances like launched ones, through a `RemoteLaunch`
whose `launch` is `connect_remote` followed by `ChannelWiring::attach_remote`, so each connection
registers its new `RemoteChannel` and attaches it to the session manager. The differences:

- No binary: no identity to watch, no `Describe` cache, `PluginStatus::binary` stays `None` (the
  admin service shows the address as the location), and `Running { pid: None }`.
- Every failure is retried with backoff (1 s doubling to 5 min), whatever `is_retryable` says: the
  core can't see the plugin being started, upgraded, or restarted with another config, so it never
  waits in `Failed`. While it's down, the instance has no channel registered (or a stale one that
  fails every call), and `doozers status` shows `backing off` with the last error. The one exception
  is a plugin with no [connection credentials](#connection-credentials): it waits in `Failed` for
  them, and setting them restarts it.
- A crash is the connection closing (`the plugin disconnected`); a failed health check stops
  (disconnects) and reconnects the same way.
- Stopping, at shutdown or for a restart request, is `RemotePlugin::stop`.

## RemoteChannel

`RemoteChannel::new(&LaunchedPlugin, BlobStore, max_blob)` (or `from_remote(&RemotePlugin, ...)`)
implements `doozers_types::Channel` over the plugin's `ChannelService` (PLAN sections 4.3, 8.3,
8.5). One is built per launch or connection. Conversions are `doozers_plugin_sdk::convert`, the
SDK's own rules, so the two sides can't disagree (`doozers-core` depends on `doozers-plugin-sdk`
with only its `tls` feature); they move fields rather than clone.

- `info()`: the identity namespace from `Configure`, `output` and `can_initiate` from the `Describe`
  capabilities.
- `events()` opens `Events`. Its request half carries the acks: `ack(id)` sends `EventAck` on the
  newest stream, which the session manager calls only after storing the event (see
  [Sessions](sessions.md)). Status events pass through as `ChannelEvent::Status`, which the session
  manager records for `doozers status`.
- An event that fails conversion, including one with an unknown variant (a newer protocol's `oneof`
  decodes as none), is logged, acked by its `event_id`, and skipped (PLAN section 7.8), and its
  attachments are released unfetched. A response with no event at all has no id to ack and is
  skipped. Plugin text in logs and errors is scrubbed with the instance's secrets and the token.
- A failed `Events` stream (the plugin died, a transient attachment failure) ends the stream after
  one error; the session manager reopens it with backoff and the plugin resends what wasn't acked.
- `send` uploads each attachment with `PutBlob` (the header carries the core's id, the content's
  SHA-256, so the plugin can check the bytes; chunks of at most 1 MiB, read through the blob store's
  hash-checking reader) and then calls `Send` with the returned handles. The handles are the
  plugin's until that `Send` ends; the core doesn't release them. Errors keep their meaning:
  `UNAVAILABLE` is `Error::Unavailable` (the outbox retries it), and so are `CANCELLED`, `UNKNOWN`,
  and `DEADLINE_EXCEEDED`, which a call gets when the plugin dies or drains for a restart mid-call.
  `UNKNOWN` is also what the SDK sends for a plugin's own generic errors (`Error::Other`, via
  `status_from_error`), so those reach the core as `Unavailable` and are retried too.
  `INVALID_ARGUMENT` is `InvalidRequest`, `NOT_FOUND` is `NotFound`, anything else `Other`. An
  attachment missing from the blob store fails before anything is sent.

### Inbound attachments

The attachments are taken out of a message event before conversion, so a plugin may use any handle.
The core never trusts a handle as a claim about the content, not even one that looks like a SHA-256:
each attachment is fetched with `GetBlob` and streamed into the blob store, which hashes it, so the
stored `MediaRef` names what actually arrived. The media type and name come from the event's
`BlobRef` (the header's media type if the event's is empty); the size is what arrived.

Limits (PLAN section 8.3), checked before and during the transfer:

- The event's `size` over the instance's `max_blob`: refused without calling `GetBlob`.
- The header's `size` over `max_blob`: refused before reading data; dropping the stream cancels the
  transfer.
- More data than the header's `size`, a stream that ends short of it, no header first, a second
  header, or a chunk over 1 MiB: refused at that chunk, and nothing is stored (the store's temp file
  is deleted).

A refused attachment (those, or `GetBlob` answering `NOT_FOUND`, `INVALID_ARGUMENT`,
`FAILED_PRECONDITION`, `OUT_OF_RANGE`, `PERMISSION_DENIED`, or `UNIMPLEMENTED`, all of which a retry
would get again) is left out, logged with the details, and the message goes on with a note appended
to its text (after a blank line), so the agent can tell the sender. The note is
`[attachment "<name>" (<media type>, <size> bytes) not received: <reason>]`, the reason one of
`it is larger than this channel's limit of <max_blob> bytes`, `the channel sent it incorrectly`,
`the channel no longer has it`, or `the channel couldn't send it`.

Any other failure (the connection, another status, no answer to the `GetBlob` call or no chunk for
30 s (`BLOB_CHUNK_TIMEOUT`), the blob store) may pass: the stream yields an error, the event stays
unacked, and it comes again on the reopened stream.

An event's handles are released with `ReleaseBlob` right after the core has stored the event and
acked it, as PLAN section 8.3 orders (a background task per `RemoteChannel` sends them in order,
batching what is queued; failures are only logged). The SDK stores identical bytes once, so two
pending events can share a handle; it keeps a blob as long as an unacked event refers to it, so
releasing at the first ack doesn't take the blob from the second, however long the second waits. The
SDK also deletes a blob itself when the last event using it is acked, and sweeps blobs no unacked
event refers to at startup, so a release lost to a crash or a restart leaks nothing (see
[Plugin SDK](plugin-sdk.md#blobs)).

## Provider plugins

`[provider.<plugin>]` plugins (PLAN sections 4.1 and 8.4) use the same launch, remote connection,
supervision, and `Describe` cache, through `KindSpec` `PROVIDER`: `Describe` must report
`PLUGIN_KIND_PROVIDER` with provider capabilities, `Configure` returns no identity namespace, and
the health check is of `doozers.provider.v1.ProviderService`. Their instances are in the database
([Instances](instances.md)). `PluginHost` keeps a `Supervision` of its own for them, keyed by
instance id, which logs under `provider{name=<label>}`.

A `PluginInstance` has a `label`: what its logs and the plugin call it, and what `Configure` sends
as `instance`. For a channel or an environment it is the name. For a provider instance it is
`<plugin>/<instance>`, and `<plugin>/<user>/<instance>` for a user's instance (epic decision 10),
because a global instance and a user's can share a name. The name (`PluginStatus::instance`) of a
user's instance, of any kind, is `<owner>:<name>`, which no global instance has, so the admin's list
shows it as a user's, and its restart button restarts it. A user's instance is also marked owned
(`PluginInstance::owned`): `restart(kind, name)` and `status(name)` with a name that has no owner
look at the global instances only. A request to restart the provider `home` restarts the global
instance called `home`, and not a user's, which is `alice:home`.

`PluginHost::start_provider(id, instance_key, label, table, settings, limits)` supervises the
instance under its id, replacing one that is supervised already: the old plugin stops first, and the
new one launches in the same data directory with the new settings. `settings` is the
`ProviderSettings` the registry keeps with the provider: the instance's name, owner, and id, and its
configuration with the secrets in place, which is what `Configure` carries.
`remove_provider(id, forget)` and `provider_status(id)` are the channel calls' counterparts, and
`forget_provider(id, instance_key, label, table, settings)` is `forget_channel`'s: it tells a remote
plugin to forget an instance that wasn't supervised when it was removed.
`describe_provider_plugin(table)` asks the plugin what its settings are, as
`describe_channel_plugin` does, and `last_described_provider_plugin(plugin)` gives the last answer.

`ProviderAttach` builds a `RemoteProvider` from each launch or connection and registers it with
`Registry::register_provider_settings`, which replaces the earlier one. When the plugin ends
(`Launch::ended`), it withdraws the provider with the reason `its plugin isn't running`
(`set_provider_disabled`, or `set_user_provider_disabled` for a user's instance), so a turn on the
model fails with that reason instead of calling a closed connection. Registering again clears it.

### RemoteProvider

`RemoteProvider` implements `doozers_types::Provider` over the plugin's `ProviderService`, with the
SDK's conversions (`doozers_plugin_sdk::convert::provider`).

- `list_models()` calls `ListModels` (30 s, `LIST_MODELS_TIMEOUT`) and converts each model; a model
  with no id is `InvalidRequest`.
- `complete(request)` takes one of the instance's permits (`ProviderLimits::concurrency`, default
  16), uploads the blobs the request names (`request_media`), each once, with `PutBlob` (the same
  upload as for a channel's attachments, so the header carries the core's id), replaces the ids with
  the plugin's handles (`replace_media`), and calls `Complete`. The handles are valid until the call
  ends, so the core doesn't release them. A blob that isn't in the blob store fails the call before
  anything is sent.
- The permit is held until the response stream is dropped, and the whole completion has one deadline
  (`ProviderLimits::deadline`, default 10 minutes), counted from the call: the wait for a permit,
  the uploads, the call, and every read of the stream. A completion that runs out of time ends as
  `Error::Unavailable`, and dropping the stream cancels the call.
- Errors map as for a channel (`upload::rpc_error`), scrubbed of the instance's secrets:
  `UNAVAILABLE` (a provider that is rate limited or overloaded) and `CANCELLED`, `UNKNOWN`, and
  `DEADLINE_EXCEEDED` (a plugin that restarts or dies mid-call) are retryable, `INVALID_ARGUMENT` is
  `InvalidRequest`, and anything else, which includes the `INTERNAL` that the SDK sends for a
  provider's own `Error::Other` such as a refused key, is `Other`. An event that doesn't convert
  ends the stream with an error.

The agent loop takes the first model of an agent and has no fallback to the next (PLAN section
6.10), so a retryable error ends the turn with the provider's message. The classification is what a
fallback will use.

## Supervision

`plugin_host::supervisor` runs one task per plugin channel (PLAN section 7.5), under a
`channel{name=<name>}` span (each launch adds its own `launch` span inside it). A launch is
`Launcher::launch_channel` followed by `ChannelWiring::attach` (below), so every launch, the first
and each relaunch, registers its new `RemoteChannel` and attaches it to the session manager,
replacing the old one and its event pump. Remote plugins differ as described under
[Supervision of remote plugins](#supervision-of-remote-plugins).

Every log line the supervisor, a launch, the plugin's own stderr, and a `RemoteChannel` call write
for an instance is under that span, so it reads `channel{name=<name>}`, and the name is the
instance's current name. The session manager's lines about an instance carry the field
`instance=<name>`. `every_log_line_of_an_instance_is_tagged_with_its_channel` captures the
supervisor's output through a subscriber and checks it.

While the plugin runs, the task waits for the first of:

- Shutdown (`stop_all`): `LaunchedPlugin::stop(STOP_GRACE)`: `Shutdown` with a deadline, then
  `SIGTERM`, then `SIGKILL` to the process group.
- A restart request (`PluginControl::restart` for a channel, for the admin service's
  `RestartPlugin`): the plugin is stopped the same way and launched again at once, with the backoff
  reset.
- The process exiting (`PluginProcess::wait`, which kills the rest of its group before reaping).
- A failed health check: every `HEALTH_INTERVAL` (30 s) a `grpc.health.v1` `Check` of
  `doozers.channel.v1.ChannelService`, which must answer `SERVING` within `HEALTH_TIMEOUT` (10 s).
  One failure stops the plugin and counts as a crash.

After a crash or a failed check, the task relaunches after a delay from `FIRST_BACKOFF` (1 s),
doubling up to `MAX_BACKOFF` (5 min); the delay starts over at 1 s if the plugin ran for at least
`HEALTHY_RESET` (10 min). A failed launch is retried the same way if `LaunchError::is_retryable`.
One that isn't (the sandbox trampoline's 125 or macOS `sandbox-exec`'s 71, no shared protocol (76),
a `Describe` mismatch, a rejected config, a bad namespace, no binary, no sandbox on this host) is
logged as `cannot launch the plugin; not retrying until its binary changes`, and the task looks at
the binary (the file `Launcher::find_binary` resolves, the same lookup as the launch) every
`BINARY_RECHECK` (1 min) and relaunches once its identity, the path, size, and modification time
(`Program`, never a hash of the contents, which takes seconds for a large binary), differs from the
failed launch's (a binary appearing or disappearing counts), or on a restart request. A plugin that
exits after a successful launch is always retried: the trampoline's codes only mean something before
the handshake. Shutdown interrupts any wait at once.

### Supervision by key

`Supervision` keeps one entry per **key**: what names the instance's files (`data/channel/<key>/`,
`run/pids/channel/<key>.pid`, `run/sandbox/channel/<key>.json`, and its `Describe` cache entry), and
what a plugin's instances are told apart by. The key is the instance's id for a channel kept in the
database, so a rename moves nothing, and the instance's name for one that isn't. Every entry has its
own task, status, restart backoff, and stop token, so one instance failing, backing off, or being
replaced doesn't touch the others.

- `PluginHost::start_channel(id, plugin, instance, limits)` supervises the instance under its id. An
  instance supervised already is replaced. The host first stops the session manager consuming the
  old instance's events (`Sessions::detach_channel`, which returns after the event being handled),
  so no event is left stored and unacked. The old supervisor then stops its plugin, and only after
  that the new one launches, since the two share a data directory and a pid file. The call returns
  once the new supervisor has started: the launch is the supervisor's, and shows in
  `channel_status(id)`.
- `start_channel` also takes an optional hook, `described`, which `ChannelAttach` awaits with the
  plugin's `Describe` each time the instance comes up and is registered, before the supervisor's
  first launch attempt counts as done (so `started()` waits for it). It is how an instance that
  awaits the import of its settings (see
  [Importing the channel tables](instances.md#importing-the-channel-tables)) runs on the table of
  `doozers.toml`, as supervised as any instance, whether or not its plugin can be asked, and gets
  its settings imported once its plugin has answered. An import that can't be done is logged by the
  hook and doesn't fail the launch.
- `remove_channel(id)` detaches the instance, stops its supervisor and plugin, waits until they have
  gone, and unregisters the channel. The data directory stays, for `InstanceHost::removed`.
- `restart_channel(id)` relaunches it now, with the backoff reset.
- `started()` waits for the first launch attempt of each instance started since the last call.
- A plugin is `plugin`, the name of its `[channel.<plugin>]` table: its location, sandbox, and (for
  a remote plugin) its connection credentials. Instances of it are named differently.

A change that reconnects needs nothing more of the core. Events the old plugin sent and the core
hadn't acked are sent again by the new one, and the inbox drops the ones it had stored by event id.
Sends the old plugin was making fail as unavailable, and the outbox sends them again.

`ChannelLimits` (`max_blob`, `send_deadline`, `send_concurrency`) is per `RemoteChannel`: a `Send`
(attachment uploads included) that doesn't end within the deadline fails as unavailable, like one
cut off by a restart, and the permits of a semaphore cap the sends in flight, so one slow instance
doesn't use up another's. The `deadline` and `concurrency` keys of the `[channel.<plugin>]` table
cap them.

### Status

`PluginHost::statuses()` and `status(instance)` return `PluginStatus`, for `doozers status` and the
admin service:

```rust
pub struct PluginStatus {
    pub kind: Kind,
    pub instance: InstanceName,
    pub component: String,
    pub binary: Option<PathBuf>,          // found at the last lookup, links resolved
    pub state: PluginState,               // Starting | Running { pid: Option<u32>, since } |
                                          // BackingOff { until } | Failed | Stopped
    pub restarts: u32,                    // relaunches since the core started
    pub last_error: Option<String>,       // last launch failure, crash, or failed check; kept
    pub describe: Option<DescribeInfo>,   // version, requested_grants, instance_fields
    pub describe_cached: bool,            // describe came from the cache
}
```

Messages in `last_error` are safe to show: `LaunchError` messages and health-check statuses are
scrubbed of the instance's secrets and the token. The channel's own status (`Connected`,
`NeedsAuth`, ...) is recorded by the session manager (`Sessions::channel_status`).

`PluginHost` implements `admin::PluginControl` for the [Admin service](admin.md): `plugins()`
returns the statuses as `PluginRuntime`s (the state as is; the version and `requested_grants`, field
for field as `SandboxGrants`, from `describe`), and `restart(kind, instance)` restarts the
supervised global channel, environment, or provider called `instance` (`false` for any other kind).
A user's provider instance with the same name isn't restarted by it (`Launch::owned`); the instance
manager restarts those by id. `restart_plugin(kind, plugin)` restarts an environment too, but leaves
a channel plugin's or provider plugin's instances to their instance managers, which validate each
one again and so also try the ones that never started (`PluginRestarts`). `serve` shares one
`Arc<PluginHost>` between the two.

### The Describe cache

`DescribeCache` (PLAN section 7.9) keeps what each instance's binary reported in `Describe`, as
`DescribeInfo`, in `<root>/cache/describe/channel/<key>.json` (mode 0600, written atomically): the
binary's identity (`program`: its path, its size, and its modification time as seconds and
nanoseconds since the Unix epoch, which `Launch::binary` and `Stamp` share as `Program`; never a
hash of the contents, since hashing a binary of 150 MB takes seconds), the instance's config hash
(`ChannelInstance::config_hash`, taken from its settings without the secrets), and the answer with
its version, requested grants, and declared instance fields (`None` for a plugin that doesn't
declare them, which is also how an entry written before the fields existed reads). Each launch
rewrites it. Before each launch, and at each binary check, supervision looks up the entry for the
binary and config at hand and shows it in `PluginStatus::describe` (with `describe_cached`) until
the plugin is up, so `doozers status` can show the requested grants of a plugin that is failing or
backing off. The lookup can't know the version before a launch, so it matches the binary and the
config and returns the version recorded with them. A damaged file is a miss, and so is one written
when the key was a SHA-256 of the binary (it has no `program`). A rebuilt or replaced binary is a
miss through its size or modification time. The cache keeps one directory per kind, so instances of
different kinds with one name never share a file.

A plugin has an entry of its own too, `plugin-<name>.json`, which holds what the plugin reported
when it was last asked what it is without an instance (`DescribeCache::store_plugin`): for the
program that its fingerprint (a `Stamp`: the same path, size, and modification time) names or, for a
remote plugin, the address (`{"type": "remote", "address": ...}` on disk). The settings a plugin
declares belong to the plugin, so `PluginHost::describe_channel_plugin` answers from it without
starting anything while the program is unchanged, and `last_plugin` gives the last answer for a
program that can't be asked now. When it does ask, the plugin is started with `Describe` only, no
`Configure` (a `PluginInstance` with `probe` set, under the key `probe-<name>`, whose files are
deleted after), or, for a remote plugin, connected to and disconnected from without a `Shutdown`. A
plugin that has answered `Describe` in an instance's launch has been asked already, so the
`described` hook of `start_channel` records the answer with `PluginHost::record_channel_plugin`,
which stores it as `store_plugin` would, and asking again starts nothing.

## Startup and shutdown

`PluginHost::new(launcher, ChannelWiring { registry, sessions, blobs }, plugins)`, and then
`Runtime::start_channels(plugins)` (which imports the channel tables and starts the instance
manager, which calls `start_channel` for each stored instance) after the sessions start, and
`start_environments(&config)`. `started()` returns once each has had its first launch attempt,
before `doozers started` (see [The `doozers` binary](daemon.md)). Each launched plugin is wired at
once by `ChannelWiring::attach(&plugin, limits)` (a remote one by `attach_remote`): its
`RemoteChannel` is registered with `Registry::register_channel` (so replies and `Registry::pending`
see it) and attached with `Sessions::attach_channel(instance, component, channel)` (so its events
flow). A shutdown signal during startup stops waiting for the first attempts. At shutdown, after the
sessions have stopped, `stop_all()` stops every supervisor, which stops its plugin (or abandons its
launch in progress, killing its process group), and waits for them; nothing is relaunched
afterwards. A plugin that crashed stays registered (its `RemoteChannel` fails every call) until its
relaunch replaces it.

The instances of provider plugins start later than channels. The runtime starts the provider manager
before the plugin host exists, so it leaves them out, and `serve` binds the host
(`ProviderHost::bind_plugins`) once `start_channels` is done and then calls
`InstanceManager::start_deferred`, which starts each of them through `start_provider`
([Providers](providers.md#provider-plugins)). `started()` then waits for their first attempts too.

## Environment plugins

`[environment.<instance>]` plugins (PLAN section 8.8) use the same launch, remote connection,
supervision, and `Describe` cache, through `KindSpec` `ENVIRONMENT`: `Describe` must report
`PLUGIN_KIND_ENVIRONMENT` with environment capabilities, `Configure` returns no identity namespace,
and the health check is of `doozers.environment.v1.EnvironmentService`. `PluginHost` keeps one
`Supervision` per kind (the supervisor logs under `environment{name=<name>}`), and `restart` takes
the kind.

`EnvironmentAttach` wraps the plugin in a `RemoteEnvironment`, which implements
`doozers_types::Environment` with the SDK's conversions. It calls `Info` (10 s) after each
successful `Configure` and then
`Registry::register_environment(instance, client, info, capabilities)`, where `capabilities` are
what the plugin's `Describe` reported (`EnvironmentCapabilities`, with `ssh_relay`). A failed `Info`
fails the launch, retried if the error is `Unavailable`. When a plugin ends (shutdown, restart,
crash, or a failed check), supervision calls `Launch::ended`, which calls
`Registry::unregister_environment`, so an environment is reachable only while its plugin is.
Dropping the stream `exec` returns drops the gRPC call, which cancels it. `relay` sends `open` first
and then the replies, scrubs failures of the instance's secrets like the other calls, and ends its
stream when the plugin ends the call. `scan_host_key` calls `ScanHostKey` and scrubs its failures
the same way. The relay's known-hosts lookups and the scans they cause are answered by
`ssh::known_hosts` ([SSH](ssh.md#known-hosts)). Dropping that stream also ends the messages it
sends, because the call's request half would otherwise keep the call alive.

The capabilities are kept with the schema: they stay while the plugin is down and a new connection
replaces them.

The registry exposes `environment(name)` and `environments()` as `EnvironmentEntry` (name,
description, `stop_after`, `delete_after`, `options_schema`, `capabilities`, `connections`,
`client`, `reachable()`), and `environment_changes()`, a `watch` that counts registrations and
withdrawals.

## Tests

- Unit tests: the spec built from grants, exit classification, `Describe` checks, retryability, pid
  file parsing, executable lookup, `traceparent` and the shared `authorization` header, a remote
  plugin's dial target (authority, default ports, TLS server names, IPv6), its stream wrapper (a
  disconnect wakes a pending read and fails it and every write with `ConnectionAborted`; dropping it
  reports the connection closed), `Secrets::replace`, and the process (fd 3, token, own group, stdin
  end-of-file, group kill on `terminate`, on drop, and when the plugin exits by itself, `SIGTERM`
  ignored, stderr tail).
- `plugin_host/oauth/tests.rs`: the token client against a fake token endpoint on `127.0.0.1` (Basic
  auth with form-encoded id and secret, the form body with and without scopes, error answers, an
  oversized answer, no endpoint), response parsing, `refresh_delay`, and `keep_fresh` replacing the
  header after each refresh (and adding each token to the scrubbed secrets, the oldest dropped),
  keeping the old token through a failed refresh, and stopping when dropped.
- `plugins/tests.rs`: the credentials against a temporary database and secret store: the import of a
  bearer token and of OAuth client credentials (and of a table with no `auth`, only on an install
  that ran before), a plugin with no credentials saying why, an `auth` left in `doozers.toml` after
  the import being ignored and listed (even one that can't be resolved), a failing import changing
  nothing, a change storing the secret and asking the host to reconnect, a blank secret keeping the
  stored one, a method that doesn't use a secret deleting it, values that aren't valid changing
  nothing, and plugins that aren't remote refusing credentials.
- `plugin_host/remote_channel/tests.rs`: `RemoteChannel` against a fake plugin served in-process
  over a socket pair, for what the SDK can't produce: unknown and invalid events acked and skipped,
  attachments hashed whatever the handle claims and each event's handles released right after its
  ack (also when two events share a handle), `max_blob` on the event's and the header's size, lying
  and malformed transfers refused and nothing stored, `NOT_FOUND` notes, a transient `GetBlob`
  failure leaving the event unacked, `PutBlob` before `Send`, and `Send` errors mapped and scrubbed.
- `plugin_host/remote_provider/tests.rs`: `RemoteProvider` against a fake plugin served in-process
  over a socket pair: the model list and a model with no id, a completion's events in order, media
  uploaded once however often a request uses it and sent as the plugin's handles, media missing from
  the blob store failing before the call, `UNAVAILABLE` retryable and scrubbed of the secret, the
  plugin's own failures and `INVALID_ARGUMENT` not retryable, a stream failing part way, an event
  that breaks the protocol, one deadline over the whole completion (the call and the stream), and
  completions beyond the limit waiting for a stream to be dropped.
- `plugins/doozers-provider-echo/tests/plugin.rs`: a launched echo provider plugin supervised by the
  host and used through the provider it registers: the settings it declares, asked without an
  instance (and nothing left behind), the model list, a streamed echo (two deltas, the complete
  block, usage, `Stop`), a tool use whose input streams and whose result comes back in the next
  request, a media blob uploaded and read by the plugin and deleted by the SDK when the call ends,
  `UNAVAILABLE` retryable, a refused key not retried, and neither showing the instance's secret, a
  failure after the stream began, a dropped completion cancelled in the plugin, settings the plugin
  refuses failing the launch with the reason, a killed plugin withdrawn with a reason and served
  again after its relaunch, and restart and removal. `tests/remote.rs`: the same plugin as a remote
  plugin, its state under the instance's key and deleted when the instance is removed for good, and
  two instances (a global one and a user's of one name) on one plugin server, each with its own
  connection, key, and settings. `tests/instances.rs`: the same plugins through the instance manager
  and a real agent loop turn, launched and remote, on a global instance and a user's own (`my:`),
  covering a streamed reply, a tool call and its result, an attachment, a refused key, the access
  list through edits and restarts, and instances stored before a start that come up after
  `bind_plugins`.
- `plugin_host/settings_tests.rs`: the check of an instance's config against the declared fields,
  against a fake plugin served in-process over a socket pair: settings that fit reach `Configure`
  with secrets resolved; a missing required field, a value of the wrong type, and an unknown key are
  refused before `Configure`, and a refusal never contains a secret; sizes (a whole number of bytes
  or text) and durations; blank settings left out of `Configure`; a plugin that declares nothing
  isn't checked, and a list without the announcement is; an empty list means no settings; a field of
  an unknown type is unchecked but still required; a malformed declaration is refused.
- `plugin_host/supervisor/tests.rs`: supervision against fake launches in paused Tokio time: backoff
  1 s doubling to 5 min after crashes and failed launches, the reset after 10 minutes up (and none
  after 9), health checks every 30 s and a failed one stopping and relaunching the plugin, a failure
  that won't pass waiting until the binary's identity changes (its size, its modification time, or
  its appearing or disappearing), a plugin waiting for its credentials launched only by a restart
  request, restart requests, shutdown of a running plugin and during a backoff, and the `Describe`
  cache shown while the plugin is down (only for the binary it came from), instances under different
  keys with their own status and backoff, a replaced instance launching only after the old plugin
  has stopped, a removed one stopped and forgotten, and every log line of an instance carrying
  `channel{name=<name>}`. `describe_cache.rs` unit tests: matching on binary (path, size, and
  modification time) and config, the on-disk form of the program, a file written with a SHA-256 of
  the binary being a miss, rewriting, mode 0600, a damaged file, a plugin's own entry, and a remote
  plugin's address.
- `plugins/doozers-channel-echo/tests/instances.rs`: channel instances in a running core with the
  echo plugin: added, changed (a new process), renamed, and removed while running, with the files
  keyed by id and deleted with the instance; one instance backing off while another keeps answering;
  a change of settings with three messages sent before and three after, none lost and none repeated;
  the web channel locked; and the import, with the files moved from the name to the id and the
  secret in the secret store.
- `crates/doozers-core/tests/plugin_host.rs`: shell scripts as plugins (and as a fake trampoline):
  handshake timeout, malformed line, unoffered protocol, exit 76, an early exit with scrubbed stderr
  under the instance span and exactly the scrubbed environment, a trampoline exiting 125 (and the
  spec file it got), the host check refusing sandboxed instances, a missing binary, a group kill
  after a failed `Describe`, and orphan cleanup that spares an unrelated process.
- `plugins/doozers-channel-echo/tests/host.rs`: the echo plugin end to end, unsandboxed: `Describe`,
  `Configure` with a resolved secret, the data directory and pid file, health over the connection,
  `stop`, the fields the plugin declares, an unknown config key refused before `Configure`, a
  rejected config (scrubbed), a binary installed under another name, and stdin end-of-file.
- `plugins/doozers-channel-echo/tests/remote_channel.rs`: the echo plugin as a channel of a running
  core (runtime, sessions with a recording turn runner, `PluginHost`): an injected message becomes a
  turn, is acked (the SDK's spool empties), and the reply reaches `Send`; a status event is
  recorded; attachments both ways (two events sharing bytes, released afterwards; `PutBlob` read
  back by the plugin); an attachment over `max_blob` left out with a note; registration clears
  `pending()`, and `stop_all` stops everything.
- `plugins/doozers-channel-echo/tests/supervision.rs`: a plugin killed with `SIGKILL` is relaunched
  and its new channel carries messages both ways; a restart request does the same; a plugin exiting
  76 is `Failed` until a restart request finds a working binary; the `Describe` cache is written and
  shown (`describe_cached`) when the same binary and config then fail to start; the admin service
  (over `run/admin.sock`) shows the running plugin's state, pid, version, binary, and requested
  grants, and `RestartPlugin` relaunches it.
- `plugins/doozers-channel-echo/tests/host_sandbox.rs`: the echo plugin through the trampoline (the
  test binary acting as `doozers sandbox-exec`, since Cargo gives that package no path to
  `doozers`): a working sandboxed launch where the host can sandbox (macOS, Linux with Landlock); on
  a Linux kernel without Landlock, a clean non-retryable failure with the trampoline's message.
- `crates/doozers/tests/serve.rs`: `doozers serve` with plugins that fail to launch (one through the
  real trampoline, refused by `min_abi = 1000` on Linux and by its missing `/bin/sh` grant on macOS)
  keeps running, logs the retryable one's backoff and the other as waiting for a new binary, and
  stops cleanly; a shutdown signal while a plugin launches exits at once and kills the plugin.
- `plugins/doozers-channel-echo/tests/remote.rs`: the echo binary as a remote plugin on `127.0.0.1`
  (`serve --listen`) of a running core, its credentials imported from `doozers.toml`: a bearer
  token, messages both ways, `Running` without a pid or binary; stopping the core leaves the plugin
  running and ends the connection's channel and data directory, and the next core configures a
  channel again and gets the message that waited in the instance's own files for it; a wrong token
  backing off with `UNAUTHENTICATED`; an unreachable address backing off until the plugin comes up,
  a killed plugin reported as `the plugin disconnected` and reconnected once it's back; OAuth client
  credentials from a fake token endpoint (and a refused request backing off, scrubbed); TLS with a
  test certificate authority, refused with the bundled roots and accepted with `remote_tls_roots`;
  after a restart request, calls through the first connection's `RemoteChannel` (still referenced)
  fail and nothing reaches the plugin through it, while the new connection carries messages. A
  plugin added after the first start has no credentials: it stays `Failed` and unconnected with its
  `auth` ignored (and listed), setting them connects it at once, and changing them to a wrong token
  and back reconnects it each time without waiting for the backoff. A message that arrives while no
  core is connected is delivered once the next core connects, from the instance's own state in the
  plugin. Several instances of one remote plugin, with different settings (the echo plugin's
  `unavailable`), run on one server, a connection and a channel each, each with a state directory
  under its own key: each answers with its own settings and its own messages, asking about the
  plugin for another table of it (the `Describe` probe) leaves them running, a third instance takes
  a third connection, removing one deletes its state in the plugin and leaves the others working,
  and restarting one connects and configures it again, to the state it had.
- `settings_tests.rs` and `supervisor/tests.rs` check that a remote instance's `Configure` carries
  its key and a launched one's doesn't, and that only an instance removed for good is told to
  forget.

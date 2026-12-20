# Admin service

`doozers_core::admin` serves `doozers.admin.v1.AdminService` (PLAN section 8.7,
[gRPC Protocols](protocols.md)) on the admin socket. The `doozers` CLI is its client over the
socket; the web admin pages are another, calling the same `Arc<AdminService>` in-process behind the
web login ([Web Channel](web-channel.md#admin-pages)).

## One core per data root

`doozers serve` takes `InstanceLock::acquire` right after creating the data root's layout, before it
loads the configuration: an exclusive, non-blocking `flock` on `run/doozers.lock` (mode 0600), into
which it then writes its pid. A second `doozers serve` on the same data root fails at once with
`doozers is already running with the data root <root> as pid <pid> ...` and touches nothing beyond
creating the layout: not the database, not the plugins' pid files, not the socket.

The kernel drops the lock when the process exits, however it exits, so a crash never leaves a stale
lock behind. The descriptor is close-on-exec, so plugins don't inherit it. The lock is what makes a
leftover `admin.sock` safe to delete: whoever holds it is the only core that could be listening.

## Socket and token

`AdminListener::bind(&root, &lock)` runs after the HTTP listener is bound and before the sessions
start (it can fail; nothing after the sessions may):

1. `DataRoot::check_socket_dir` (the `$TMPDIR` fallback must be a private directory of ours).
2. A fresh token, 32 bytes from the OS random number generator as 64 hex digits, written to
   `run/admin.token` through a temporary file (mode 0600) and a rename, so a client never reads a
   partial token. Every start replaces it.
3. Remove `admin.sock` if it exists (a crash left it), bind it, and set its mode to 0600. Its
   directory is 0700 already; the mode is a second layer.

`AdminListener::serve(service, shutdown)` serves until the shutdown token is cancelled, waits up to
`DRAIN_TIMEOUT` (5 s) for open calls, then removes the socket and the token file. `serve` awaits it
after stopping the plugins and releases the lock last.

Every call goes through an interceptor that compares the `authorization` metadata with
`Bearer <token>` in constant time; anything else is `UNAUTHENTICATED` ("missing or invalid admin
token"). File modes don't separate the core from its plugins, which run as the same user; the token
is outside every plugin's grants (config validation rejects grants overlapping the data root). Both
directions use 16 MiB message limits.

`admin::connect(&root)` is the client side: `check_socket_dir`, connect to the socket, then read the
token (after the socket answers, so it's the running core's). A missing socket, a refused connection
(a socket a dead core left), or a fallback socket directory that doesn't exist is
`ConnectError::NotRunning`. The returned `AdminClient` adds the token to every call.

## RPCs

| RPC               | Behavior                                                                                    |
| ----------------- | ------------------------------------------------------------------------------------------- |
| `Status`          | Version, start time, `config_error` (always unset in v1: an invalid configuration stops startup, and there is no reload), the host's sandbox (`SandboxHost`: the startup check's report or error, and the Landlock ABI on Linux), every configured channel with its runtime and last recorded status (from `Sessions::channel_statuses`), and the plugins as in `ListPlugins`. |
| `ListPlugins`     | Every configured channel plugin (launched or remote) and MCP toolset, channels first, each sorted by name. v1 providers are all built in, so none is listed. A configured instance takes the first supervision report with its kind and name (the plugin host's and the toolset host's come first). A report left over is a toolset instance that is disabled (`ToolsetInstanceHost`, [Toolsets](toolsets.md#toolset-instances)): it is listed after the configured instances as a toolset in state `FAILED` with the reason in `last_error`. A user's channel (`<owner>:<name>`) is listed too, but its owner alone sees how to link it: where it reports `NeedsAuth`, the status is the error "waiting for its owner to link it", with no pair code, QR code, or address. |
| `RestartPlugin`   | The request names the `kind` (`InstanceKind`) and the instance: `INVALID_ARGUMENT` for `UNSPECIFIED` or a number the protocol doesn't name, before anything else is looked up. `NOT_FOUND` for an instance of that kind that `ListPlugins` doesn't list (a configured instance, or an instance the control reports, so a disabled toolset instance is found; a same-named instance of another kind doesn't count, and a provider never is one); `UNAVAILABLE` without plugin supervision; `FAILED_PRECONDITION` if supervision doesn't know the instance; else `PluginControl::restart(kind, instance)`. For a disabled toolset instance that is `ToolsetInstanceHost::restart`: it validates the stored instance again and starts it in the background (still failing, it stays `FAILED` with the new reason). |
| `ListSessions`    | `Store::list_sessions`: newest activity first, optionally one agent's, open ones unless `include_ended`. `INVALID_ARGUMENT` for an invalid agent id. |
| `ResetSession`    | Ends the session like `/new` (`Store::end_session` at the current time; a running turn finishes, and the conversation's next message opens a new session). `NOT_FOUND`, `FAILED_PRECONDITION` if it already ended, `INVALID_ARGUMENT` for a malformed id. |
| `CreateLoginLink` | A recovery link, or an invite for the first admin: `Users::login_user` picks the user and the kind (it creates the first admin on a fresh install, who gets `Invite`, and every user that existed gets `Recovery`), `Users::create_invite(user, kind, None, now)` stores the link for 72 hours, and `InviteLinks::invite_url(token, kind)` gives its URL (`/recover/<token>` or `/invite/<token>`); the response's `kind` (`LoginLinkKind`) says which (`INVITE` or `RECOVERY`, and `UNSPECIFIED`, from a server that predates the field, is a recovery link); `UNAVAILABLE` without the web channel, checked first. `NeedUser` maps to `INVALID_ARGUMENT`, `NoSuchUser` to `NOT_FOUND`, and `Disabled` and `WebIdentityTaken` to `FAILED_PRECONDITION`. See [Invite and recovery links](web-channel.md#invite-and-recovery-links). |
| `UsageReport`     | `Store::usage_by_model(since, until)`: one row per agent, provider instance, and model. |
| `Backup`          | `backup::create` into `dir` (absolute, existing): `VACUUM INTO` plus a tar of the files; answers the two paths written. See [Backups](backups.md). |
| `ListToolsets`    | `ToolsetAdmin::list`: every toolset instance, remote servers and instances of stdio plugins, ordered by name ignoring case. See [Toolset RPCs](#toolset-rpcs). |
| `GetToolset`      | `ToolsetAdmin::get`: one toolset, the name matched ignoring case. `NOT_FOUND` if there is none. |
| `SetToolset`      | Creates a remote server or replaces the spec of the one with that name: `ToolsetAdmin::update`, or `add` when there is no such toolset and the call has no `expected_updated_at`. |
| `RemoveToolset`   | `ToolsetAdmin::remove`: deletes a toolset instance and stops it. Answers the name the toolset has. |
| `RenameToolset`   | `ToolsetAdmin::rename`: renames a toolset instance and the globs of the agents that name its tools, with no restart. Answers the toolset under its new name (its `failure` says why it didn't start under it) and the agents whose globs were rewritten, each with its `tools` and `ask` globs before and after. See [Toolset RPCs](#toolset-rpcs). |

Store failures are logged and answered with `INTERNAL`.

### Users and the operator

The admin socket is the operator's (mode 0600, behind the token), not a user's, so no RPC is scoped
to a user: whoever holds the token administers every user's data, as they can read the data root.
The multi-user audit ([Whose data is whose](web-channel.md#whose-data-is-whose)) went through each:

- `ListSessions` and `ResetSession` list and end any user's sessions, by session id. The listing
  doesn't say whose a session is yet.
- `CreateLoginLink` makes a link that signs in as any active user, and says which user in its
  request; an empty `user` picks the only user and is refused when there are several. It is a
  recovery link, which keeps every way the user can already sign in, except for the first admin of a
  fresh install, who gets an invite.
- `UsageReport` sums usage over every user: its rows have a user, and no RPC groups by it.
- `Backup` copies every user's data.
- The remaining RPCs (`Status`, the plugin and toolset RPCs) are about the instance, and have no
  per-user data. Toolsets and their client secrets are global; only a user's tokens are theirs.

The web admin pages call the same service for an admin only
([Admin pages](web-channel.md#admin-pages)), so a member never reaches it.

### Toolset RPCs

The five toolset RPCs call the toolset `InstanceManager` ([Toolsets](toolsets.md#toolset-instances))
through the `ToolsetAdmin` trait, so validation, the live change, and the stored data are the
manager's. They answer `UNAVAILABLE` when `AdminOptions::toolsets` is `None`. `RestartPlugin` is the
restart: the toolset host is part of the `MergedControl` that handles it. `SetToolset` changes only
an instance of the `mcp` plugin, with its credentials as `{ secret = "instances/<id>/<key>" }`
references. An instance of a stdio plugin is listed with no spec, and its settings are changed in
the web UI.

A `Toolset` message has the name as it was written, the `source`, the spec as TOML text,
`updated_at`, and `failure`. The `source` is always `STORED`, since every toolset is an instance in
the database; `DOOZERS_TOML` stays in the enum for the wire format and isn't sent. The spec is
`ToolsetSpec::to_toml`, for an instance of `mcp`: the keys of a `[toolset.<name>]` table with `url`
at the top level, with each credential (the bearer token, the basic password, or the OAuth client
secret) as the reference to its stored secret, so no call ever resolves a secret or shows its value.
Durations are whole milliseconds (`"300000ms"`). An instance of a stdio plugin has no `spec_toml`.
Neither has one whose settings can't be turned into a spec, and its `failure` says why. `updated_at`
is the stale-update token: the stored time, to the millisecond.

`SetToolset` reads `spec_toml` with `ToolsetSpec::from_toml`, which refuses a key the spec doesn't
have (`doozers.toml` only warns about one), so a typo isn't dropped silently. It then calls
`update`, which finds a stored name ignoring case, keeps its spelling, and compares
`expected_updated_at` when the call has one. Only a name that isn't there, from a call without
`expected_updated_at`, goes on to `add`. A call with `expected_updated_at` for a toolset that isn't
there is `NOT_FOUND`, because the caller read a toolset that has since gone. The response carries
the toolset as stored.

`SetToolset` changes only remote servers. A spec without `url` is `Invalid` at `url`. A credential
is the value itself, or `{ secret = "instances/<id>/<key>" }` for the secret the instance already
stores, which is how `show` writes it, so a credential nobody retyped is kept.

| What happened                                              | Status                                                                 |
| ---------------------------------------------------------- | ---------------------------------------------------------------------- |
| `spec_toml` isn't a spec, or the manager refuses it (`Invalid`) | `INVALID_ARGUMENT`. The message is `<key>: <reason>`, or the reason alone for the toolset as a whole. TOML syntax errors give their line and column. |
| `expected_updated_at` isn't a time                          | `INVALID_ARGUMENT`                                                     |
| Another call created the name between `update` and `add` (`Exists`) | `ALREADY_EXISTS`                                               |
| No toolset has the name (`NotFound`)                        | `NOT_FOUND`                                                            |
| The toolset changed since `expected_updated_at` (`Stale`)   | `FAILED_PRECONDITION`                                                  |
| The name is an instance of a stdio plugin (`SetToolset`)   | `INVALID_ARGUMENT`: its settings are changed in the web UI             |
| The database failed (`Store`)                               | `INTERNAL`, logged                                                     |
| `RenameToolset` refuses the new name, or an agent's globs (`Invalid`, `Refused`) | `INVALID_ARGUMENT`. The message is the manager's reason, which names each glob that can't be rewritten. |
| `RenameToolset` finds another toolset with the new name (`Exists`) | `ALREADY_EXISTS`, naming the new name                                  |
| A step of `RenameToolset` failed (`Failed`)                 | `INTERNAL`, logged. The message has the step, why, and what the undo could not put back. |
| No toolset manager                                          | `UNAVAILABLE`                                                          |

`RenameToolset` takes `old` and `new`. `old` matches ignoring case, and `NOT_FOUND` is about it. The
manager renames any toolset instance, rewriting the agents' globs
([Instance rename](instance-rename.md#renaming-a-stored-instance)). The response's agents are the
manager's `ToolsetRenamed::agents`, ordered by agent id, and its `old` is `ToolsetRenamed::from`,
the name the toolset had as stored.

### `doozers toolset`

The CLI (`crates/doozers/src/toolset.rs`) is a client of these RPCs. `show` prints the spec after an
`# updated_at = <RFC 3339 time>` comment. `set` reads that comment from the file, wherever it is,
and sends the time as `expected_updated_at`, so editing what `show` wrote can't overwrite a change
made meanwhile. A file without the comment replaces whatever is there, or creates the toolset. When
the daemon answers `NOT_FOUND` to a call that sent a time (a copy of another toolset's `show`
output), `set` says to remove the comment. `restart` looks the toolset up with `GetToolset` and
restarts it under the name that answers, so it restarts only toolsets and gets the spelling right.

`rename` prints the old and the new name as the daemon stored them (`RenameToolsetResponse.old` and
`toolset.name`, which can differ in case from the arguments), each glob of each agent that was
rewritten, and says that running sessions keep the old tool names. A toolset that couldn't start
under its new name is reported on standard error, since the rename itself is done. A refusal is
printed with the daemon's reason. With no daemon running, it fails like the other commands that call
the admin service.

### Plugin instances

Each `PluginInstance` combines three sources:

- The configuration: kind, component (empty for a toolset, which has none), location (the program as
  configured, or the URL), and the sandbox. For a sandboxed local instance, `SandboxStatus.missing`
  is `HostReport::lacking` for its grants (Landlock ABI shortfalls on Linux; nothing on macOS), or
  one entry with the host's error when the host can't sandbox at all. Unsandboxed instances have
  `enabled = false`; remote ones no sandbox.
- The channel statuses recorded since startup (`channel_status`, channels only).
- Supervision, through `PluginControl::plugins()`: state (`Running` sets `pid` and `started_at`,
  `BackingOff` sets `retry_at`), the binary found (replaces the location), restarts, the last error,
  the version, the `requested_grants` from `Describe` (channel plugins), and `tool_count` (toolsets:
  the number of tools offered to new sessions). Without supervision, or for an instance it doesn't
  report, these stay unset and `state` is `UNSPECIFIED`.

## Seams for later subsystems

`AdminOptions` takes trait objects, so the service is tested with fakes and later subsystems plug in
without changing it:

```rust
pub trait ChannelStatuses: Send + Sync {
    fn channel_statuses(&self) -> BTreeMap<InstanceName, ChannelStatusRecord>;
}
// Implemented by `Sessions`.

pub trait PluginControl: Send + Sync {
    fn plugins(&self) -> Vec<PluginRuntime>;
    fn restart(&self, kind: Kind, instance: &str) -> bool;
}
pub struct PluginRuntime {
    pub kind: Kind,
    pub instance: InstanceName,
    pub binary: Option<PathBuf>,
    pub state: PluginRunState, // Starting, Running { pid: Option<u32>, since }, Idle,
                               // BackingOff { until }, Failed, Stopped
    pub restarts: u32,
    pub last_error: Option<String>,
    pub version: Option<String>,
    pub requested_grants: Option<doozers_proto::plugin::v1::SandboxGrants>,
    pub tool_count: Option<u32>, // toolsets only
}

pub trait InviteLinks: Send + Sync {
    fn invite_url(&self, token: &str, kind: InviteKind) -> String; // `<link base>/invite/<token>`, or `/recover/<token>` for `Recovery`
}

pub trait ToolsetAdmin: Send + Sync {          // async, through `async_trait`
    async fn list(&self) -> Result<Vec<ToolsetView>, InstanceError>;
    async fn get(&self, name: &str) -> Result<ToolsetView, InstanceError>;
    async fn add(&self, name: &str, spec: &ToolsetSpec) -> Result<ToolsetView, InstanceError>;
    async fn update(&self, name: &str, spec: &ToolsetSpec, expected_updated_at: Option<Timestamp>)
        -> Result<ToolsetView, InstanceError>;
    async fn remove(&self, name: &str) -> Result<String, InstanceError>;
    async fn rename(&self, old: &str, new: &str) -> Result<ToolsetRenamed, InstanceError>;
}                                              // Implemented by `InstanceManager<ToolsetInstanceHost>`.
```

The built-in web channel implements `InviteLinks`, so links point at its public URL or the address
`serve` bound; `serve` passes `registry.web_channel()`, so without a `[channel.web]` instance
`CreateLoginLink` answers `UNAVAILABLE`. The links themselves are rows `Users` stores, not something
the channel holds. The plugin host implements `PluginControl`
([Plugin Host](plugin-host.md#status)): `plugins()` maps each `PluginStatus` field for field (a
remote plugin runs with no pid, and the version and `requested_grants` come from the live or cached
`Describe` answer), and `restart` stops and launches the channel again (`false` for any other kind,
since the host supervises channels only). So does the toolset host
([Toolsets](toolsets.md#lifecycle)): each supervisor's report becomes a `PluginRuntime` (state,
restarts, last error, the binary found, the server's version from `initialize`, and `tool_count`;
`pid` and `requested_grants` stay unset), and `restart` (for `Kind::Toolset` only) is
`Control::request_restart`, which drops the connection and starts again at once, with the backoff
reset (a `Failed` toolset gets a fresh try). `serve` passes both as one `PluginControl`,
`MergedControl`: `plugins()` is the instances of every host, and `restart(kind, instance)` goes to
the first host that supervises an instance of that kind with that name. Each host accepts only its
own kind (the plugin host channels, the toolset host and the manager toolsets), so a channel and a
toolset with the same name are restarted independently. `RestartPlugin` therefore restarts channel
plugins and toolsets alike.

The toolset `InstanceManager` implements `ToolsetAdmin` method for method, and `serve` passes it in
`AdminOptions::toolsets`. The admin service tests plug in a fake that keeps the toolsets in a map,
so each RPC and status code is tested without a database or a host.

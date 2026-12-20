# Toolsets

Code: `crates/doozers-core/src/toolsets/` (`doozers_core::toolsets`). Design: PLAN sections 7.5,
7.6, 7.9, and 7.10. A toolset is an MCP server; the [MCP client](mcp.md) is the connection, and this
module decides how to reach each toolset instance (`ToolsetLauncher`): a stdio server that a
`[toolset.<name>]` table of `doozers.toml` defines, or a remote server of the built-in `mcp` plugin,
both [instances in the database](#toolset-instances). It keeps each going until it is removed or the
daemon stops (`ToolsetHost`).

## Connecting

`ToolsetLauncher::new(root, trampoline, sandbox, blobs)` mirrors the [plugin host](plugin-host.md)'s
`Launcher`: `trampoline` is the `doozers` binary (run as `doozers sandbox-exec`), and `sandbox` is
the host check `serve` runs once; an error refuses every sandboxed server with that message. `blobs`
is the runtime's blob store, where every connection keeps the media its tools return
([MCP Client](mcp.md#mapping-mcp-to-the-toolset-trait)). `.env(f)` replaces the process environment
for `PATH` lookups (tests).

`connect(&ToolsetInstance)` returns an `McpToolset` once the server has answered `initialize`:

- **Stdio** (`command`): `resolve` finds the program, then `launch` starts it in its sandbox (below)
  and hands the command to `McpToolset::connect_stdio` with the `env` values as the secrets to
  scrub.
- **Remote** (`url`): `McpToolset::connect_http` with the bearer token or the basic user name and
  password from `auth`, if any (`HttpAuth::Bearer` or `HttpAuth::Basic`). A remote toolset with
  `auth.oauth` signs each user in instead ([Each user's sign-in](#each-users-sign-in)):
  `connect_oauth` returns a `UserOAuthToolset`. OAuth client credentials are for remote channels,
  and basic authentication is for remote toolsets only: config loading refuses `auth.basic` for a
  channel, an environment, or a plugin.

Errors are `doozers_types::Error`, prefixed `toolset <instance>:`. `InvalidRequest` means retrying
won't help (the host can't sandbox, an invalid spec, the sandbox trampoline failing at launch with
125 or macOS's 71, rejected credentials); `Unavailable` covers the rest (program not found, a server
that fails to start or answer, an unreachable URL).

## Finding the program

`command` is an absolute path or a name looked up on the operator's `PATH` (`config::find_program`,
the same lookup config loading uses to protect binary directories). A toolset has no component and
no `<root>/plugins/` lookup: a first-party server is configured with `command` like any other.
`ResolvedProgram` keeps both the path as found (`found`) and with links resolved (`program`). The
trampoline runs `program`, so the file granted is the file run, and the
[tool-list cache](#tool-list-cache) is keyed on its SHA-256.

## Grants

The sandbox spec is the configured grants plus what running the server needs (`toolsets/grants.rs`,
PLAN section 7.10). Most servers are scripts installed by a package manager:
`/opt/homebrew/bin/mcp-server-filesystem` links into `/opt/homebrew/lib/node_modules/...`, whose
`#!/usr/bin/env node` runs `/opt/homebrew/bin/node`. The plan:

1. Collect the binaries involved: `found`, `program`, and if `program` starts with `#!`, the
   interpreter (`/usr/bin/env`, or e.g. a venv's `python`) and, for `env [options] <name>`, the
   program `<name>` looked up on the operator's `PATH`. Each is added again with its links resolved,
   since the sandbox checks real paths (a venv's `python` usually links into a shared Python
   installation).
2. Grant each one's **install prefix**: the directory holding `bin/` or `sbin/` for a program in one
   (`/opt/homebrew`, the venv), else the program's own directory; never `/` (`/bin/sh` gets `/bin`).
   The prefix goes to both `read` and `execute`, since interpreters need an `execute` grant and
   their libraries need `read`.
3. Each grant passes the same rule as configured grants (`config::check_grant`): it may not overlap
   the data root (other than the instance's own data directory), the socket directory, or the secret
   store's key file (`ToolsetLauncher::new` takes `core.secret_key_file`). It also may not be the
   operator's home directory or contain it (the launcher's `HOME`, compared as written and with
   links resolved), whatever the data root: `~/bin/server` would otherwise grant all of `~`,
   including `~/.ssh`. A prefix that fails narrows to the program's directory, then to the file
   itself. A program inside the data root gets no grant at all; the backends always let the command
   itself run.
4. Grants inside another grant are dropped; the rest are sorted.

The server's `PATH` is the directory of `found`, then that of a program found through `env`, then
`/usr/bin:/bin`, so `#!/usr/bin/env node` finds the same `node` it would for the operator. Paths
containing `..` (or `:`, for `PATH`) are left out; the spec refuses them.

Configured `write` and `unix` grants can't touch a directory holding the `doozers` binary, a plugin,
or a toolset's command (config loading checks that). That doesn't cover script interpreters (the
`#!` interpreter and a program found through `env`): their prefixes are granted read and execute
here, but config loading doesn't know them, so a `write` grant on, say, a Node installation would
let that server replace the `node` other toolsets run. Don't grant `write` on an interpreter's
installation.

**How wide a prefix is.** PLAN section 7.10 grants whole install prefixes, which is what package
managers need (Homebrew's `node` loads libraries from `/opt/homebrew/opt/*`), and it exposes
whatever else lives there: `/opt/homebrew/etc` and `/opt/homebrew/var` for a Homebrew command, all
of `~/.local` for `~/.local/bin/x`, all of `~/.cargo` (including `credentials.toml`) for
`~/.cargo/bin/x`. Only the home directory itself (and `/`) is ruled out. Operators who mind install
servers in a prefix of their own, such as a venv or `npm --prefix`.

## The launch

Like a plugin launch ([Plugin host](plugin-host.md)), without the gRPC parts:

- Data directory `data/toolset/<instance>/` and its `tmp/`, mode 0700, refused if it is a link
  (`plugin_host::prepare_data_dir`). Toolsets have their own data root, `data/toolset/` (PLAN
  section 11.6).
- The spec: `read` and `execute` from the plan (plus configured `read`), configured `write`, `unix`,
  `min_abi`, `network` (off unless granted: the config loader's toolset default), `inherit_env` =
  the names in `env`, and `path` from the plan. No `env`: MCP servers aren't Doozers plugins and get
  no handshake variables.
- Sandboxed: the spec goes to `run/sandbox/toolset/<instance>.json` (0600, atomically), and the
  command is `doozers sandbox-exec <spec> -- <program> <args>` with the `env` values set on the
  trampoline's process. The trampoline passes exactly those names on (the sandbox's
  [inherited variables](sandbox.md#environment)), so credentials never touch the spec file or
  `argv`.
- `unsandboxed = true`: the program runs directly, with a warning at every launch, the same scrubbed
  environment (`sandbox::scrubbed_env` with the `env` values and the daemon's `LANG` as the
  inherited lookup), and the data directory as the working directory.
- `McpToolset::connect_stdio` spawns it as the leader of its own process group; dropping the
  connection kills the group, and the server exiting takes the rest of the group with it
  ([MCP Client](mcp.md#stdio)). A server also exits when its stdin closes, which covers a core that
  dies without stopping it.
- The connection's media: results to the blob store, and `$media` inputs copied into the server's
  `TMPDIR` (`McpMedia::new(blobs).files_in(spec.tmp_dir())`), which the sandbox lets it read
  ([MCP Client](mcp.md#mapping-mcp-to-the-toolset-trait)).

`env` may not set `HOME`, `TMPDIR`, `PATH`, or `DOOZERS_PLUGIN_DATA`: the sandbox derives them
(`sandbox::DERIVED_ENV`), and config loading refuses them.

## Lifecycle

`ToolsetHost::start(launcher, &registry)` runs in `serve` right after the registry is built
([The `doozers` Binary](daemon.md#doozers-serve-lifecycle)). For each configured toolset it:

1. Looks up the [tool-list cache](#tool-list-cache) (stdio servers only) and offers a hit at once.
2. Registers a `ManagedToolset` with `Registry::register_toolset`. It stays registered until the
   toolset is [replaced or removed](#changing-toolsets-while-doozers-runs), so the dispatcher needs
   nothing beyond the registry.
3. Spawns the instance's supervisor task (`toolsets/lifecycle.rs`, under a `toolset{name=<name>}`
   span), which owns the connection and makes the first start.

`started()` waits for every first start to succeed or fail; `serve` waits for it alongside the
plugin launches before logging `doozers started`. `stop()` cancels every supervisor and waits for
them, dropping every connection (a stdio server's process group is killed). It is for shutdown;
after it, nothing starts any more.

`ManagedToolset` is the instance's face:

- `list_tools` and `tool_changes` report what the supervisor offers (a `watch` channel), so the
  registry's tool index follows the cache, each start, and each `list_changed`. As always, a new
  list reaches new sessions only; a running session keeps its snapshot (PLAN section 6.4).
- `call` asks the supervisor for the connection over a channel and calls it. The lease it gets holds
  the connection and counts the call as in flight until the returned events are dropped, so idle
  stop never cuts a call short.
- For a server each user signs in to (`auth.oauth`), `per_user` is true, and `user_tools(user)` asks
  the supervisor for the connection the same way and lists that user's tools over it
  ([Each user's sign-in](#each-users-sign-in)).
- `list_skills` and `get_skill` read the instance's `skills` directories (`skills::discover` on a
  blocking thread, bare names, a later directory overriding an earlier one, broken skills logged and
  skipped), whether or not the server runs. The agent's skill index reads the same directories
  through `Registry::skill_sources` with the `<instance>__` prefix (PLAN sections 6.6 and 7.10),
  which is what the prompt lists and `load_skill` loads, files included.

The supervisor is a loop over four states:

| State     | Leaves on                                     | A call                                  |
| --------- | --------------------------------------------- | --------------------------------------- |
| `Running` | the connection closing, idle stop, shutdown   | gets the connection                     |
| `Idle`    | a call (relaunches, then answers it), shutdown | waits for the relaunch                  |
| `Down`    | the retry time (starts again), shutdown       | fails at once: `Unavailable` with the reason and `retry_after` |
| `Stopped` | (ends the task)                               | fails: `Unavailable`, the toolset is stopped |

Every start lists the tools, offers them, and stores them in the cache. A start whose listing fails
keeps offering the previous list.

**Crashes and failed starts** (PLAN section 7.5): the server exiting (with its status), a lost
connection, or a start that fails with a retryable error leads to `Down` with a restart after
`RESTART_BACKOFF_MIN` (1 s), doubling up to `RESTART_BACKOFF_MAX` (5 min); a connection that lasted
`HEALTHY_RESET` (10 min) starts the backoff over. A non-retryable failure (`InvalidRequest`: the
host can't sandbox, the sandbox trampoline failed with 125 or macOS's 71, rejected credentials, no
shared protocol) isn't retried until it's restarted by hand or Doozers restarts, and the instance's
tools are withdrawn, cached or not: every call would fail. While a stdio server will be retried, its
tools stay offered, and calls fail with the reason and when the next attempt is due, as for a server
that's restarting.

**Remote servers** (PLAN section 7.6): the same backoff, but while one is unreachable (at boot or
later) its tools are withdrawn, so new sessions don't get them; sessions that already have them get
`tool unavailable` from the dispatcher, which checks the live index. Doozers runs degraded
meanwhile: the other toolsets and everything else work. Remote servers never stop for idleness.

**Idle stop** (`idle_stop`, stdio only): once no call has been in flight for `idle_stop` (counted
from the end of the last call, or the start), the supervisor drops the connection, killing the
server, and goes `Idle`. The tools stay offered (the in-memory list, the same one the cache holds),
and the next call relaunches the server, which also refreshes the list. A server stopped for
idleness didn't crash, so the restart backoff starts over at 1 s; otherwise a server whose
`idle_stop` is under `HEALTHY_RESET` would never reset it.

**Reporting and restart**: each supervisor keeps a `Report` that `ToolsetHost` hands to the admin
service as a `PluginRuntime` (`ToolsetHost` implements `PluginControl`, see
[Admin Service](admin.md#seams-for-later-subsystems)):

| Field          | Value                                                                              |
| -------------- | ---------------------------------------------------------------------------------- |
| `state`        | `Starting` while a start is under way (and before the first), `Running`, `Idle`, `BackingOff { until }` (a `Down` that will be retried), `Failed` (a `Down` that won't), `Stopped` |
| `restarts`     | starts after a crash, a failed start, or a restart request; not the first start, and not the relaunch of an idle server for a call |
| `last_error`   | the reason of the last failed start or crash, as failed calls see it (already scrubbed); kept after the toolset recovers |
| `binary`       | the program of the latest connection (`ResolvedProgram::program`, links resolved); unset for a remote server |
| `version`      | `serverInfo.version` of the latest connection                                      |
| `tool_count`   | the number of tools offered to new sessions, so the cached list while a stdio server starts, and none while a remote server is down |

`pid` is never set: a stdio server runs under the sandbox trampoline, so the process the core
spawned isn't the server, and a remote server has none.

`PluginControl::restart(Kind::Toolset, instance)` (`Control::request_restart`) wakes the supervisor
whatever state it is in, and the supervisor drops the connection and starts again at once. It starts
the backoff over and counts a restart. `Failed` toolsets get a fresh try, as a Doozers restart would
give them. A restart while a start is under way abandons that attempt and begins another, so a hung
start can be retried. The old connection closes when its last call ends, so a call still running
keeps the old server alive until it finishes. `restart` answers `false` for an instance the host
doesn't supervise, such as a toolset that couldn't be registered.

## Changing toolsets while Doozers runs

A toolset can be added, replaced, and removed without restarting Doozers. Each call takes the
toolset as it is, or is to be, in the registry's
[live configuration](registry.md#the-running-configuration): the caller changes the `LiveConfig`
first (`add_toolset`, `replace_toolset`, `remove_toolset`) and then tells the host, because
`register_toolset` checks the live configuration. The host serializes its changes, so two of them
never interleave.

- `add(&ToolsetInstance)` does what boot does for one toolset: the cache lookup, `register_toolset`
  (so the cached tools are offered at once), and a new supervisor. It doesn't wait for the first
  start. A supervisor still running under the same name is stopped first, so a second `add` never
  leaves two. It fails with `RegistryError::NotConfigured` if the instance isn't in the live
  configuration, and does nothing once the host has been stopped.
- `replace(&ToolsetInstance)` stops the old supervisor, then adds the new instance under the same
  name. Stopping drops the old connection, which kills a stdio server's process group, and a call
  still running on it ends as `Unavailable` (`toolset <instance>: stopped`). Its `config_hash`
  differs from the old one's, so the cache lookup misses and nothing is offered until the new server
  answers. Registering replaces the old object and starts a new tool-index generation, which drops
  the old object's watcher, so a late `list_changed` from the old server can't overwrite the new
  list (it can't arrive at all: its connection is gone).
- `remove(&InstanceName)` stops the supervisor, then calls `Registry::unregister_toolset`, which
  withdraws the tools from new sessions. A call still running ends `Unavailable`, and a session that
  took its tools earlier still lists them, but the dispatcher answers a call to one with
  `tool unavailable`: the registry has no such toolset.

Every supervisor has its own cancellation token, a child of the host's, so a stop affects one
toolset and `stop()` still stops all. A stopped supervisor's task ends, and the host waits for that
before it registers the replacement or unregisters the toolset. `stop()` takes the same lock as a
change, so a change in progress finishes first and none starts a supervisor that `stop()` doesn't
wait for. The state the admin service reports follows: a removed toolset is gone from `plugins()`,
and a replaced one starts over as `Starting`.

## Toolset instances

`toolsets/instances.rs`, PLAN section 7.10. Every toolset is an instance of a plugin of the toolset
kind, a row of `instances` ([Instances](instances.md)), changed while Doozers runs by the generic
instance manager. `ToolsetInstanceHost` is what the manager needs for the kind: which plugins exist,
their settings, how an instance is built and run in the `ToolsetHost`, and what a rename rewrites.
There is no other manager: the web pages and the admin RPCs call the `InstanceManager`.

A toolset plugin is one of two things:

- **`mcp`**, built in: a remote MCP server. Its settings are `mcp_fields()`: `url`, `auth_method`
  (`none`, `bearer`, `basic`, or `oauth`), `bearer_token`, `basic.username`, `basic.password`,
  `oauth.client_id`, `oauth.client_secret`, `oauth.scopes`, `insecure`, `deadline`, `parallel`, and
  `skills`. The secrets are the three credentials. `toolsets/spec.rs` converts between these
  settings and a `ToolsetSpec`, the keys of the old `[toolset.<name>]` table with `url`, which the
  admin RPCs still speak.
- **A stdio `[toolset.<name>]` table** of `doozers.toml`, which only defines the plugin
  (`ToolsetPlugin`): the program, its arguments and `env`, the sandbox, the limits, and the `fields`
  an instance fills in, each an environment variable ([Configuration](config.md)). Each instance
  runs its own process, with the plugin's environment and its own values for the fields. A secret
  field's value is in the secret store. Two instances of one plugin never share a data directory, a
  sandbox spec, a cache entry, or a process. A stdio table can't be named `mcp`, because that is the
  built-in plugin of every remote server: loading refuses it and says to rename the table.

`ToolsetInstanceHost::build` makes the running `ToolsetInstance` of a stored instance: its `id`, its
`plugin`, the `addresses` its connections may reach (unrestricted for a global instance, the user
policy for a user's own), and a `config_hash` of the plugin's table and the instance's settings with
the secrets left out. Starting adds it to the live configuration and the host (`ToolsetHost::add`).
An instance that can't run is disabled with the reason, and its row and secrets stay. A global
instance keeps the tool names `<name>__<tool>`.

Everything on disk is keyed by the instance's id, so a rename moves nothing: the data directory
`data/toolset/<id>/`, the sandbox spec `run/sandbox/toolset/<id>.json`, the tool-list cache
`cache/toolsets/<id>.json`, the secrets at `instances/<id>/<key>` (the key in lower case), and each
user's OAuth tokens at `users/<user>/instances/<id>/oauth-token`. Removing an instance deletes its
secrets, its users' tokens, its data directory, and its spec (`InstanceHost::removed`).

### Credentials

`toolsets/instances/auth.rs`. Two hooks of `InstanceHost` let the kind adjust an edit:

- `adjust` runs before an add or an edit is checked. It drops the settings of the methods that
  `auth_method` didn't choose and puts their secrets in `Settings::clear`, so a credential no method
  uses is deleted. It refuses an edit that points the URL at another scheme, host, or port while the
  method stays bearer or basic and the token or password isn't typed again (an `Invalid` at
  `bearer_token` or `basic.password`). A stolen web session therefore can't aim an instance at its
  own server to collect the stored credential. An OAuth client secret that isn't typed again is
  deleted in that case.
- `changed` runs after an edit was stored. It deletes the users' OAuth tokens if the method is no
  longer `oauth` or the server is another one, since the old server issued them.

The web form shows only the chosen method's fields (`data-show-when`, `choice-fields.js`); the
server drops the others anyway, for a browser without the script.

### Each user's sign-in

An `mcp` instance with `auth_method = "oauth"` signs each user in with the OAuth authorization code
grant and PKCE, as the MCP authorization spec has it. `toolsets/sign_in.rs` is `SignIns`, built from
the instance manager: `begin_sign_in(name, user, redirect_uri)` finds the running instance,
discovers the authorization server, registers a client if `oauth.client_id` is unset, and returns
the authorization URL. The started sign-in waits in memory under its `state` for `SIGN_IN_TTL` (ten
minutes), at most four per user and 256 in all. `finish_sign_in` takes it back only for the user who
started it and only on that instance's callback, exchanges the code, stores the tokens at
`users/<user>/instances/<id>/oauth-token`, and restarts the instance. `sign_out` deletes the tokens
and restarts it. The rest is as before: `toolsets::oauth` does the HTTP through `OAuthHttp` under
the instance's `AddressPolicy`, endpoints are pinned to the ones stored with the tokens, the
instance is per-user (`Toolset::per_user`), lists each user's tools over their own connection, and
calls with the requester's own token. A turn without a requester, or a requester who isn't signed
in, gets an `InvalidRequest`. Both instances of a kind that sign users in keep their own tokens,
because the key is the id.

### Renaming

A rename is the manager's ([Instances](instances.md#renaming)). The host's `rewrite_references`
rewrites a leading `<old>__` in the agents' `tools` and `ask`, and refuses a glob that matches the
tools without starting with `<old>__`. The tool names of a renamed global instance change with the
name.

### Import

`toolsets/import.rs`, called by `Runtime::start`. On the first start each stdio table becomes the
global instance `<name>` of the plugin `<name>`, so agents' tool names don't change. An `env` entry
that a field of the table declares becomes the instance's value for it: text goes in the settings,
and a reference goes in the secret store if the field is a secret. A reference to a variable whose
field isn't a secret isn't imported, and a warning says so. A secret `env` entry that no field
declares stays with the plugin, which gives it to every instance, and a warning at every start says
to declare a field for it. The data directory moves from `data/toolset/<name>` to
`data/toolset/<id>` and the cache entry is deleted, before the import stores its marker. A stop
between the two runs the import again, and the move skips a directory that already moved, so no data
directory is left behind.

At every start each remote server stored in the `toolsets` table by earlier versions becomes an
instance of `mcp` with the same name and id (`Store::toolset_import`, which replaces the row in one
transaction). Its bearer token, basic password, and OAuth client secret move from
`toolsets/<name>/...` to `instances/<id>/...`, a `secrets.toml` reference is resolved into the
secret store, and each user's tokens move to the id. A stored server whose name an instance has (for
example the instance of a stdio table with that name), or whose spec can't be read, isn't imported.
It stays in the table, and `ToolsetImport::not_imported` names it with how to fix it. `serve` logs a
warning for each at every start, and the MCP servers page lists them. The start after the name is
free imports it. The old secrets are deleted once the row is gone. A stop in between would leave
them, so every start also deletes the `toolsets/<name>/...` secrets and the users' tokens of a name
that has no row left in the table.

### Startup

`InstanceManager::start` validates every toolset instance and starts it in the host. One that can't
run is disabled, and startup never fails on it. `ToolsetHost::started()` waits for the first start
of the stdio servers, and not for the remote ones, which start in the background. The host is also a
`PluginControl`: it lists the disabled instances as failed, and a restart of one validates it again.

At startup `InstanceManager::start` also loads every user's instance, so each one is built as the
owner's, checked against the user's state, and started or disabled.

## User toolsets

A member can own toolset instances (PLAN section 7.10). The row's `owner` is the user, and
`ToolsetInstanceHost::allows_user_instances` is what lets the manager add one
(`InstanceManager::owned_by(&user)`, [Instances](instances.md)). Everything else is the instance's
own, as for a global one: the same two plugins and the same settings, the same supervisor and
tool-list cache, the same sign-in. What differs:

- **Names.** An instance name is unique among the owner's toolset instances, ignoring case, and
  never checked against the global ones or another user's. The agents write the tools as
  `my_<name>__<tool>` and the skills as `my_<name>__<skill>` (`ToolsetInstance::prefix`,
  `config::tool_prefix`). `InstanceHost::reference_name` is `my_<name>`, so a rename rewrites the
  owner's agents only.
- **Keys.** A running instance is `ToolsetInstance` with `owner` set. `Config::toolsets` is the
  global ones by name and `Config::user_toolsets` is the users' by `(owner, name)`, and
  `Config::toolset_of(owner, name)` finds either. `LiveConfig::add_toolset` and `replace_toolset`
  read the owner from the instance, and `remove_toolset_of(owner, name)` removes one. The
  [registry](registry.md#the-running-configuration), the tool index, and the toolset host key their
  maps the same way, so two users' `notes` never meet.
- **Who is offered the tools.** The global tool index has the core tools and the global toolsets'
  only. `Registry::tools_for_agent(agent, user)` adds `ToolIndex::owned_tools(owner)` for an agent
  that has an owner, and the per-user (OAuth) tools of the owner's own toolsets listed over the
  owner's own connection, when `user` is the owner. A global agent is never offered one, so a `my_…`
  glob in its `tools` matches nothing, and the agent's page flags it
  ([Registry](registry.md#models)). `registry.skill_sources` adds the owner's toolsets' skill
  directories for the owner's agents the same way.
- **Calls.** A `ToolTarget::Toolset` carries the owner. The dispatcher checks a call against the
  owner's snapshot (`ToolIndex::owned_snapshot`) and finds the toolset with
  `Registry::toolset_of(owner, instance)`, so a session never reaches another user's server, and the
  call's `deadline` and `parallel` come from the owner's instance.
- **Addresses.** The instance's `addresses` is `CoreConfig::addresses_for(Some(owner))`: the user
  policy ([Address policy](address-policy.md)). `ToolsetInstanceHost::build` refuses a plain `http`
  URL or an address that isn't allowed with `url: …`, the same check a connection makes. The OAuth
  requests of the owner's sign-in use the same policy.
- **Settings a user can't give.** A user's `mcp` instance can't list `skills` directories, since a
  directory of the host would be read for the owner's agents (`skills: …`). A stdio instance has the
  plugin's `skills`, which the operator wrote.
- **Secrets.** The instance's secrets, and the owner's OAuth tokens, are in the owner's own space:
  `users/<owner>/instances/<id>/<field>` and `…/oauth-token`. Removing the instance deletes them,
  and so does removing the user.
- **Disabled users.** `start` refuses an instance whose owner doesn't exist or is disabled, so it is
  stored and shown disabled with the reason. `ToolsetInstanceHost::follow_users`, which `serve`
  starts, watches the user list and starts the owner's instances again when a user is disabled,
  becomes active, or goes. Nothing about the instance is lost meanwhile.
- **Reporting.** The admin service (`doozers status`, the plugins page) lists the global instances
  only. A user's instance reports its state through `InstanceHost::status`, from its supervisor
  (`ToolsetHost::runtime_of(owner, name)`), on the owner's own page.
- **Pages.** A member manages their own instances on `/mcp-servers` and signs in to an OAuth one on
  `/connections/my_<name>/…` ([Toolset pages](web-channel.md#toolset-pages),
  [Connections page](web-channel.md#connections-page)). The agent forms of the owner have a
  `my_<name>__*` box for each instance (`ToolPicker::own_toolsets`), and the forms of a global agent
  have none.
- **Removing the user.** The forget step asks this kind's manager to remove each instance the user
  owns, which stops it and deletes its secrets and data, before the rows are tombstoned
  ([Instances](instances.md#instances-users-own)).

## Tool-list cache

`toolsets/cache.rs`, PLAN section 7.9: one JSON file per instance in `<root>/cache/toolsets/`
(written atomically, mode 0600), holding the format version, the key, and the bare tool list:

| Key part         | Stdio                                     | Remote         |
| ---------------- | ----------------------------------------- | -------------- |
| `source`         | `sha256:<hex>` of `program`               | the URL        |
| `config_hash`    | `ToolsetInstance::config_hash` (before secrets are resolved, [Configuration](config.md)) | the same |
| `server_version` | `serverInfo.version` from `initialize` (`McpToolset::server_version`) | the same |

Every start stores the fresh list under the full key, and each `list_changed` stores the new list
under the same key. The server version is only known once the server runs, so the lookup at boot
matches `source` and `config_hash`: a different binary (an upgrade) or an edited instance table is a
miss, and nothing is offered until the server answers. On a hit the cached tools are offered from
registration on, while the server starts, and if that start fails they stay offered until a start
succeeds. The version catches upgrades the binary hash can't see (an interpreted server whose
launcher script doesn't change): the start that sees a new version re-lists and replaces the entry.
Remote servers' lists are stored too, but never offered from the cache, since a down remote server's
tools must not be (PLAN section 7.6). A missing, unreadable, or foreign-format file is a miss; a
failed write is logged.

## Tests

- Unit: shebang parsing, install prefixes, the plan for a linked script run by `env`, an interpreter
  link into another prefix, a prefix containing the data root, the home directory (never granted,
  also through a link and with the data root elsewhere), and a program inside the data root; the
  spec built from a plan (credentials named, not written); the cache (hit only for the stored source
  and config hash, replaced by each store, 0600, damaged or foreign files ignored, the digest).
- Lifecycle (`toolsets/tests.rs`), with a fake connector and fake servers on paused time: boot
  starts and registers every toolset and `stop` drops every connection; a cache hit is offered
  before the server answers, then refreshed with the reported version; a changed binary or config
  misses; idle stop waits for calls in flight, keeps the tools, resets the restart backoff, and the
  next call relaunches; a remote server never idles; crash restarts at 1 s, then 2 s, and after ten
  healthy minutes at 1 s again, with calls failing with `retry_after` meanwhile; an unreachable
  remote server leaves the rest running, retries at 1, 2, and 4 s, and its tools come and go with
  it; rejected credentials aren't retried; a stdio server whose start fails for good withdraws its
  cached tools; `list_changed` reaches new snapshots and the cache, not running sessions; a `skills`
  directory is served by bare name and indexed for the agent with the prefix, its skill's files
  listed for `load_skill`.
- `crates/doozers/tests/serve.rs`: a stdio toolset that exits and an unreachable remote one are
  logged and retried, with their tools registered (nothing pending) and `doozers` running and
  stopping cleanly. With stored toolsets, all remote, one valid and two that can't start (a bearer
  token from the environment, a name that `doozers.toml` uses): `doozers` runs, the valid one is
  started and supervised, `doozers status` lists the others as failed with their reasons, and the
  log names them.
- `crates/doozers-core/tests/toolsets.rs` (`harness = false`): the test binary is both the
  trampoline and the server, found by name on a `PATH` through a link. It reports its environment,
  working directory, and a TCP connect to a local listener on stderr. Sandboxed (Seatbelt on macOS,
  Landlock where the kernel has it; elsewhere the launch is refused with the host check's message):
  exactly the scrubbed variables plus the `env` names, the credential passed, the data directory as
  working directory, the network denied, and with a `tcp:<port>` grant connected; the spec file is
  0600 and holds the grants and the credential's name but not its value. An attachment passed as
  `{"$media": "<id>"}` reaches the server as a path in its `TMPDIR` that it can read inside the
  sandbox, and the copy is gone after the call. Unsandboxed: the same environment, network open, the
  same media hand-over, and a copy a crash left behind removed at the next start (the server's own
  files stay). Remote: listing tools over streamable HTTP with the bearer token, and a wrong token
  refused as `InvalidRequest`.
- Runtime changes (`toolsets/tests.rs`): adding a toolset registers it, offers its cached tools
  while it starts, and gives new snapshots its tools but not running sessions; replacing it drops
  the old connection (once the call running on it is dropped), ends that call as unavailable, misses
  the cache, offers the new list, and the old connection can't announce a list any more; removing it
  withdraws its tools, ends its calls, drops it from the admin report, and the name can be added
  again; a stopped host starts nothing. The registry's tests cover registering a toolset added to
  the live configuration and unregistering one, and the dispatcher's cover a call from a session
  that lists a removed toolset (`tool unavailable`) and the next batch using an edited toolset's
  `deadline`.
- The instance host (`toolsets/instances/tests.rs`, with the fake connector of `tests.rs`, on a real
  database and data root): two instances of one stdio plugin each run with their own environment, a
  secret field kept at the instance's own secret path, and their own data directory and cache entry;
  an `mcp` instance is added, edited, and removed through the database, the secret store, the live
  configuration, and the host; an invalid setting is refused at its key and nothing is stored; a
  rename rewrites the agents' globs and moves nothing on disk. `instances/auth.rs` tests the method
  choice (the other methods' settings dropped and their secrets cleared), the rule that another
  server needs the token or password typed again, and when the users' tokens go.
- The import (`toolsets/import/tests.rs`): a stdio table becomes an instance with its `env` as field
  values and its data directory moved; stored servers keep their names and ids and move their
  credentials and users' tokens; a stored server whose name an instance has, or whose spec is
  damaged, stays in the table, is reported at every start, and is imported by the start after the
  name is free; an import that stopped after writing secrets is redone.
- The web tests (`channels/web/tests/toolsets.rs`) cover the pages, including the chosen method's
  fields, the unused credentials deleted, the URL change, and the servers that weren't imported.
- `crates/doozers-core/tests/toolset_oauth.rs`, against a fake authorization server and an MCP
  server whose tools depend on the account: a user signs in, and their tokens are stored, used,
  refreshed, and deleted. With two users signed in, each is offered only the tools their own account
  lists, and no one else gets any. The dispatcher's tests cover calling a per-user toolset's tool,
  which the index doesn't list.
- User toolsets (`toolsets/instances/tests.rs`, with users in the registry): two users each have a
  server called `notes` next to a global `search`, and each user's agent is offered the global tools
  and its owner's `my_notes__…`, never the other's, while a global agent is offered no user's; the
  same name twice for one user (in another case) is refused; a user's instance of a stdio plugin
  runs with its own environment and keeps its secret in the user's own space, which removing it
  deletes; a user's server is refused for plain `http`, loopback, private, and link-local addresses
  at `url` and for `skills`, while an admin's isn't limited; a rename rewrites the owner's agents
  only; a disabled user's instances are disabled with the reason and start again when the user is
  active. The dispatcher's tests call `my_par__run` of two users and the global `par`, each reaching
  its own toolset. `config/tests.rs` covers the live configuration's owner keys.
- The member's web pages (`channels/web/tests/user_toolsets.rs`): a member adds, edits, renames, and
  removes a server on `/mcp-servers`, with `skills` and `insecure` left out of the form and ignored
  when posted, and no other member or admin list shows it, or reaches its pages; the addresses a
  user may not reach are refused on the form at `url`, for a new and an edited server; an instance
  of a stdio plugin is added with the plugin's fields; the OAuth server shows its own callback with
  a copy button, is listed on Connections as `my_notes` beside a shared `notes`, and no one else can
  sign in to it or out of it; and the agent forms have a box for the owner's servers only, which
  saves and loads as `my_notes__*`. The tool picker's tests cover the owner's boxes, and
  `forget/tests.rs` covers the removal of a user's instances (see [Instances](instances.md)).

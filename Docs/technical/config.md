# Configuration

`doozers_core::config` reads and validates `doozers.toml` and every `agents/<agent>/agent.toml`
(PLAN sections 1.1, 7.7, and 11.2). The user-facing reference is
[Configuration](../user/configuration.md).

## Loading

```rust
// The v1 built-ins and the process environment.
let config: Config = Config::load(&data_root)?;
// Explicit built-ins, environment, and doozers binary (tests, or a core built with fewer features).
let options = LoadOptions { builtins, env: &|name| lookup(name), doozers_exe: Some(exe) };
let config: Config = Config::load_with(&data_root, &options)?;
```

`Config::load` runs once, before `doozers serve` builds its runtime; configuration reload is
deferred (D28). It reads files only through `DataRoot` (`config_file`, `secrets_file`,
`agents_dir`), and returns the first problem as a `ConfigError`. Everything else in the core takes
the resulting `Config` and never reads the files again (agent Markdown files are read per turn by
their owners, not here).

The steps:

1. Read `doozers.toml` (UTF-8) and deserialize it into private `Raw*` structs through
   `parse_toml_lenient`. The structs have no `#[serde(deny_unknown_fields)]`: the document goes
   through `serde_ignored` (inside `serde_path_to_error`), so the keys the structs don't have are
   exactly the ones serde skips, and the set of recognized keys can't drift from the types. Each
   skipped key becomes an `UnknownKey` (file, position, full key path) in `Config::unknown_keys`;
   only the outermost key of an unknown table is reported. An instance's `config` and `env` tables
   and `[[routes]]` are raw `toml::Value`s that serde never skips, so they produce none. `auth`
   tables are checked by hand in `instances.rs` (they hold credentials, so serde never sees them)
   and report their own unknown keys through `Ctx::unknown`. `[toolset.<name>]` tables are kept as
   `toml::Value`s too (`RawDoozers.toolset`): one with `url` is set aside
   ([Ignored toolset tables](#ignored-toolset-tables)), and each other one is then deserialized into
   a `ToolsetSpec` the same lenient way, its unknown keys and errors at their full key path.
2. Validate `[core]`. `[owner]` is kept as a `toml::Value` too (`Config::legacy_owner`), because it
   is only imported ([Identity and routing](identity-and-routing.md#stored-users)) and then never
   read. `core.journal_mode` is parsed with `doozers_store::JournalMode::from_str`
   (case-insensitive; `memory` and `off` and anything unknown are errors at `core.journal_mode`) and
   defaults to WAL ([Storage](storage.md#journal-modes)); `Runtime::start` passes it to the store.
   `core.secret_key_file` is joined onto the data root (an absolute path replaces it), defaults to
   `DataRoot::secret_key_file()`, and may not be empty. It's the
   [secret store](secret-store.md#key-file)'s key file. `core.timezone` is looked up with
   `parse_timezone` and is `None` unless set: `message_timezone` uses it for users who set no time
   zone ([Identity and routing](identity-and-routing.md#stored-users)). `core.user_networks` is a
   list of CIDR ranges, each parsed into a `net::Cidr` (an error at `core.user_networks[<index>]`),
   and `CoreConfig::user_addresses()` makes the [address policy](address-policy.md) of instances
   that users create from it.
3. Set up the legacy sources of references ([Secrets](#secrets)): nothing is read yet.
4. Check that instance names are unique within each kind, ignoring ASCII case (macOS file systems
   are case-insensitive by default, so `Libera` and `libera` would share a directory). A provider, a
   channel, an environment, and a toolset may share a name, because each kind has its own
   directories. Then validate each instance into its typed form, resolving the references that an
   import or an environment reads ([Secrets](#secrets)). Ignored toolset tables take no part. A
   toolset goes through `Ctx::toolset`, the same function
   [`validate_toolset`](#validating-one-toolset) uses.
5. Load every agent: each directory in `agents/` not starting with `.` must have a valid name and an
   `agent.toml`. `environments` are checked against the configured environment instances. Models
   aren't checked against providers, which are stored in the database and change while Doozers runs:
   an agent whose model names no provider loads, its page flags the model, and its turns fail with
   the reason ([Registry](registry.md)).
6. Keep `[[routes]]` as written (`Config::legacy_routes`, unvalidated). Routes are stored in the
   database and managed in the web UI; the one-time import of these rules, which validates them, is
   [Identity and Routing](identity-and-routing.md#routing).

`Config::validate_agent(root, id, source)` runs step 5 for one agent that isn't on disk yet: the id
as a directory name, then the same parser and checks as a loaded `agent.toml` (job prompt files in
the agent's directory). It writes nothing; the web UI validates an agent it creates with it before
writing the files
([Web channel](web-channel.md)).

`Config` holds typed, validated values only: `InstanceName`, `AgentId`, `ModelRef`,
`std::time::Duration`, `jiff::tz::TimeZone`, `croner::Cron`, `url::Url`. Defaults are applied during
validation and exported as constants (`DEFAULT_HTTP_LISTEN`, `DEFAULT_MAX_BLOB`,
`DEFAULT_TOOL_DEADLINE`, `DEFAULT_MAX_ITERATIONS_JOBS`, `DEFAULT_MEMORY_CAP`,
`DEFAULT_APPROVAL_TIMEOUT`).

## Errors

`ConfigError` has public fields `file`, `position` (line and column, both from 1), `key` (a
`KeyPath`, root for file-level problems), `reason`, and `source` (an `io::Error` for read failures).
It displays as `<file>:<line>:<column>: <key>: <reason>`, leaving out what isn't known.

- TOML syntax errors use the parser's message and span. The parser's own `Display` is never used,
  because it quotes the source line.
- Type errors come from serde. The document is deserialized through `serde_path_to_error`, which
  tracks the key path, and the `toml` error's span gives the position.
- Semantic errors (a route naming a missing agent, a key that doesn't apply to an instance's shape)
  are raised after deserialization with the key path. `ConfigError::located` then fills in the
  position: on the error path only, the file is parsed again into toml's span-keeping `DeTable`, and
  the key path is walked to the deepest part present (the key of a table entry, or an array item). A
  missing key therefore points at its parent table.

`KeyPath` displays as TOML writes keys: bare keys joined by `.`, other keys quoted, array indexes in
brackets (`toolset.files.skills[1]`, `owner."odd key"`).

## Unknown keys

Configuration files are lenient about keys Doozers doesn't know: `Config::unknown_keys` lists each
as an `UnknownKey { file, position, key }`, displayed as
`<file>:<line>:<column>: unknown key `<key path>` (ignored)`. The position is found with
`error::locate`, as for errors. The list holds the keys of `doozers.toml` in file order, then those
of each `agent.toml`, by agent id and in file order. Only a load that succeeds returns them; an
error in a file, wherever it is, wins over any number of unknown keys, so a typo next to a
wrong-typed key doesn't change the error.

`serde_ignored` reports a key when the derived `Deserialize` skips it, so it covers every typed
table (`[core]`, instance tables and their `sandbox` tables, `agent.toml` and its `[[jobs]]`) and
recognizes exactly what the `Raw*` structs declare. No configuration struct uses
`deny_unknown_fields`. A table serde skips as a whole is one entry (`[cores]` is `cores`, not
`cores.x`). Hand-checked tables report theirs through `Ctx::unknown`: the keys of an `auth` table
next to its method, and of an `oauth` or `basic` table. An `auth` table with no `bearer`, `oauth`,
or (for a toolset) `basic` is still an error for a remote toolset: it isn't an unknown key, and
ignoring it would leave a remote without credentials. For a remote plugin it's an error only when
the `auth` is imported ([Remote plugin credentials](#remote-plugin-credentials)).

A misspelled key leaves its setting at the default. For a few settings the default is the less safe
one: a misspelled `sandbox.network = false` leaves a channel's network open, and a misspelled `ask`
lets the agent call those tools without approval. The user guide tells operators to check the log
for these, and #103 tracks making such defaults secure.

`[[routes]]` stay raw `toml::Value`s here, so `doozers.toml` loading says nothing about them. The
one-time import (`routes::import_rules`) logs each key a rule doesn't have as a warning with its
full path (`routes[0].user`) and imports the rule without it.

An instance's `config` table is opaque to loading. The built-in components check it when they are
built, and are lenient the same way: `AnthropicConfig::from_json`, `OpenAiConfig::from_json` (also
in `models.<id>` tables) and `WebConfig::from_json` (`proxy` included) put unknown keys in their
`unknown_keys` instead of failing. `Registry::from_config` turns the web channel's into
`UnknownKey`s with full paths (`channel.web.config.public_ur`), and the provider import
(`providers::import_tables`, once) turns a provider's (`provider.anthropic.config.modle`), and logs
each once at `warn`; they are not added to `Config::unknown_keys`, which only carries what loading
the files found. A provider's `config` is only the source of its import: afterwards the instance's
settings are in the database ([Instances in the database](instances.md#importing-doozerstoml)).
Out-of-process plugins validate their own `config` in `Configure` and fail only their instance.

`doozers serve` logs the `UnknownKey`s found while loading once, right after the load, at `warn`;
there is no status field for them. The configuration is read only at startup, so later changes (an
agent created or edited in the web UI) log nothing again: `Config::validate_agent` ignores unknown
keys without reporting them.

Text given to `doozers toolset set` and the admin API (`ToolsetSpec::from_toml`) is not a
configuration file read at startup: a key the spec doesn't have, nested ones included, is refused
there, so a typo isn't stored silently.

The hash of an instance's table (`ConfigHash`) covers the table as written, unknown keys included,
so editing one only refreshes the toolset's cached tool list.

## Plugins

A `[<kind>.<name>]` table defines the plugin `<name>` (PLAN sections 7.1 and 11.2), and
`Config::plugins()` lists them as `Plugin { kind, name, component, source, location }`. The list is
the built-ins this core has (`Builtins::names`: the providers and channels in `LoadOptions`, plus
the `mcp` toolset, which is always there) with each replaced by the table of the same name, if there
is one, and every other table:

| Kind        | Location                                                                  |
| ----------- | ------------------------------------------------------------------------- |
| Provider    | `BuiltIn`                                                                 |
| Channel     | `BuiltIn`, `Binary(doozers-channel-<component>)`, or `Remote(address)`    |
| Environment | `Binary(doozers-environment-<component>)`, or `Remote(address)`           |
| Toolset     | `Command(command)` for each `[toolset.<name>]`, and `BuiltIn` for `mcp`   |

A toolset instance of the `mcp` plugin adds no plugin. `Config` keeps the `Builtins` it was loaded
with for this. Names are compared ignoring ASCII case, as the instance names already are. A table
named like a built-in replaces its entry, except a stdio `[toolset.mcp]` table, which is refused:
`mcp` is the plugin of every remote server.

Providers, channels, and toolsets are stored in the database, and the table only defines the plugin:
where it runs, its limits, and the `config` that the first start imports as the instance of the same
name (`config` is ignored after that). Until environments are stored in the database too, an
environment's table also carries the settings of its one instance, so the maps of instances below
are how the rest of the core finds an environment's settings.

`Config::channel_instances` lists the channel instances, one record (name, plugin, component) each.
As loaded it has one per `[channel.<name>]` table, which is what the first start imports. When the
channel host starts it replaces them with the stored instances, and keeps them current while Doozers
runs ([Registry](registry.md#the-running-configuration)). Routes, the scheduler, and the plugin
listing read this list, not the tables, so a channel added in the web UI is known to them at once.

## Instances

Each instance kind has a raw struct with every core-owned key as an `Option`, so validation can tell
"unset" from "default" and reject keys that don't apply to the instance's shape:

| Type                | Shapes (enum)                                                    |
| ------------------- | ---------------------------------------------------------------- |
| `ProviderInstance`  | `ProviderRuntime::{BuiltIn, Plugin(Launch), Remote(RemoteAddress)}`; a built-in's `config` is imported once, and a plugin has none, plus its `deadline` and `concurrency` |
| `ChannelInstance`   | `ChannelRuntime::{BuiltIn, Plugin(Launch), Remote(RemoteAddress)}` |
| `EnvironmentInstance` | `EnvironmentRuntime::{Plugin(Launch), Remote(RemoteAddress)}`  |
| `ToolsetInstance`   | `ToolsetTransport::{Stdio(StdioServer), Http(Remote)}`           |

Component resolution is `Builtins::resolve(kind, component)`: a name in the built-in list for that
kind is `Component::BuiltIn`; anything else is `Component::Plugin` with binary
`doozers-<kind>-<component>` (`plugin_binary`). The built-in list is a parameter, `Builtins`, so the
core can pass the components its Cargo features compiled in; `Builtins::V1` lists every v1 built-in
(`anthropic` and `openai` providers, `web` channel). Finding the binary in `<root>/plugins/` or on
`$PATH` is the plugin host's job, at launch. Only providers, channels, and environments have a
component; an environment has no built-ins, so it always runs `doozers-environment-<component>`.

An `[environment.<name>]` adds `description` (empty unless set), `stop_after` (30 minutes), and
`delete_after` (30 days), parsed with the same duration syntax as `idle_stop` and `approval_timeout`
(`HumanDuration`; zero is an error). With `address`, `sandbox`, `unsandboxed`, and `config` are
errors, and `config` says the plugin's settings live in its own file, because the core sends no
config to a remote environment. Without `address`, `auth` and `insecure` are errors. The sandbox
network default is off for environments (`NetworkGrant::default_for`), since they reach their
runtime over a Unix socket granted with `sandbox.unix`. A `read` grant on the directory of a plugin
binary is accepted, while `write` and `unix` grants there are refused by `BinaryDirs`
(`check_binary_dirs` covers environment plugins too). Every grant must still avoid the data root
except the instance's own data directory, so a binary in `<root>/plugins/` can't be granted for
reading.

A stdio toolset's `command` is required and kept as written (an absolute path or a bare program
name); resolving it on the operator's `$PATH` and adding its install prefix to the sandbox grants
happens at launch (PLAN section 7.10). A table without `command` is an error at `toolset.<name>`.
Every toolset of `doozers.toml` is a stdio one: a remote toolset (`url`) is stored in the database,
and its table in the file is ignored.

A toolset has no component. `component` in a `[toolset.<name>]` table without `url` is an error at
`toolset.<name>.component`, checked on the raw table before it is read as a `ToolsetSpec` (which has
no such key). Such a table used to run a first-party plugin binary named after the component, so the
reason names that binary as the program to set in `command`.

A remote channel, environment, or provider plugin is a `RemoteAddress { url, insecure }`: where the
plugin is and nothing about how to authenticate. A remote toolset is a
`Remote { url, auth, insecure }`, because its credentials are in its spec
([Validating one toolset](#validating-one-toolset)).

Remote URLs (`address`, `url`) are parsed with `url`, must be `http` or `https` with a host and no
credentials, and plain `http` needs `insecure = true` unless the host is `localhost`, `127.0.0.0/8`,
or `::1` (PLAN section 7.6).

The `config` table becomes a `PluginConfig`, a JSON object for `Configure` (PLAN section 7.7). TOML
datetimes become their TOML text; infinite and NaN floats, which JSON can't carry, are errors.

## Remote plugin credentials

The `auth` of a remote channel or environment table (`address` set) is not a setting any more: the
credentials the core connects with are set in the web UI and stored by `doozers_core::plugins`
([Plugin host](plugin-host.md#connection-credentials)). Loading still reads the table, but only to
keep it for the one-time import. `Ctx::keep_legacy_auth` parses it like any `auth` (so its unknown
keys are reported and its references resolved) and keeps the outcome in
`Config::legacy_plugin_auth`, by kind and name, as a
`LegacyAuth { key, auth: Result<Auth, String> }`. A table without `auth` has no entry. A problem in
it (an `auth` with no method, a secret that doesn't exist) isn't a `ConfigError`: it is kept as the
message, which names the key and never a credential. Only the import raises it, so once the import
has run a leftover `auth` whose secret is gone can't stop startup. `auth` on a table with no
`address` is still an error, as for any key that doesn't apply to its shape.

`Plugins::open` imports `legacy_plugin_auth` on the first start, and lists what is left of it on
every later start (`Plugins::ignored_auth`) for `doozers serve` to log
([Secret store](secret-store.md#plugin-credentials)).

## Ignored toolset tables

Remote toolsets are stored in the database and managed in the web UI, the admin RPCs, and
`doozers toolset`; `doozers.toml` keeps the toolsets Doozers runs as a process. A login to the web
UI must not choose a program for Doozers to run, its arguments, environment, or sandbox grants,
while connecting to a remote server runs nothing on the host.

Loading therefore ignores every `[toolset.<name>]` table that has `url`, whatever else it holds
(`doozers::is_remote_toolset`). It isn't deserialized, so nothing in it is checked: a wrong type or
an unknown key inside doesn't stop startup and isn't reported as an unknown key. Each such table
becomes an `IgnoredToolsetTable { file, position, name }`, the position found with `error::locate`
at `toolset.<name>`, and `Config::ignored_toolset_tables` lists them in file order. `doozers serve`
logs one warning for each right after the load, after the unknown keys, at every start (it names the
file, not the position):

```text
doozers.toml: [toolset.github] is ignored: remote toolsets are managed in the web UI (Admin → MCP servers) or with doozers toolset set
```

An ignored table's name isn't part of the unique-name check, and the `Config` doesn't have it, so an
instance of the `mcp` plugin may use the name. Nothing is imported from it: the owner adds each
remote server again on the MCP servers page or with `doozers toolset set`.

## Validating one toolset

Validation of a toolset is separate from reading `doozers.toml`, so the same checks run on a toolset
that comes from elsewhere, such as a spec stored as JSON, against the configuration that is running
now. The pieces, all in `doozers_core::config`:

- `ToolsetSpec`: one toolset as written, with the keys of a `[toolset.<name>]` table (`command`,
  `args`, `env`, `fields`, `url`, `auth`, `insecure`, `deadline`, `idle_stop`, `parallel`, `skills`,
  `sandbox`, `unsandboxed`). Loading deserializes each `[toolset.<name>]` table without `url` into
  it, and `ToolsetSpec::from_json` reads the same keys from JSON; it also serializes. Nothing is
  checked beyond each value's type. `env` and `auth` are raw values that its `Debug` leaves out.
  `sandbox` is a `SandboxSpec`.
- `validate_toolset(name, &spec, &ToolsetContext) -> Result<ToolsetInstance, ToolsetError>`: the
  rules of `Ctx::toolset` (which keys fit a stdio or a remote toolset, `command`, `url`, `env`
  names, `auth`, durations, skill paths, grants against the data root and socket directory,
  credentials taken as values, a reference being an error), then the checks that involve other
  instances: the name against every toolset of the configuration (`toolset_named` finds the clash
  and `name_clash` words it, the message `doozers.toml` gives; a provider or channel of the same
  name is another instance and doesn't clash), and the binary directories (`check_binary_dirs`).
  `ToolsetContext::replacing` names the toolset being edited or renamed: that one instance is left
  out of the name check and of the other instances' grants and directories. `None` adds a toolset,
  so every existing toolset of the name is a clash. The toolset's own name edits it. Its old name
  renames it: the new name must be free, and a change only in case (`github` to `GitHub`) is allowed
  because the old instance is left out.
- `fields` (stdio only): a stdio MCP server has no `Describe`, so its table declares the settings an
  instance has, as `ToolsetField`s keyed by environment variable name (`label`, `help`, `required`,
  `default`, `secret`). `Ctx::fields` turns them into `doozers_types::InstanceField` strings
  (`ToolsetInstance::fields`), refusing a name that isn't a variable name or that Doozers sets, a
  secret with a default, and a required field with one. `Ctx::fill_fields` then drops a declared
  variable whose value is blank (empty, or only whitespace: no value, as in
  `doozers_types::validate_settings`), adds each default that `env` leaves out, and runs
  `validate_settings` over the declared variables in `env`, so a required field with no value is an
  error at `env.<NAME>`. The server gets the variables through its `env` like any other. A remote
  toolset can't have `fields`.
- `ToolsetContext { root, options, config, replacing }`: the data root (with its socket directory),
  the `LoadOptions` (built-ins, `PATH`, the `doozers` binary), the `Config` whose other instances
  the toolset must fit with, and the toolset being replaced, if any. It holds no secrets and no
  environment: a credential in a spec is its value (`RemoteContext` in code).
- `ToolsetError { key, reason }`: `key` is relative to the toolset's table (`env.TOKEN`,
  `sandbox.write[0]`, `skills[1]`), so a form can show the reason next to the field; it is the root
  when the problem is the name or a clash. `Ctx` raises `ConfigError`s at `toolset.<name>.<key>` in
  the file being loaded; `validate_toolset` runs `Ctx` with no file and strips that prefix, so the
  reasons are byte for byte the ones `doozers.toml` loading gives. Like them, they never quote a
  credential.

With one toolset the binary-directory check only reports what involves it: the toolset's own `write`
and `unix` grants against every binary directory (the `doozers` binary, channel plugins, every stdio
server including its own, every toolset's `skills`), and each other instance's grants against this
toolset's server and `skills` directories. The error then names the other instance's key
(`toolset.other.sandbox.write[0]`) in the reason, with an empty `key`. Problems among other
instances that were already there (a binary that appeared in a granted directory after startup) are
not blamed on the toolset being validated, while loading `doozers.toml` still rejects them. `skills`
overlapping a plugin data root (`data/<kind>/`) is checked for the toolset being validated only.

The toolset `InstanceManager` ([Toolsets](toolsets.md#toolset-instances)) is the caller for remote
toolsets, which are instances of the `mcp` plugin. It builds each with `remote_toolset`, which takes
the credentials as values, and adds its own rules: a spec without `url` is refused as an `Invalid`
at `url`. A stdio `[toolset.<name>]` table is only a plugin (`ToolsetPlugin`): its instances are
built by `ToolsetPlugin::instance`, and `Config::toolsets` holds the running instances.

## Secrets

Credentials are in the secret store ([Secret store](secret-store.md)), not in the configuration.
`secrets.toml` and the `{ secret = "name" }` and `{ env = "NAME" }` references of `doozers.toml` are
what is left of the way before it, in `config/legacy.rs`, and exist for the one-time imports and for
the `config` of environments, which have no place in the store yet (issue #238). Loading fails
because of them only for an environment's `config`. `secrets.toml` isn't checked for its mode, its
syntax, or its existence, and is read (by `LegacySecrets`, once, the first time a reference asks)
only to resolve a reference.

A reference is an inline table with exactly one key, `secret` or `env`, whose value is a non-empty
string. The resolver (`Resolver`) is told a `Purpose` for each one it meets and remembers all of
them (`Config::legacy_references`, in file order, which `serve` logs as warnings):

- `Purpose::Import`: resolved. These are a provider's or a channel's `config`, a stdio toolset's
  `env` entry that one of its `fields` declares, a remote plugin's `auth`, and the web channel's
  `proxy.secret`. Each is read by the import of its table, which runs once. A channel's table is
  read at every start until its instance has stopped awaiting its import, which happens when its
  plugin has answered `Describe`.
- `Purpose::Environment`: resolved at every start. This is an environment's `config`. A reference
  that can't be resolved is a load error at its key, as before the references were retired, because
  starting without a registry password only fails later, when an image is pulled.
- `Purpose::Ignored`: not resolved, and the setting is left out. These are a stdio toolset's `env`
  entry that no field declares, and any credential in the spec of a remote toolset (`remote_toolset`
  takes no secrets and no environment).

A reference of an import that has no value is not a load error. `PluginConfig::unresolved` lists it
with its key and the reason (no such secret, an unset variable, a variable that isn't UTF-8, a
reference that names nothing, or "no longer read"), a stdio `env` entry holds the reason in
`TableEnv::value`, and a remote plugin's `auth` is a `Result` in `LegacyAuth`. The import that needs
the value fails with that reason (`ImportError::Unresolved`) before it records anything, so the next
start tries again and no secret is lost. A stdio toolset's import fails only for a reference in a
secret field, because any other reference isn't imported whatever it resolves to. A channel that
awaits its import and whose reference can't be resolved when its plugin answers keeps running on its
table, and `complete_import` logs the reason. A table whose import has run is never asked, so a
reference in it that can't be resolved any more only gets its warning.

The warnings are logged after the channels have started, because only then is it known which
channels still await their import (`Channels::awaiting_import`). `Config::legacy_warnings` makes
them. A reference is still in use (`LegacyReference::in_use`) when it is an environment's or in the
table of a channel that awaits, and its warning says to keep it. The warning for the `secrets.toml`
that exists (`Config::legacy_secrets_file`) advises deleting it only when no channel awaits and no
environment names a secret in it. Doozers never deletes it.

Keeping values out of output:

- Credentials are `Secret`, whose `Debug` and `Display` print `<redacted>`; `Secret::expose` is the
  only way to the value.
- `PluginConfig` remembers the key paths that held references and the values they resolved to. Its
  `Debug` and `redacted()` put `<redacted>` at those paths; only `to_json()`, for `Configure`, has
  the values.
- `scrub(text, &[&Secret])` replaces secret values in text Doozers didn't write but logs or shows: a
  component's `Configure` error (`PluginConfig::scrub`), or a plugin's or MCP server's stderr, with
  the instance's `auth`, `env`, and `PluginConfig::secrets()` values. It makes one pass, taking the
  longest matching value at each position, so overlapping values can't garble the output and an
  inserted `<redacted>` is never matched again. Values shorter than `MIN_SCRUB_LEN` (4 bytes) are
  skipped: replacing every `1` or `443` in a message would garble it, and a value that short
  protects nothing.
- `config`, `auth`, and `env` are deserialized as raw `toml::Value`s and checked by hand, because
  serde's type errors quote the offending value (`invalid type: string "sk-...", expected a map`).
  The same goes for `secrets.toml`, whose errors give only the key and the value's type.
- TOML syntax errors use the parser's message and position, never its `Display`, which quotes the
  source line.

`Config`'s `Debug` output is therefore safe to log. Literal strings in a `config` table are not
secrets as far as Doozers knows; the user guide tells operators to enter credentials in the web UI.

## Sandbox grants

`sandbox` is accepted only where the core launches the process (channel plugins without `address`,
stdio toolsets) and not together with `unsandboxed = true`. It becomes
`Sandbox { unsandboxed, grants: Grants { network, read, write, unix, min_abi } }`, the input the
sandbox trampoline's spec is built from (PLAN section 12):

- `network`: `NetworkGrant::{None, All, TcpPorts(sorted, unique)}`. Unset means the kind's default,
  applied here: `All` for channels, `None` for stdio toolsets. An empty port list is `None`.
- `read`, `write`, `unix`: absolute paths without `..`, normalized lexically (no `.`, repeated or
  trailing separators). `unix` holds socket paths: on Linux any entry also allows `socket(AF_UNIX)`;
  Seatbelt can restrict by path.
- `min_abi`: at least 1; only Linux enforces it.

Every `read`, `write`, and `unix` path is checked against the protected directories: the data root
and the socket directory (which differs from `<root>/run` when socket paths fall back to `$TMPDIR`).
The data root contains the plugin directory `<root>/plugins/`, so plugin binaries there are covered.
A grant is rejected if, in any of its spellings, it is a protected directory, inside one, or
contains one (`Path::starts_with`, so whole components: `/srv/doozers-backup` is not inside
`/srv/doozers`), unless that spelling is inside the instance's own data directory,
`DataRoot::plugin_data_dir(kind, instance)`.

A grant also may not be `core.secret_key_file` or contain it, in any spelling, with no exception for
the own data directory. The data root's message wins when a grant overlaps both.

The spellings of a path are the lexical path and, when it differs, the path with symlinks resolved:
the longest existing ancestor is canonicalized and the rest appended. Protected directories and the
own data directory are expanded the same way (on macOS, `/var` and `/tmp` are symlinks into
`/private`). Limits: the check sees the filesystem at startup. A symlink created or retargeted
afterwards, or a bind mount, can make a granted path lead into the data root; Landlock and Seatbelt
resolve paths again when the sandbox is applied, so the trampoline should re-run the same check on
the spec it receives. `check_grant(root, secret_key_file, kind, instance, path)` exposes the rule
for paths the core adds itself, such as a stdio server's install prefix.

### Binary directories

The "plugin directories" of PLAN section 12.4 are the directories holding binaries Doozers runs. A
plugin that could replace one would run its code at the next launch, possibly unsandboxed or with
another instance's grants, so after every instance is validated the loader collects:

- the directory of the running `doozers` binary, which is also the `sandbox-exec` trampoline
  (`LoadOptions::doozers_exe`, default `std::env::current_exe()`);
- for each launched channel plugin and each stdio toolset, the directory of its binary as found now:
  `discover_plugin(root, kind, component, env)` for channel plugins (`<root>/plugins/`, then each
  absolute `PATH` entry, executable regular files only; PLAN section 7.3), and
  `find_program(command, env)` for a toolset `command` (as given if absolute, else on `PATH`).

Each binary contributes the parent of every spelling of its path, so a symlinked binary protects
both the link's directory and its target's. `write` and `unix` grants overlapping one of these
directories, in either direction, are rejected (`BinaryDirs::check`); `read` grants are allowed,
since the core itself adds a stdio server's install prefix to its read grants (PLAN section 7.10). A
binary that isn't found protects nothing here; the plugin host reports it at launch. The plugin host
and stdio launcher should call `discover_plugin` and `find_program` rather than searching
themselves, so what is launched is what was checked.

Collecting these directories and checking the grants against them is `check_binary_dirs`
(`config/toolset.rs`): loading calls it once with every instance, and `validate_toolset` with one
toolset in focus ([Validating one toolset](#validating-one-toolset)).

## Instance config hash

Every instance carries `config_hash: ConfigHash`, the "hash of the instance config taken before
secrets are resolved" in the tool discovery cache key (PLAN section 7.9). It covers the whole
`[<kind>.<instance>]` table as written, core keys and `config` alike, with references hashed as the
reference (`{ secret = "github" }`), not the value. So changing a secret's value doesn't refresh the
cache, renaming the secret does, and the hash never depends on or reveals a secret.

A toolset can also be hashed from its `ToolsetSpec`, with `ToolsetSpec::config_hash`: the spec is
serialized to a `toml::Table` (unset keys left out, durations as whole milliseconds, so `"5m"` and
`"300s"` hash alike) and hashed the same way. The hash of a spec that has no keys beyond the spec's,
no durations, and values written the way the spec serializes them equals the hash of the
`doozers.toml` table that holds the same keys, so the same toolset keeps its cache key whichever way
it was configured. Loading `doozers.toml` still hashes the table as written, so cache keys of file
toolsets don't change.

The file is parsed a second time as a plain `toml::Table` and each instance's table is hashed with a
canonical encoding, so the hash is the same for every way of writing the same TOML value: key order,
inline versus standard tables, dotted keys, quoting, comments, whitespace, and number spelling.
Version 1 of the algorithm is SHA-256 (`sha2`) over the domain tag `doozers-config-hash-v1\n`
followed by:

| Value    | Encoding                                                                   |
| -------- | -------------------------------------------------------------------------- |
| string   | `s`, byte length (u64 LE), UTF-8 bytes                                     |
| integer  | `i`, i64 LE                                                                |
| float    | `f`, IEEE 754 bits (u64 LE); `-0.0` as `0.0`, every NaN as `0x7ff8000000000000` |
| boolean  | `b`, one byte 0 or 1                                                       |
| datetime | `d`, then its TOML text as a string                                        |
| array    | `a`, item count (u64 LE), each item                                        |
| table    | `t`, entry count (u64 LE), then each entry in byte order of keys: key as a string, value |

Every value starts with a type tag and every variable-length part with its length, so different
values can't encode to the same bytes. Keys are sorted explicitly, since `toml::Table` keeps
insertion order if any crate in the build enables toml's `preserve_order`. Two pinned test vectors,
computed independently from this table, guard the algorithm; changing it needs a new domain tag.
`ConfigHash` displays as 64 lowercase hex digits.

## Values

| Value       | Parser                     | Notes                                               |
| ----------- | -------------------------- | --------------------------------------------------- |
| Names       | `is_valid_name`            | `[a-zA-Z0-9-]+`; instances, components, agents, jobs |
| Durations   | `parse_duration`           | `<int><unit>` parts, units `ms s m h d`; a small hand-written parser, so errors can say exactly what is expected |
| Sizes       | `parse_size`               | integer bytes, or `<int>[ ]<B/KiB/MiB/GiB>`         |
| Models      | `ModelRef: FromStr`        | split at the first `/`; the provider must be a valid instance name |
| Time zones  | `jiff::tz::TimeZone::get`  | the system tzdb, else the copy bundled by jiff's `tzdb-bundle-always` (containers often lack `/usr/share/zoneinfo`) |
| Cron        | `croner`                   | five fields only (seconds and years disallowed)     |
| Identities  | `Identity::new`            | `<namespace>:<id>`; the namespace may contain `:`, so matching compares the whole string |

`parse_duration` and `parse_size` live in `doozers_types`, and the serde types `HumanDuration` and
`ByteSize` built on them in `doozers_plugin_sdk::config` (which re-exports the two functions), so
plugins parse their own `config` tables the same way. The `byte_size` and `duration` instance fields
([Protocols](protocols.md)) accept what they accept.

## v1 choices

- Users are stored in the database (PLAN section 1.1): there is no `[roles]`, no `users/`, no
  `unknown_senders`, no route `user`, and no job `deliver_to` (every job delivers to the owner);
  those keys are rejected as unknown. `ask_to = "deliver_to"` keeps PLAN's spelling and means the
  owner. `[owner]` is not part of the loaded configuration: `Config::legacy_owner` holds it as
  written until `Users::open` imports it once, and an `[owner]` problem is an import error, not a
  config error.
- `prompt_file` must exist at startup, so a typo shows up then rather than at the first run.

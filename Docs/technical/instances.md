# Instances in the database

An instance is one configured copy of a plugin: the provider `ollama` that runs the `openai` plugin
against a local server, for example. Instances are rows of `instances` that admins add, edit, and
remove in the web UI while Doozers runs (PLAN sections 7.2 and 11.2). `doozers_core::instances`
holds the one object that changes them, `InstanceManager<H>`, generic over the kind of instance by
its `InstanceHost`. Providers (`providers::ProviderHost`), toolsets
(`toolsets::instances::ToolsetInstanceHost`), and channels (`channels::ChannelHost`,
[below](#channel-instances)) are kinds of it.

## The row

`doozers-store` keeps the plugin, the settings, and the times of each instance in the `instances`
row that gives it an id ([Storage](storage.md#instances)). The settings are a JSON object of
everything that isn't a secret. The store checks nothing about it: the core does.

The plugin says what the settings are. `InstanceHost::fields(plugin)` returns its `InstanceField`s,
the same list a form is built from and `validate_settings` checks (PLAN section 8.2). For a provider
they come from the built-in component (`providers::instance_fields`).

## Settings the fields don't hold

A plugin can keep settings of its own beside its fields: `InstanceHost::extra_keys(plugin)` lists
the top-level keys. The manager passes them through as given, leaves them out of
`validate_settings`, and leaves the check to the plugin's own parser (`InstanceHost::check`). The
OpenAI-compatible provider's `models` is one: a table of model ids to settings of their own, which
no field type can hold. Keeping it out of the declared fields means no instance is disabled only
because it has `models`, and an invalid `models` is refused when the form is saved, with the
parser's message (`models.<id>.max_tokens must be a positive integer`).

## Secrets

A field marked `secret` isn't in the row. Its value is in the secret store at `instances/<id>/<key>`
([Secret store](secret-store.md#instance-secrets)). A string is stored as its text and a table of
strings (HTTP headers) as the JSON text of the table. `instances::settings` splits typed values into
the row's settings and the secrets, and puts the secrets back in place when the instance is built,
with the paths that hold secrets, which `PluginConfig` redacts in anything shown or logged.

Values are write-only. A page asks `SecretProvider::metadata` whether each secret field has a value
and shows only that. An edit that leaves a secret blank keeps the stored value. An edit can also
name secrets to clear. A refused change stores no secret, and a row that fails to be written puts
the secrets back as they were.

## Changes

A change starts with the checks of step 1, made without the lock. One async lock spans the rest:

1. Let the host adjust the settings (`InstanceHost::adjust`), for a plugin whose settings depend on
   each other: a toolset of the `mcp` plugin drops the credentials of the authentication methods it
   doesn't use and puts their secrets in `Settings::clear`. Then validate the settings: the fields'
   types and requirements, then the host's check, which for a provider builds the provider from the
   settings and drops it. A refusal is an `InstanceError::Invalid` with the key, and nothing is
   written. Then the host's `check_saved`, for what waits on the network: a user's provider's
   `base_url` is looked up here. It runs before the lock is taken, and an add or an edit that fails
   it is stored and shown disabled with the reason, without starting. An edit that finds the
   instance changed when it takes the lock is `Stale`.
2. Write the secrets that changed.
3. Write the row. `instance_update` takes the `updated_at` the form was loaded with, and fails with
   `Stale` if it has moved. A failure puts the secrets back.
4. Start the instance in the host, replacing the one that runs. The registry gets a provider with a
   new generation, so the cache of its model list isn't reused.

`add` creates the row first, because the secret paths hold its id, and takes it back if storing a
secret fails: it removes the row, or, if the add adopted a row that only named the instance (one
with history), gives that row back as it was (`Store::instance_unmanage`), so the history stays with
the name. `remove` writes the tombstone, stops the instance, deletes every secret under
`instances/<id>`, and calls the host's `removed`, which deletes what the host kept elsewhere (a
toolset's data directory, its sandbox spec, and its users' tokens). `restart` validates and starts
the stored instance again, and `restart_plugin` does that for every instance of a plugin.

The lock is held across the host's `start`, which keeps what runs the same as what is stored. A
provider starts in the time it takes to build an HTTP client, and a start never looks a host name
up: the address policy checks what a name resolves to each time the provider connects. A kind whose
instances take longer to start returns from `start` once the instance is launched and reports what
follows through `InstanceHost::status` (`Starting`, then `Running`, `BackingOff`, or `Failed`), and
queues a change to an instance that is still launching behind the launch, so the lock is never held
for a launch.

The names are valid instance names, and `new` is reserved because it is the address of the form for
a new instance. They are unique among the live instances of a kind ignoring case, which the store
enforces.

## Renaming

`InstanceManager::rename` changes an instance's name and everything that refers to it by name, in
the steps of [Instance rename](instance-rename.md#renaming-a-stored-instance). The row is renamed,
and the rows that refer to its id (usage history, messages) and its secrets stay with it.
`InstanceHost::rewrite_references` rewrites the agents' files: for a provider, the
`<name>/<model id>` of `models`, `compaction_model`, and each job's `model`, and for a toolset, the
leading `<name>__` of the globs in `tools` and `ask`, which it refuses to do for a glob that matches
the tools without starting with `<name>__`. `rename_preview` runs the checks and lists the agents
that would change, for the page that asks the admin or the owner to confirm.

## Instances users own

A row's `owner` is the user who created the instance, and none for a global one.
`InstanceManager::owned_by(&user)` has the manager's operations over one user's instances
(`OwnedInstances`), under the same lock as the admin's. A name is looked up among the instances of
its owner only, so a user's `ollama` and the global `ollama` are two instances. A host that doesn't
allow user instances (`InstanceHost::allows_user_instances`) refuses to add one. What a kind does
with them is in its own page, such as [User toolsets](toolsets.md#user-toolsets).

Forgetting a user removes their instances. Every manager is a `UserInstances` (`kind`,
`names_owned_by`, and `remove_owned_by`), and `ForgetOptions::instances` lists the managers of the
kinds users can own, except the model providers, which have a step of their own. The removal's
instance step ([Storage](storage.md#forgetting-a-user)) asks each manager to remove each instance
the user owns, which stops it and deletes its secrets and data, and then calls
`Store::instances_forget_user` for the manager's kind. That call turns every row of the user's that
is still live into a tombstone with no settings, clears the owner of every row, and names each row
`my:<name>`, which no live instance can have because names never contain `:`. The usage history that
refers to an instance by id then says it was a user's, and no one's. An instance that its manager
refuses to remove (one of a locked plugin) is logged and skipped, so it can't keep the user from
being removed. An instance that is already gone, and a second call, change nothing, so a removal
that failed halfway finds its work again.

## Admin oversight

An admin lists, disables, enables, and deletes the instances users own, and never sees their
secrets. The operations are the owner's own, taken on the owner's behalf:

- **Listing.** `InstanceManager::list_user_instances` gives every owned instance of the kind by
  owner and name, as an `InstanceView`. A view holds no secret value, only which secret fields have
  one stored. The admin pages show the owner, the plugin, and the state, and none of the settings,
  and a channel's status (its pairing challenge, QR code, and address) isn't read for them.
- **Disabling.** `OwnedInstances::set_admin_disabled(name, disabled)` sets
  `instances.admin_disabled` (`Store::instance_admin_disabled_set`) and loads the instance again,
  under the manager's lock. `try_load` refuses an instance whose flag is set with the reason
  `ADMIN_DISABLED` ("An admin disabled it"), after the owner checks, so the host is told it is
  disabled like any other: a user's provider says so in the registry, so a `my:` model fails with
  the reason, a toolset's tools leave the index, and a channel is stopped and keeps its routes. The
  owner's page shows the state `disabled` with that reason.
- **The owner can't undo it.** Every way an instance starts goes through `try_load` or `run`: the
  start of Doozers, a restart (also of every instance of a plugin), and `sync_owners`. An edit from
  the owner stores its settings and then runs with `ADMIN_DISABLED` as the refusal, so the instance
  stays disabled with the new values. Only `set_admin_disabled(name, false)` clears the flag and
  starts it. The flag is in the database, so it holds across a restart. The flag guards one row, not
  the owner: the owner can still remove a disabled instance and add another under the same name,
  which starts normally. Only disabling the user stops that, because they can't sign in.
- **Deleting** is `OwnedInstances::remove`, so everything the owner's own removal does happens: the
  host stops the instance, a remote plugin is told to forget it (`stop_removed`, or `forget_stopped`
  when it wasn't running), a channel's routes and the identities linked through it are deleted, and
  the secrets and data go. The removal clears the flag with the settings.
- **A global instance is never found.** The operations look a name up among the owner's instances,
  and the store refuses the flag on a global one.

The web pages call the manager through `AdminInstances`, which every manager implements, so one set
of handlers serves the three kinds
([Users' instances for admins](web-channel.md#users-instances-for-admins)).

## Disabled instances

`InstanceManager::start` goes through the stored instances as a change would and starts the ones
that pass. One that doesn't is disabled with the reason:

- its plugin isn't in `doozers.toml` and isn't built in, or isn't in this build;
- its settings no longer validate, or the provider can't be built from them;
- its secrets can't be read.

A disabled instance keeps its row and secrets. Its page says why, and it is stopped in the host,
which tells the core why: a provider's reason goes to the registry
(`Registry::set_provider_disabled`), so a turn on one of its models fails with "the provider `x` is
disabled: …". Startup never fails on a stored instance. Restoring the plugin and restarting Doozers,
or pressing Restart on its page, starts it again. An admin can delete it, and can't edit it while
its plugin is missing, because there are no fields to build the form from.

## The host

`InstanceHost` is what a kind of instance needs from the core:

| Method                      | Provider                                                          |
| --------------------------- | ----------------------------------------------------------------- |
| `plugins`, `fields`         | The built-ins and the `[provider.<name>]` tables of `doozers.toml`; a provider plugin's fields are what its `Describe` declared |
| `extra_keys`                | `models` for `openai`                                             |
| `check`                     | Builds a built-in provider from the settings; a provider plugin checks its own when it is configured |
| `refused_key`               | `models` when the provider's parser refuses the `models` setting, so the form shows the reason in that section |
| `start(id, candidate)`      | Registers a built-in provider in the registry with the settings it was built from; for a provider plugin, supervises it in the plugin host, which registers its provider once the plugin is up |
| `stop(id, name)`, `disabled(id, name, reason)` | Unregisters it, and stops its plugin; `disabled` also records the reason, in the same step |
| `status(id)`                | A provider plugin's supervision; nothing for a built-in, whose status is the manager's record of the last start |
| `starts_later(plugin)`, `deferred(id, owner, name)` | A provider plugin's instances until the plugin host is bound |
| `refresh(plugin)`           | Asks a provider plugin what its settings are, once for each binary or address; nothing for a built-in |
| `retry(plugin)`             | Forgets a failed ask of a provider plugin                         |
| `locked(plugin)`            | Nothing: any provider can be removed or renamed                   |
| `removed(id)`               | Deletes a provider plugin instance's data directory, pid file, sandbox spec, and `Describe` cache entry; nothing for a built-in |

A built-in provider is a client of an HTTP API, so starting one launches nothing. A toolset's host
(`toolsets::instances::ToolsetInstanceHost`) adds the instance to the live configuration and to the
`ToolsetHost`, which launches a stdio server or connects to a remote one and reports its state
through `status` ([Toolsets](toolsets.md#toolset-instances)). It uses the two hooks that a built-in
provider doesn't: `adjust` and `changed`. A channel puts its process or remote connection here too,
and so does a provider plugin ([Provider plugins](providers.md#provider-plugins)). What runs keeps
changing, so `status` lets the host report it. `InstanceStatus` is `Running`, `Starting`,
`BackingOff { until, error }`, `Failed(error)`, or `Disabled(reason)`. A kind whose plugins say what
their settings are by being asked (a launched plugin's `Describe`) asks in `refresh`, which the
manager calls before it reads the fields to add or start an instance, and which a form for a new
instance calls first (`InstanceManager::refresh`). A host that remembers a failed ask for a moment
forgets it in `retry`, which a restart of one instance or of a plugin's instances calls first. A
page asks `InstanceManager::locked(plugin)` why an instance can't be removed or renamed, to leave
out those buttons and say why.

### Starting later

A host whose instances run in something that doesn't exist yet when `InstanceManager::start` runs
says so in `InstanceHost::starts_later(plugin)`. The provider plugins' instances are such: they run
in the plugin host, which `serve` makes after the runtime. `start` leaves those rows out, records
them as `Starting`, and tells the host about each one with `deferred(id, owner, name)`, which the
provider host answers by telling the registry the instance's plugin is starting, so a model on it
says that and isn't unknown. A turn that runs before then fails with that reason. So `serve` runs
its turns on a `HeldRunner` ([Sessions](sessions.md#holding-turns)), which a message queued before a
restart and a job that is due at startup go through as well, and opens it once the plugin host is
bound, the instances are started, and every plugin has had its first launch attempt.
`start_deferred` starts the left-out instances, as `start` does, once the host is bound, and does
nothing when none waited. It never fails: an instance that can't start is disabled with the reason.
The instances added after that start at once.

An instance the manager would refuse whatever its plugin does (a user's instance whose owner is
disabled, or that an admin disabled) isn't left out: `start` disables it at once, with the reason,
so it never shows as starting. Until the host is ready, `sync_owners` leaves the user instances of
its plugins alone, and `start_deferred` ends by catching up with the owners, so an owner who was
enabled in the meantime gets the instance as soon as the host is ready.

## Importing doozers.toml

On the first start each `[provider.<name>]` table becomes the global instance `<name>` of the plugin
`<name>` (`providers::import_tables`, called by `Runtime::start` before the manager starts). Names
stay the same, so agents' models, usage history, and routes don't change.

- The table's `config` is split by the plugin's fields. The values of the secret fields (`api_key`,
  `headers`) are written to the secret store at the new instance's paths, from `secrets.toml`, the
  environment, or the text of the table: the configuration has resolved the references already. The
  rest, including `models`, is the row's settings.
- A reference outside the secret fields (`base_url = { env = "…" }`) isn't imported. Its resolved
  value would be plain text in the row, so the instance lacks the setting, and a warning names the
  key and says to enter it on the Model providers page.
- A key the provider doesn't declare isn't imported, and is logged like any unknown key of
  `doozers.toml`. A key it ignores inside `models` is kept with the table and logged the same way.
- The rows come from `ensure_instance`, so the placeholder row that carries a name's history is the
  instance's row. Whatever an interrupted start left under the instance's secret paths is deleted,
  then the secrets are written before the rows and the marker (`instances_imported`), which one
  transaction stores. A start that stops in between redoes the import.
- A table whose component isn't in this build isn't imported, and is logged.

The marker makes the import run once. On every later start `Runtime::ignored_provider_config` lists
the tables that still have a `config`, and `serve` logs a warning for each. The tables themselves
stay, because a `[provider.<name>]` table defines the plugin `<name>`. A `{ secret }` or `{ env }`
reference in an ignored `config` is ignored too, and never fails loading: `serve` logs a warning for
it ([Configuration](config.md#secrets)).

Each stdio `[toolset.<name>]` table is imported the same way, as the instance `<name>` of the plugin
`<name>`, and the remote MCP servers stored in the `toolsets` table become instances of the built-in
`mcp` plugin on every start until none is left. What an import moves, and the stored servers that
stay because an instance has their name, is in [Toolsets](toolsets.md#import).

## Channel instances

`channels::ChannelHost` is the `InstanceHost` of channels. An instance runs by being supervised in
the [plugin host](plugin-host.md#supervision-by-key) under its id, and `start(id, candidate)`
returns once the instance is queued: the launch is the supervisor's, `status(id)` reports it
(`Starting`, `Running`, `BackingOff { until, error }`, `Failed`), and a change to an instance that
is still launching waits for the old plugin's stop, so two copies never share a data directory.

- **The plugin is a table.** A plugin is the `[channel.<name>]` table of `doozers.toml`, which says
  where it runs (`component`, `address`), its sandbox, and the limits it puts on its instances.
  `web` is built in. `plugins()` lists the tables, and `locked("web")` makes the web channel
  un-removable and un-renamable. It is the one instance of `web`, created by the import from the
  `[channel.web]` table, and `check` refuses a second.
- **Fields come from `Describe`.** `refresh(plugin)` asks a launched plugin once per binary (and a
  remote plugin once per address) what its settings are, through
  `PluginHost::describe_channel_plugin`, and keeps the answer. The plugin host starts the plugin
  with `Describe` only, no `Configure`, and stops it again; for a remote plugin it connects and
  closes. A failed ask is remembered for 5 seconds, so the instances of one broken plugin that start
  together don't each wait for it, and `retry(plugin)` forgets it. A plugin that can't be asked now
  keeps the instances that run with the settings it declared before (`last_plugin` in the
  [Describe cache](plugin-host.md#the-describe-cache)). A plugin that declares no settings
  (`instance_fields` in `Describe`) can't have instances.
- **Core settings are a group.** `core_fields` adds the group `core`, which the plugin never sees:
  `core.unknown_senders`, `core.max_blob`, `core.deadline`, and `core.concurrency`. The group is
  named so that it can't clash with a plugin's own `max_blob` (discord and whatsapp declare one).
  The last three can't exceed the table's `max_blob`, `deadline`, and `concurrency`.
  `core.unknown_senders` has one choice, `disabled`: a message from a sender who is nobody's
  identity is dropped and logged. Nothing reads the value yet, because pairing and open senders
  aren't built.
- **Remote plugins serve an instance for each connection.** `check` has no limit on the instances of
  a remote plugin. Each instance has its own supervisor, which opens a connection with the
  instance's `Configure`, and the SDK's remote server builds a channel for each connection
  ([Plugin host](plugin-host.md#one-connection-for-each-instance)). `start` reads the instance's key
  from its row and passes it down, and a remote plugin keeps the instance's state under it. A
  settings change closes that instance's connection and drops its channel, and the state stays for
  the next one. The other instances keep working. One server holds every connected instance's
  secrets, so users who don't trust each other need launched plugins.
- **Removing** stops the supervisor and plugin (`stop_removed`, which tells a connected remote
  plugin to forget the instance's state), unregisters the channel, and then `removed(id)` deletes
  what the plugin host kept under the id: the data directory, pid file, sandbox spec, and `Describe`
  cache entry. The secrets are deleted by the manager. An instance that isn't running when it is
  removed (its owner is disabled, or it failed to start) has no connection to send the forget on, so
  the manager builds its candidate before the removal clears its settings and, for a host that
  `forgets_stopped`, passes it to `forget_stopped` after `stop_removed`. `ChannelHost` hands it to
  `PluginHost::forget_channel`, which connects to the remote plugin once, configures the instance,
  sends `Shutdown { forget: true }`, and disconnects. It is best effort like the other: a plugin
  that can't be reached leaves the state for its own sweep.
- **Disabled** instances are stopped, stay listed in the running configuration
  (`LiveConfig::set_channel_instance`), and so stay valid in routes, with the reason in
  `status(id)`. A plugin that is gone from `doozers.toml` disables its instances.
- **Renaming** rewrites nothing: sessions, routes, and the rest refer to the id, and agents refer to
  a channel nowhere (`rewrite_references` finds nothing). The running configuration and the session
  manager's name for the instance change with the restart the rename does.

A restart or a change of the plugin's connection credentials goes through the manager
(`restart_plugin`), so an instance that was disabled for want of an answer from its plugin is tried
again, and one that waits for its import is relaunched at once. `PluginRestarts` is what
`Plugins::reconnect_through` holds: it does that for channels and provider plugins and leaves
environments to the plugin host.

### User channels

`ChannelHost` says a user may have channel instances (`allows_user_instances`), of every plugin but
`web`: `check` refuses a user's instance of the built-in plugin. A member's pages go through
`InstanceManager::owned_by(user)`, so a handler can't reach another owner's instances, and the
manager keeps a user's secrets at `users/<user>/instances/<id>/<field>`.

- **Names.** A user's channel is `<owner>:<name>` in the running configuration (`LiveConfig`'s
  `channel_instances`), the plugin host's wiring, the session manager, the routes, and the rows that
  name it ([Identity and routing](identity-and-routing.md#a-users-channel)). `ChannelHost::key_name`
  makes it from the owner and the name the manager passes each hook, so `stop`, `disabled`, and
  `start` act on the right channel when a user and an admin have an instance called `libera`. The
  plugin's `Configure` gets that name as its label.
- **Limits.** The plugin's table caps `core.max_blob`, `core.deadline`, and `core.concurrency` for a
  user's instance as for any. The address policy of `[core] user_networks`
  ([Address policy](address-policy.md)) doesn't apply to a user's channel, and nothing else limits
  the addresses it connects to. The core makes no connection for a channel, a launched plugin's
  sandbox can limit ports but not addresses, and a remote plugin connects from its own machine. A
  member can point a channel's server setting at an address the plugin's machine can reach, such as
  a loopback or LAN address. [Issue #243](https://github.com/jennings/doozers/issues/243) tracks it.
- **Owners that can't be served.** `InstanceHost::owner_unavailable(owner)` gives the reason a
  user's instances can't run: `ChannelHost` and `ProviderHost` say "its owner is disabled" (or
  doesn't exist). The manager doesn't start such an instance, shows it disabled with that reason,
  and remembers it in `owner_stopped`. `Runtime` spawns a task for the channel manager and one for
  the provider manager (`follow_owners`) that calls `InstanceManager::sync_owners` each time the
  users change (`UserList::subscribe`): it loads again every user instance whose owner's state no
  longer matches `owner_stopped`, so disabling a user stops their channels and the plugins of their
  providers, enabling them starts both again, and nothing else is touched. The provider manager
  starts after the users are loaded, since the users say whose instances can run.
- **Removing.** `stop_removed` deletes the instance's routes (`routes_remove_instance`) as well as
  disconnecting it, so a tombstone's name never keeps a route that a later channel of that name
  would match. The manager deletes the secrets, and `removed` the files, as for any instance.
  Removing a user calls this for each of their channels ([Storage](storage.md#forgetting-a-user)).

### Importing the channel tables

On the first start each `[channel.<name>]` table becomes the global instance `<name>` of the plugin
`<name>` (`channels::import_tables`, called by `Runtime::start_channels`). Names stay the same, so
routes, sessions, usage, and the identities of its users don't change.

Only the plugin can say which of a table's `config` settings are secrets (the `secret` fields of its
`Describe`), so the import doesn't split the table itself, and never writes `config` to the database
as it is: no secret lands in a row as plain text. Each table other than `[channel.web]` becomes an
instance *awaiting its import*:

- The row has the table's name and plugin, no settings, and no secrets. The store marks it
  (`instances_awaiting_import`, set in the same transaction as the rows and the `instances_imported`
  marker), and the table's `config` stays what it is in `doozers.toml`.
- Instead of validating it, the manager starts it through `InstanceHost::start_awaiting`.
  `ChannelHost` starts it in the plugin host with the table as it is, `config` included, as Doozers
  did before channels were instances. The instance is supervised like any other, whether or not its
  plugin can be asked: a plugin that isn't installed, can't be sandboxed, a remote plugin with no
  credentials yet, or one that crashes at launch shows up as backing off or failed in the Channels
  pages and `doozers status`, with the error, and is retried with the instance's backoff. A restart
  on the page, or a change of the plugin's credentials, relaunches it at once.
- The plugin host awaits a hook with the plugin's `Describe` each time the instance comes up, before
  the launch counts as done (`PluginHost::start_channel`'s `described`). The hook records the answer
  for the plugin (`record_channel_plugin`, so asking again starts nothing), and completes the import
  (`channels::complete_import`): the plugin's fields split `config` as for
  [providers](#importing-doozerstoml), the values of its secret fields go to the secret store at
  `instances/<id>/…`, a reference outside the secret fields isn't imported, and a key the plugin
  doesn't declare isn't imported (each is logged). The rest is stored as the instance's settings and
  the marker is deleted, in one transaction (`instance_import_complete`). The instance keeps
  running, as its settings are what it was launched with. A start after that validates it from the
  database like any instance.
- A plugin that answers but can't have its settings imported (it declares none, or they clash with
  the core's) leaves the instance awaiting and running on its table, with a warning at every launch.
  An edit of the instance's settings, which needs the plugin's fields anyway, ends the wait too:
  what an admin saved is the instance's settings.
- A table with no `config` goes through the same steps, and its import stores no settings.
- The web channel's `config` (`public_url`, `proxy`) stays in `doozers.toml` and is read at startup.
  Only its instance, which has no settings and doesn't wait, is in the database.
- The files of each instance move from its name to its id, before the rows are stored:
  `data/channel/<name>/`, `run/pids/channel/<name>.pid`, and the `Describe` cache entry. The sandbox
  spec is deleted, because every launch writes it. Each moves aside under `.moving-<id>` first, so a
  name that is another instance's id (an instance called `3`) can't collide, and a start that
  stopped halfway finishes the moves the next time. Something already at an id's path stays, and the
  old files wait under the staging name, with a warning.

Once an instance has its settings, `config` of its table is ignored, and `Channels::ignored_config`
lists the tables that still have one, for a warning at every start. An instance that is still
awaiting its import isn't listed: its `config` is still read. Remove it from `doozers.toml` once the
import is done.

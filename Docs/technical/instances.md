# Instances in the database

An instance is one configured copy of a plugin: the provider `ollama` that runs the `openai` plugin
against a local server, for example. Instances are rows of `instances` that admins add, edit, and
remove in the web UI while Doozers runs (PLAN sections 7.2 and 11.2). `doozers_core::instances`
holds the one object that changes them, `InstanceManager<H>`, generic over the kind of instance by
its `InstanceHost`. Providers (`providers::ProviderHost`) and toolsets
(`toolsets::instances::ToolsetInstanceHost`) are kinds of it, and channels reuse it.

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

One async lock spans each change:

1. Let the host adjust the settings (`InstanceHost::adjust`), for a plugin whose settings depend on
   each other: a toolset of the `mcp` plugin drops the credentials of the authentication methods it
   doesn't use and puts their secrets in `Settings::clear`. Then validate the settings: the fields'
   types and requirements, then the host's check, which for a provider builds the provider from the
   settings and drops it. A refusal is an `InstanceError::Invalid` with the key, and nothing is
   written.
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
provider starts in the time it takes to build an HTTP client. A kind whose instances take longer to
start returns from `start` once the instance is launched and reports what follows through
`InstanceHost::status` (`Starting`, then `Running`, `BackingOff`, or `Failed`), and queues a change
to an instance that is still launching behind the launch, so the lock is never held for a launch.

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
that would change, for the page that asks the admin to confirm.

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
| `plugins`, `fields`         | The built-ins and the `[provider.<name>]` tables of `doozers.toml` |
| `extra_keys`                | `models` for `openai`                                             |
| `check`                     | Builds the provider from the settings                             |
| `refused_key`               | `models` when the provider's parser refuses the `models` setting, so the form shows the reason in that section |
| `start(id, candidate)`      | Registers it in the registry with the settings it was built from  |
| `stop(id, name)`, `disabled(id, name, reason)` | Unregisters it; `disabled` also records the reason, in the same step |
| `status(id)`                | Nothing: the manager's record of the last start is the status     |
| `refresh(plugin)`           | Nothing: a provider's fields are compiled in                      |
| `retry(plugin)`             | Nothing: there is nothing to ask                                  |
| `locked(plugin)`            | Nothing: any provider can be removed or renamed                   |
| `removed(id)`               | Nothing: a provider keeps no files                                |

A provider is a client of an HTTP API, so starting one launches nothing. A toolset's host
(`toolsets::instances::ToolsetInstanceHost`) adds the instance to the live configuration and to the
`ToolsetHost`, which launches a stdio server or connects to a remote one and reports its state
through `status` ([Toolsets](toolsets.md#toolset-instances)). It uses the two hooks that a provider
doesn't: `adjust` and `changed`. A channel puts its process or remote connection here too. What runs
keeps changing, so `status` lets the host report it. `InstanceStatus` is `Running`, `Starting`,
`BackingOff { until, error }`, `Failed(error)`, or `Disabled(reason)`. A kind whose plugins say what
their settings are by being asked (a launched plugin's `Describe`) asks in `refresh`, which the
manager calls before it reads the fields to add or start an instance, and which a form for a new
instance calls first (`InstanceManager::refresh`). A host that remembers a failed ask for a moment
forgets it in `retry`, which a restart of one instance or of a plugin's instances calls first.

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
reference in an ignored `config` that can't be resolved still fails loading the configuration, until
the references are removed ([#229](https://github.com/jennings/doozers/issues/229)).

Each stdio `[toolset.<name>]` table is imported the same way, as the instance `<name>` of the plugin
`<name>`, and the remote MCP servers stored in the `toolsets` table become instances of the built-in
`mcp` plugin on every start until none is left. What an import moves, and the stored servers that
stay because an instance has their name, is in [Toolsets](toolsets.md#import).

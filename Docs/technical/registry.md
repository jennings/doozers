# Registry and startup

`doozers_core::registry` maps configured instance names to the trait objects that serve them (PLAN
sections 4.1, 7.2, and 13.3), and holds the prefixed tool index, the per-agent skill index, and
model resolution. `doozers_core::runtime` builds it at startup together with the stores.

## Startup

`Runtime::start(root, Arc<Config>)` runs after the configuration is loaded and the sandbox host
check has run ([The `doozers` Binary](daemon.md#doozers-serve-lifecycle)):

1. Open the database, `data/doozers.db` (`doozers_store::Store::open_with`, which migrates it) in
   the configured `[core] journal_mode`, with the pre-migration backup hook
   ([Storage](storage.md#journal-modes)).
2. Open the blob store, `data/blobs` (`BlobStore::open`).
3. `MemoryDbs::new(root, journal_mode)`, the registry of the per-agent memory databases
   (`agents/<agent>/memory.db`). Nothing is opened here: each database opens on first use, in the
   same journal mode ([Skills and Memory](skills-and-memory.md#memorydbs)).
4. `Registry::from_config(root, config)`, which builds the built-in channels.
5. Import the `[provider.<name>]` tables of `doozers.toml` as provider instances if that never
   happened ([Instances in the database](instances.md#importing-doozerstoml)), then start the
   `InstanceManager<ProviderHost>`, which registers every stored provider. `media` is a
   `doozers_core::blobs::BlobMedia` over the blob store, which the providers read attachments from.

`serve` then registers the toolsets (the [toolset host](toolsets.md#lifecycle)) and calls
`Registry::log_summary()`: one `instance not started` line per pending instance, then
`registry ready` with the counts of providers, channels, toolsets, tools, and pending instances.

`Runtime` is `Clone` and holds `root`, `store`, `memory_dbs`, `blobs`, `registry: Arc<Registry>`,
`outbox` (built here, its sender started by `start_outbox`; [Outbox](outbox.md)), and `workspaces`
(the [workspace service](environments.md); `start` settles what the previous process left with
`Workspaces::recover`, and its sweep starts with `start_workspace_sweep`). Errors are a `StartError`
(`Store`, `Blobs`, `Registry`, `Workspaces`, and later `Sessions`, `Outbox`); `doozers serve` prints
it and exits.

## The running configuration

The registry holds the configuration as a `config::LiveConfig`: the `Config` loaded at startup, plus
the agents and toolsets created, edited, renamed, and removed since. Whoever manages them changes
the `LiveConfig`; the toolset host only follows. `Registry::config()` returns a snapshot,
`Arc<Config>`; a caller keeps one snapshot for the work at hand (a turn, a tool call, a page).
`Registry::live_config()` is the shared handle: the core tools, the session manager (its
`AgentPolicies`), the scheduler, and the admin service hold clones, so they see a change at their
next lookup.

- `add_agent(AgentConfig)` swaps in a copy of the configuration with the agent added and refuses an
  id already taken, ignoring ASCII case (`AgentExists`).
- `replace_agent(AgentConfig)` swaps in an edited agent under its id (`NoSuchAgent` if there is
  none).
- `remove_agent(&AgentId)` takes an agent out; snapshots taken before still have it.
- `incarnation(&AgentId)` numbers an agent's life: the same through edits, new when an agent is
  created under an id a removal freed. State that belongs to one life (the agent loop's cached
  session prompts) checks it.
- `subscribe()` is a counter that goes up after every one of those changes, for what keeps state
  derived from the agents or toolsets (the scheduler's config job tasks,
  [Scheduler](scheduler.md#timing)).

Toolsets change the same way, each change swapping in a new `Config` and bumping `subscribe()`:

- `add_toolset(ToolsetInstance)` adds one and refuses a name that another toolset has, ignoring
  ASCII case (`InstanceExists`, naming the toolset that has it). Toolset names key data directories
  and tool prefixes, and are unique among the global toolsets, as in `doozers.toml`. A provider or a
  channel may have the same name.
- `replace_toolset(ToolsetInstance)` swaps in an edited toolset under its owner and name
  (`NoSuchToolset` if there is none).
- `remove_toolset(&InstanceName)` takes a global one out and returns it, and
  `remove_toolset_of(owner, &InstanceName)` takes out the one a user owns; snapshots taken before
  still have it.
- `rename_toolset(&InstanceName, InstanceName)` gives a global toolset a new name, with the same
  name check as `add_toolset` except that the toolset's own name doesn't count, so a change of case
  is allowed (`RenameToolsetError::Exists` or `RenameToolsetError::NoSuchToolset` otherwise).

A toolset a user owns (`ToolsetInstance::owner`) is in `Config::user_toolsets`, by `(owner, name)`,
where `Config::toolsets` has the global ones by name: `add_toolset` and `replace_toolset` read the
owner from the instance, a name is unique among one user's toolsets (and among the global ones), and
the two are never checked against each other. `Config::toolset_of(owner, name)` finds either
([Toolsets](toolsets.md#user-toolsets)).

These change the configuration only. Starting, restarting, and stopping the server is the
[toolset host](toolsets.md#changing-toolsets-while-doozers-runs)'s job, which keeps the registry in
step with the configuration.

Channel instances are the stored ones, as the channel host reports them: `Config::channel_instances`
holds one record (name, plugin, component) for each. As loaded, there is one per `[channel.<name>]`
table, which is what the first start imports. When the channel host starts it replaces them with the
stored instances (`set_channel_instances`), and keeps them current: `set_channel_instance` adds or
replaces one, `remove_channel_instance` takes one out. Routes, the scheduler, the routes page, the
plugin listing, and `Registry::pending` read them, so a route to a channel instance added at runtime
is valid, and one to a removed instance is flagged.

Everything that reads toolsets per use reads the live configuration, never a copy from startup: the
dispatcher's `deadline` and `parallel` (from one snapshot per batch of calls),
`Registry::skill_sources`, the agent forms' tool picker, `Registry::pending`, and the admin
service's `Status` and `ListPlugins`. A running session keeps the tool snapshot it started with
(PLAN section 6.4), so it still lists the tools of a toolset removed since, and a call to one gets
`tool unavailable`.

Nothing else changes while the core runs: the other instances are fixed until a restart (reload is
deferred, D28). Routes and users are stored and change at runtime
([Identity and Routing](identity-and-routing.md#routing)).

## Built-in components

`from_config` constructs the built-in channels: a channel is built in when its runtime is
`ChannelRuntime::BuiltIn`. The builder is a `match` on the component name with one arm per built-in,
so adding one is one arm:

- channel `web`: `WebConfig::from_json(config.to_json())`, then `WebChannel` (feature `channel-web`;
  without it, an error naming the feature). At most one instance may use it: a second is an error at
  its `component` key. The channel is also kept typed,
  `Registry::web_channel() -> Option<Arc<WebChannel>>`, for its pages and approval prompts (see
  [Web channel](web-channel.md)).

Every failure is a `ConfigError` on `doozers.toml` at `channel.<name>.component` (missing component)
or `channel.<name>.config` (rejected config). On that error path only, `doozers.toml` is read again
to find the key's line and column, so it prints as `file:line:col: key: reason` like any other
configuration error. Messages from the component pass through `PluginConfig::scrub`, so they never
show a secret.

Providers aren't built here. They are instances in the database, which the instance manager
registers through `ProviderHost` at startup and when an admin changes them
([Instances in the database](instances.md)). A provider that can't be built isn't a startup error:
its instance is disabled with the reason.

Config loading doesn't check an agent's models against providers, so a model can name a provider
that isn't registered. `resolve_model` then fails with `RegistryError::UnknownProvider`, whose
message the failed turn shows ("there is no provider `x`: add it on the Model providers page, or
change the model that names it"). A model on a disabled provider fails with
`RegistryError::ProviderDisabled` and the reason the instance is disabled.
`Registry::provider_problem` gives the same reason without resolving, and
`AgentManager::reference_problems` lists, for one agent, every model among `models`,
`compaction_model`, and the jobs' `model` whose provider can't serve it, and every tool glob its
owner doesn't allow it (a global agent naming a user's toolset, `my_<name>__<tool>`). The agent's
page shows them, and a turn that meets a reference its owner doesn't allow fails with the reason.

## Registering components later

Components built outside the registry are added with:

- `register_channel(&InstanceName, Arc<dyn Channel>)`: plugin channels, launched or remote (the
  plugin host's `RemoteChannel`, see [Plugin Host](plugin-host.md#remotechannel)), or a built-in
  constructed elsewhere. `unregister_channel(&InstanceName)` withdraws one, for an instance that was
  removed, renamed, or disabled: replies to it then fail as the channel being gone.
- `register_toolset(&InstanceName, Arc<dyn Toolset>).await`, and `register_toolset_of(owner, …)` for
  a user's toolset: every MCP toolset, by the toolset host ([Toolsets](toolsets.md#lifecycle)), at
  startup and when one is added or replaced.
- `register_provider_settings(ProviderSettings, Arc<dyn Provider>)`: a provider instance, at startup
  and when one is added, edited, or renamed in the web UI. The settings carry the instance's owner,
  so a user's provider is registered under that owner. The registry keeps the settings the provider
  was built from, for the agent loop. `register_provider(&InstanceName, Arc<dyn Provider>)`
  registers a global one without settings, for fakes in tests.
- `unregister_provider` withdraws a global provider, and `set_provider_disabled` records why an
  instance doesn't run, so a model on it fails with the reason (`RegistryError::ProviderDisabled`)
  instead of "no such provider". `unregister_user_provider` and `set_user_provider_disabled` do the
  same for a user's provider, which they find by owner and name.

Providers are rows of the database, so registering one needs no entry in the configuration. The
toolset call requires `[toolset.<name>]` to be in the live configuration, and the channel call a
channel instance of that name (`channel_instances`, below), else `RegistryError::NotConfigured`, so
a toolset just added with `LiveConfig::add_toolset` can register. Each registration replaces any
object registered earlier under that name, so a restarted plugin's new adapter can take over, and a
replaced provider gets a new generation, which keys the cached model lists. The maps sit behind
`RwLock`s and lookups (`provider`, `channel`, `toolset`, and the
`providers()`/`channels()`/`toolsets()` lists) clone an `Arc`, so nothing holds a lock across an
`await`. Consuming a channel's events is the caller's job.

`pending()` lists channel instances and toolsets with nothing registered, with what will start them
(the plugin host once the plugin is up, or once it has connected to a remote plugin);
`log_summary()` logs each as `instance not started`. Toolsets are never pending once `serve` has
started the toolset host, which registers them all before the summary, except one that failed to
register.

`unregister_toolset(&InstanceName) -> Option<Arc<dyn Toolset>>` removes a toolset's object and
withdraws its tools: it calls `ToolIndex::remove_toolset_of`, which drops the instance's entry and
aborts its change watcher, and an update the old object still had in flight is dropped. Snapshots
taken before still list the tools, but a call to one finds no toolset and is answered
`tool unavailable`. It leaves the configuration alone; the caller removes the instance from
`LiveConfig` too.

`Registry::new(root, config)` makes an empty registry for tests, which register fakes.

## Tool index

`registry.tools()` is the `ToolIndex` (PLAN section 6.5):

- Toolsets report bare names; the index offers `<instance>__<tool>`. A tool is skipped, with a
  warning, if its bare name is empty or has a character outside `[A-Za-z0-9_-]`, if the prefixed
  name is over 64 characters (`MAX_TOOL_NAME_CHARS`, both v1 provider APIs' limit), or if the
  toolset lists the name twice (the first is kept). Instance names can't contain `_`, so a prefixed
  name never collides with another instance's or with a core tool.
- Core tools use the bare, reserved `CORE_TOOLS` (nineteen, sorted): `bash`, `edit`,
  `environment_create`, `environment_delete`, `environment_plugins`, `environment_reset`,
  `environment_status`, `find`, `grep`, `load_skill`, `memory_add`, `memory_edit`, `memory_forget`,
  `memory_recall`, `memory_search`, `read`, `schedule`, `send_attachment`, `write`. The eleven that
  work in a workspace are also in `ENVIRONMENT_TOOLS`, which a session offers only to an agent with
  an environment ([Environment workspaces](environments.md#workspace-tools)).
  `Registry::register_core_tool(Arc<dyn CoreTool>)` keeps the implementation
  (`Registry::core_tool(name)`) and adds its `ToolSpec` with `ToolIndex::set_core_tool`, which
  rejects any other name. A spec added with `set_core_tool` alone (tests) is offered, but calls to
  it get `tool unavailable`.
- `snapshot()` returns an `Arc<ToolSnapshot>`: every tool sorted by name (so the prompt prefix is
  stable for caching), `get(name)` by binary search giving an `IndexedTool { spec, target }` where
  `target` is `ToolTarget::Core` or `ToolTarget::Toolset { instance, tool }` (the bare name to
  call). A session keeps the snapshot it started with; changes reach new sessions only.
- A per-user toolset (`Toolset::per_user`, a server each user signs in to) has no tools in the
  index. `Registry::tools_for(Some(user))` adds what each per-user toolset's `user_tools(user)`
  lists to the snapshot, prefixed by the same rules, listing all of them concurrently. A toolset
  that fails to list is logged and adds nothing. `tools_for(None)` is the snapshot alone.
- A user's toolset is in the index too, under its owner, and `snapshot()` never has its tools: they
  are named `my_<instance>__<tool>`, so two users' `notes` would give the same name.
  `ToolIndex::owned_tools(owner)` has one user's, and `owned_snapshot(owner)` is `snapshot()` with
  them. `Registry::tools_for_agent(agent, user)` is what a session starts with: `tools_for(user)`,
  and for an agent that has an owner, the owner's tools, including each of the owner's per-user
  toolsets' tools listed for the owner (when `user` is the owner). So no user is offered tools
  another user's account listed, a global agent is offered no user's toolset, and an agent is
  offered only its own owner's. `ToolTarget::Toolset` has the `owner`, and the dispatcher checks a
  call against `owned_snapshot(owner)`.

`register_toolset` of a per-user toolset installs the object and an empty list, without listing or
watching. For any other toolset, it subscribes to `Toolset::tool_changes()` first, then awaits
`list_tools()`, and only then, with no further `await`, installs the object in the map, starts a new
generation, indexes the list, and spawns a task applying each later list from the stream. It is
therefore cancel-safe: dropping the future during `list_tools` (a timeout around a hung server)
changes nothing, and the previous object and its watcher stay in place. A failed `list_tools` is
logged and leaves the instance's previous tools in place (none at first) until a change arrives.
Each new generation aborts the previous object's watcher, and any update tagged with an old
generation is dropped, so a replaced object can't overwrite its successor's list. Removing the
instance drops its entry and aborts the watcher too, and a stale update doesn't bring the entry
back. Watchers hold only a weak reference to the index and stop when it is dropped.

`set_toolset_tools(instance, tools)` replaces an instance's list directly (tests use it to offer
tools without a toolset object), with the same rules; `remove_toolset` removes it. The toolset host
feeds the index through `register_toolset` instead: each instance's `ManagedToolset` reports the
cached and fresh lists through `tool_changes` ([Toolsets](toolsets.md#lifecycle)).

## Skill index

`skill_sources(agent)` lists an agent's skill directories, lowest precedence first: each global
toolset's `skills` directories (by instance name, in listed order, as
`SkillSource { prefix: Some(instance) }`, so their skills are `<instance>__<skill>`), then those of
the toolsets the agent's owner owns, for a user's agent (`my_<instance>__<skill>`), then
`<root>/skills/`, then `agents/<agent>/skills/` (PLAN section 6.6). `agent_skills(agent).await` runs
`skills::discover` over them on a blocking thread, logs each skipped skill, and returns the
`SkillSet`. A toolset also serves its own directories, bare-named, through `Toolset::list_skills`
and `get_skill` ([Toolsets](toolsets.md#lifecycle)); the index reads the live configuration, so a
stopped server's skills are listed too, and a toolset added or removed at runtime is in or out of
the next lookup.

## Models

`resolve_model(agent_owner, &ModelRef)` gives a
`ResolvedModel { instance, provider_owner, provider: Arc<dyn Provider>, model }`, or a
`RegistryError` that says why the model can't be served. `agent_model(&AgentConfig)` is the first of
`models` (v1 has no fallback, PLAN section 1.1); `compaction_model(&AgentConfig)` is
`compaction_model`, else the agent model. Both pass the agent's owner. `model_problem` runs the same
lookup and returns the reason as text, for the agent pages.

The registry keeps provider instances in two places: the global ones by name, and each user's by
owner and name, so a user's `ollama` and the global `ollama` are two providers. A model written
`my:<name>/<model>` (`ModelRef::user`) is looked up among the providers of the agent's owner. A
global agent has no owner, so `my:` fails with `RegistryError::UserProviderForGlobalAgent`, and so
does a model of a user whose account is disabled (`ProviderOwnerDisabled`). A missing or disabled
`my:` provider has its own errors (`UnknownUserProvider`, `UserProviderDisabled`), which name the
provider as the owner wrote it. Any other model is looked up among the global providers.

`providers_for(owner)` lists the running providers an agent of `owner` may name: the global ones the
owner may use ([below](#who-may-use-a-global-provider)), and for a user's agent also the owner's own
as `my:<name>`. The agent forms' model suggestions use it.

### Who may use a global provider

`set_provider_access(&InstanceName, Access)` records who may use a global provider in their own
agents, with the provider slots under one lock. `lookup_model` checks it for a model of a global
provider that an agent with an owner names, and answers `RegistryError::ProviderNotAllowed` for an
owner who isn't allowed. It never checks a global agent or a `my:` model. A provider with no
recorded access is open to everyone, and withdrawing it (`unregister_provider`) forgets the record.
[Providers](providers.md#who-may-use-a-global-provider) says how the instance manager keeps it
current.

## Blob media

`doozers_core::blobs::BlobMedia` implements `providers::MediaSource` over the blob store. A read
opens the blob (`NotFound` if it isn't stored), reads at most one byte more than its recorded size
(enough to reach end of file, where the reader checks the SHA-256, without reading an unbounded
amount), and fails unless it got exactly the recorded size.

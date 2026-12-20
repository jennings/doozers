# Instance rename

An instance name is how you refer to an instance of a plugin, and it can change (PLAN section 7.2).
The database rows and the group memories refer to an instance by its id, so they stay as they are.
The directories and config stored under the name move with it. `doozers_core::rename` renames one,
`rename_instance`, which `doozers channel rename <old> <new>` and
`doozers environment rename <old> <new>` (with Doozers stopped) call, each for its own kind.
`InstanceManager::rename` renames a provider or a toolset stored in the database while Doozers runs
([Renaming a stored instance](#renaming-a-stored-instance)). This page covers what a name keys, the
order of the steps, and what a failure leaves behind.

## What a name keys

An audit of every place the implementation stores or derives something from an instance name. A
rename must change each of them, or must not need to.

| Where                                        | What it is                                     | Rename does                    |
| -------------------------------------------- | ---------------------------------------------- | ------------------------------ |
| `doozers.toml` `[<kind>.<name>]`             | The instance table and its sub-tables          | Renames the table in place     |
| `instances.name`                             | The instance's row, the one place the database holds the name | Updates the row in the transaction (channels, environments), or in the instance manager (providers, toolsets) |
| `doozers.toml` `[[routes]]` `channel`        | A route of the old layout (imported once, then ignored) | Rewrites it (channels) |
| `agent.toml` `models`, `compaction_model`, `[[jobs]]` `model` | `<provider instance>/<model id>` | Rewrites the prefix (providers) |
| `agent.toml` `tools`, `ask`                  | Globs over `<toolset instance>__<tool>`        | Rewrites a leading `<name>__` (toolsets, by the instance manager) |
| `agent.toml` `environments`                  | The environment instances an agent may use     | Rewrites each name equal to `<old>` (environments) |
| `sessions.channel_instance_id`, `inbox.instance_id`, `outbox.instance_id`, `workspaces.channel_instance_id`, `routes.channel_instance_id`, `archived_conversations.channel_instance_id`, `conversation_titles.channel_instance_id`, `jobs.channel_instance_id` | The channel instance, by id | Nothing: the id doesn't change |
| `workspaces.environment_instance_id`, `ssh_known_hosts.environment_instance_id` | The environment instance, by id | Nothing |
| `usage.provider_instance_id`, `messages.provider_instance_id` | The provider instance, by id | Nothing |
| `plugins.name`                               | A remote plugin's connection settings (channels and environments) | Renames the row, before the transaction; put back on failure |
| `plugins/<kind>/<name>/…` in the secret store | The plugin's bearer token and OAuth client secret | Copies them to the new name, and deletes the originals once the rename is done |
| `data/<kind>/<name>/`                        | The plugin's only writable directory           | Moves (`rename(2)`)            |
| `agents/<agent>/groups/<name>/`              | Per-group `MEMORY.md` files of the old memory design | Moves (channels)        |
| `agents/<agent>/memory.db`, `memories.owner_instance` | The channel instance of a group that owns a memory (also a shared memory's author), by id | Nothing |
| `cache/describe/<kind>/<name>.json`          | Discovery caches                               | Moves if present; they are disposable |
| `data/toolset/<id>/`, `run/sandbox/toolset/<id>.json`, `cache/toolsets/<id>.json`, `instances/<id>/…` and `users/<user>/instances/<id>/oauth-token` in the secret store | What a toolset instance keeps, by id | Nothing |
| `run/pids/<kind>/<name>.pid`                 | The launched plugin's pid, killed at the next start | Moves if present, so a plugin that outlived the core is still found |

A rename is scoped to one kind, which the command gives: the database half (`Store::instance_rows`
and `Store::rename_instance` both take the kind) looks at and updates only the instance of that
kind, and the `groups/` directories, which hold channels' data, are left alone when the instance
isn't a channel. The files under `data/`, `cache/describe/`, `run/pids/`, and `run/sandbox/` are
keyed by kind too. The rename looks only in the directories of the renamed instance's kind, so an
instance of another kind with the old name keeps its files. A directory that an earlier release left
in `data/plugins/` isn't looked for. A provider, a channel, an environment, and a toolset may share
a name, so every check below looks only at the command's kind: a table of another kind with the same
name is not `old`, and does not get in the way of `new`.

Routes are a setting, not data. A route refers to its channel instance by id, so the rename keeps
them with it in their order (`RenamedRows::routes` counts them), and a name that only routes use
still counts as existing for `old`, so a table renamed by hand can be finished. But `instance_rows`
leaves routes out, and a route to `new` isn't a conflict: a route to a removed instance is kept (the
routes page flags it), and it must not keep another instance from taking the name. Such a route
names the renamed instance afterwards. The `[[routes]]` of `doozers.toml` are rewritten too, because
Doozers reads them exactly once: a rename before the first start with routes in the database would
otherwise import the old name, and the rewrite keeps a leftover block consistent after that
(`RenameReport::legacy_routes`).

Things that look like they carry a name and don't:

- `inbox.payload`, `outbox.payload`, `job_runs`, and the rest of `jobs.spec` hold no instance name,
  and neither does `messages.meta`.
- Identities (`irc:libera:account:me`) use the namespace the channel reports, not the instance name
  (PLAN section 3.2), so users' identity links are untouched.
- `run/sandbox/<kind>/<name>.json` is rewritten at every launch; it is left as it is and goes stale.

Not rewritten, by design:

- Tool names inside stored transcripts. A toolset's tool calls are stored as `<old>__<tool>`;
  history is a record, and providers accept tool names in history that are no longer offered.
- Globs that match a toolset's tools by its old name without starting with `<old>__` (`github*`,
  `git*`, `*hub__*`). A pattern can't be rewritten safely, and leaving it would silently stop it
  matching (an `ask` entry would stop asking), so the rename refuses and lists them: the operator
  rewrites them (for example to `github__*`) and runs the command again. A glob counts if it matches
  some `<old>__<tool>` but not `<new>__<tool>` (`agent_loop::glob::matches` on a few probe tool
  names); `*`, `memory*`, and `*__create_issue` mean the same under both names and are fine.
- The `sandbox` grants of other instances, which can't name another instance's directory anyway.

`Store::instance_rows`, `Store::instance_routes` and `Store::rename_instance` (storage.md,
"Instances") do the database half.

## Editing config with comments intact

`rename::edit` uses `toml_edit` so the files stay as the operator wrote them. It removes every entry
of the `[<kind>]` table and puts them back, the renamed one under a new key that copies the old
key's whitespace decoration, so the order of entries, the header's comments and its sub-tables
(which keep their own document positions) are all unchanged. String values are replaced with their
surrounding whitespace and comments kept. Inline and dotted spellings work as well. After editing,
the module parses the result and checks that the new name is configured with the same kind and the
old one is gone; if not, it refuses and changes nothing, so a form it cannot edit is never
half-edited.

A channel with no `component` key runs the component named like the instance (`[channel.web]` is the
built-in web channel), so a plain rename would change what runs, and also the identity namespace,
which must start with the component's name. When the renamed channel table lacks `component`, the
edit adds `component = "<old>"`, and so does it for an environment. The check after editing compares
the component the old and the new table resolve to and refuses if they differ.

## The steps

`rename_instance(root, store, lock, kind, old, new)` takes the data root's `InstanceLock` as an
argument: the caller proves the core is stopped by holding the same `flock` `doozers serve` holds,
so no admin socket probing is needed and a core that starts mid-rename is refused instead. The kind
comes from the command (`doozers channel rename`, `doozers environment rename`), not from the name,
so one driver (`rename::run` in the `doozers` crate) serves both. A provider or toolset instance is
a row the web UI renames, so `rename_instance` refuses `Kind::Provider` (`RenameError::Provider`)
and `Kind::Toolset` (`RenameError::Toolset`), and a `[provider.<name>]` or `[toolset.<name>]` table
of `doozers.toml` that names an instance isn't a reason to point at a command.

1. **Validate, read-only.** Both names must be `[a-zA-Z0-9-]+`, and different ignoring case. `new`
   must not differ only in case from another configured instance of the kind. `doozers.toml` and
   every `agent.toml` are read and parsed, the database's names for the kind are listed
   (`instance_rows(kind)`), and the data directories are scanned.
   - If both names are configured as the kind, the rename is refused
     (`RenameError::BothConfigured`): instances are never merged.
   - If only `old` is configured, that table is renamed.
   - If only `new` is configured as the command's kind, the operator already renamed the table by
     hand and the data of that kind under `old` is moved to match. `old` must have data of that
     kind.
   - If neither is configured as the kind, it is refused: with no data of that kind it is an unknown
     instance (`RenameError::UnknownInstance`), whatever other kinds have the name, and with data
     the message says to configure `new` first (`RenameError::NotConfigured`). The unknown-instance
     message says that `doozers.toml` has no `[<kind>.<old>]` table and that the kind has no data
     under the name. When `doozers.toml` configures the name as another kind, it adds a hint that
     names that table and that kind's rename command.
   - `new` must have no data of the command's kind: no database rows (the conflict error lists them,
     including `ssh_known_hosts` rows for an environment), no `data/<kind>/<new>`, and, for a
     channel, no `groups/<new>` (routes that name `new` don't count; a group directory is a
     channel's, so it doesn't keep a provider or toolset from taking the name). The memory databases
     aren't checked: they refer to the instance by id, so a rename never touches them. The exception
     is an interrupted rename run again (below): `doozers.toml` already names `new`, so `old` is no
     longer configured, and rows still exist under `old`. While `old` is still configured, a
     directory called `new` belongs to something else and is refused.
2. **Stage.** Every file's new text is computed in memory: the `agent.toml` files that name the
   instance, then `doozers.toml`; and the list of directory and file moves is computed. The agents'
   memory databases (`agents/<agent>/memory.db`) take no part: a group's instance is an id there, so
   the memories follow the instance to its new name, in a removed agent's database in
   `trash/agents/` too. A memory database from before the owners were ids still names its instances,
   and is migrated against the instance table as it is when it is first opened. So the command opens
   every `agents/*/memory.db` and `trash/agents/*/memory.db` first (`memory_dbs::migrate_all`, in
   the file's own journal mode), and the core does the same when it starts; a rename in between
   would otherwise leave the groups' memories under the old name. A file that can't be opened ends
   the command here too. Any parse error or conflict ends the command here with nothing changed.
   **Connection credentials.** For a channel or environment with a `plugins` row
   (`PluginCredentials`), the secrets at `plugins/<kind>/<old>/…` are copied to the new name and the
   row is renamed, after the memory databases are migrated and before the transaction. A `new` that
   has a row already is refused. If a later step fails, the row is put back and the copies are
   deleted. Once the rename is done, the originals are deleted (a failure is logged). `RenameReport`
   says whether they moved.
3. **One database transaction** (`Store::rename_instance`): update the instance's row, then run a
   hook, then commit. The hook does the file system work, in this order, recording each completed
   step in a journal:
   1. rewrite the `agent.toml` files (a temporary file in the same directory renamed over the
      original, with the original's permissions),
   2. rewrite `doozers.toml` the same way,
   3. move the directories, then the disposable files, with `rename(2)`.

   If any step fails, the journal is undone newest first (files rewritten from the text read in step
   1, and moves reversed) and the error returns, which rolls the transaction back. If the commit
   itself fails after the hook, the caller undoes the journal too.
4. The report lists what changed, for the command to print. For an environment, the database line is
   `N workspaces, M known SSH hosts` (`RenamedRows::workspaces` and `RenamedRows::known_hosts`).

Why this order. The database transaction is the only step that can't be undone by hand-editing, so
it is the one that is held open until everything else worked: every failure the code can observe
leaves the data root exactly as it was. `doozers.toml` is rewritten before the directories, so a
crash between them leaves the configuration renamed and the data not, which running the command
again finishes, and not the reverse.

## Renaming a stored instance

`InstanceManager::rename` renames a provider or toolset instance stored in the database, in the
running core, for the web UI ([Instances in the database](instances.md#renaming)). For a toolset it
is also the admin service's `RenameToolset`, which `doozers toolset rename` calls, so that command
needs Doozers running ([Admin service](admin.md#toolset-rpcs)). These kinds aren't renamed with
Doozers stopped, because their name is the row's, and the `[provider.<name>]` or `[toolset.<name>]`
table defines a plugin, not the instance. The steps are the same for both kinds. Only what the host
rewrites differs:

1. The checks, with nothing changed. The new name must be valid and free among the instances of the
   kind ignoring case (another instance is `InstanceError::Exists`), and not `new`. A name that only
   has history of its own, such as a removed provider's usage rows, is refused
   (`InstanceError::Refused`), since a rename never merges two instances' history. The old name is
   exempt, so the case of a name can change. Then every agent's `agent.toml` is read and the host
   rewrites the references. For a provider, `rename::rename_model_references` rewrites the `<old>/`
   prefix of `models`, `compaction_model`, and each job's `model`. The prefix is matched whole:
   `claude/` doesn't match `claude-2/`. For a toolset, `rename::rewrite_toolset_globs` rewrites the
   leading `<old>__` of the `tools` and `ask` globs, and a glob that matches the tools without
   starting with `<old>__` (`github*`, `*hub__*`) refuses the rename, with a reason that lists each
   one. A file that can't be parsed refuses the rename (`InstanceError::Refused`), and so does an
   edited agent that wouldn't load.
2. The instance is withdrawn from the registry. A turn that names a provider's old name fails until
   the provider runs under the new one. A toolset's server is stopped, which takes its tools out of
   the registry. A session that still lists them gets `tool unavailable`: running sessions keep the
   old tool names.
3. Each agent's `agent.toml` is rewritten with the agent edit machinery: a temporary file in the
   agent's directory, fsynced, renamed over the file, refused if the file changed since it was read.
4. The row is renamed (`Store::rename_instance`).
5. Each rewritten agent replaces the old one in the running configuration, and the instance is
   validated again and started under the new name. One that doesn't start is disabled, with the
   reason, and keeps its new name.

A failed step undoes the earlier ones, newest first: the files are put back if they still read what
the rename wrote, the row is restored exactly (`Store::instance_restore`, so a form opened before is
not stale), and the instance is started again under the old name. The error
(`InstanceError::Failed`) names the step and lists what couldn't be undone. The rewrite takes the
agent manager's lock, the one shared as `Runtime::agent_lock`, so an edit, creation, or removal of
an agent waits for a rename that is running, and a rename waits for one of those. A file that still
changes between the read and the write (by hand) makes its rewrite fail as changed, and the rename
is undone. A core killed in the middle can leave some agents' references rewritten and the row under
the old name. Renaming the instance to the new name again finishes it: the references that already
say `<new>` are left as they are.

The rows that refer to the instance (a provider's usage and messages) hold its id, so its history
follows the new name. A toolset keeps everything under its id: the data directory, the sandbox spec,
the tool-list cache, its secrets, and each user's OAuth tokens, so nothing moves on disk but the
agents' files. A toolset that failed to start is renamed too, and started again if it now passes.
The agents' references and a job's `model` are the only places a name is written. A turn reads its
agent when it starts, so only a turn that starts during the rename fails. Every later one uses the
new name, a conversation in progress included.

## Crashes

A failure the process can see is undone. If the process is killed (power loss, `kill -9`) during
step 3, some files or directories may have changed, while `doozers.db` has not committed. The
journals exist only in memory, so recovery is to run the same command again:

- The database still has rows under `old`, so a directory that is already at its new path (and no
  longer at the old one) is treated as moved. A directory at both paths is a conflict, and the
  command refuses and says which.
- `doozers.toml` already naming `new` is the "only `new` is configured" case above.
- Rewriting an `agent.toml` is idempotent: only references to `old` are changed.

The window is the few system calls of step 3. Doozers doesn't notice an unfinished rename, so run
the command again before the next start. If the daemon is started in between (`doozers.toml`
renamed, rows still under `old`), it starts a new, empty instance under the new name and leaves the
old name's sessions, inbox, and directories where they are. Launching a plugin instance creates
`data/<kind>/<new>/`, and once the daemon has done that, or written rows under the new name, the
command refuses (the new name has data). If nothing else exists under the new name, removing
`data/<kind>/<new>` lets the command run; otherwise merging by hand is the only way back.

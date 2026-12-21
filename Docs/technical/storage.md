# Storage

The crate `doozers-store` owns the SQLite database, `data/doozers.db` (PLAN section 11.4), and the
blob store under `data/blobs/` (PLAN 11.5). The core opens the database once with
`Store::open_with(data_root.database_file(), options)` and calls typed methods on the cloneable
`Store` handle (`Store::open(path)` is the same with default options, WAL); no other crate writes
SQL.

Each agent's memories are in a separate database, `agents/<agent>/memory.db`, opened with
`MemoryStore` ([Memory database](#memory-database)).

## Connections and concurrency

SQLite comes from `rusqlite` with the `bundled` feature, so every build has the same SQLite with
FTS5 and the JSON functions compiled in (a test checks both). Every connection sets
`foreign_keys = ON` and a 5 s `busy_timeout`, and `synchronous = NORMAL` in WAL mode, the default
(`synchronous` for the other journal modes is under [Journal modes](#journal-modes)). `NORMAL` is
the documented safe pairing for WAL: a power loss can drop the last commits but never corrupts the
file.

SQLite allows one writer at a time, so the store has:

- **One writer connection** behind an async mutex. Every write method runs as one `BEGIN IMMEDIATE`
  transaction on it. Writers queue in Tokio for the mutex instead of colliding inside SQLite, so the
  core's own writes never see `SQLITE_BUSY`, and a read-modify-write (next sequence number, find or
  create a session) can't race another one.
- **A pool of read-only connections** (4 by default, `OpenOptions::readers`). In WAL mode readers
  block neither the writer nor each other, so reads run alongside writes. Each read method runs in
  one read transaction and sees a consistent snapshot. A read issued after a write has returned sees
  that write.

All SQL runs on Tokio's blocking pool (`spawn_blocking`). A call that has started there finishes
even if its future is dropped, so a cancelled caller never leaves half a transaction behind.
`busy_timeout` remains as a backstop for other processes opening the file (and does more work in the
rollback-journal modes below). Tests run many tasks writing and reading at once, in every mode, and
assert that none fails.

When the last `Store` clone is dropped, the read connections close first and the writer last. In WAL
mode the last connection to close checkpoints the WAL into the database file and deletes it, and
only a read-write connection can do that, so a clean shutdown leaves no `-wal` file (a test checks
this).

`Store::vacuum_into(dest)` writes a consistent snapshot while the store keeps serving: `VACUUM INTO`
outside a transaction (`VACUUM` can't run inside one). In WAL mode it runs on a pooled read
connection, sees one consistent state, and blocks neither the writer nor other readers. The
destination must not exist or be an empty file (so a caller can create it with the mode it wants
first), and the copy is a standalone database with no `-wal` or `-journal` file. A plain file copy
of a live database can miss the WAL or capture a torn state, which is why this is the only supported
way to copy a live database ([Backups](backups.md)).

A dedicated writer was chosen over a pool of interchangeable connections because with SQLite a
second writer connection only adds `SQLITE_BUSY` retries, never throughput.

## Journal modes

The journal mode is `OpenOptions::journal_mode(JournalMode)`, WAL unless the caller says otherwise.
The daemon sets it from `[core] journal_mode` ([Configuration](config.md)): that is
`Runtime::start`, which adds it to the options that carry the pre-migration backup hook
([Backups](backups.md#before-migrations)). `JournalMode` has four variants, `Wal`, `Delete`,
`Truncate` and `Persist`. SQLite's `memory` and `off` give up the rollback journal, so a crash can
corrupt the file; they are not variants and `JournalMode::from_str` (case-insensitive) refuses them
with an error that says why.

Why not only WAL: it needs shared memory (the `-shm` file), which network file systems don't
provide, so on one SQLite can't enter WAL mode and the database can't be opened at all. The other
modes work anywhere SQLite works.

**Switching.** Opening runs `PRAGMA journal_mode = <mode>` on the writer before anything else and
checks the answer. SQLite either fails or reports the mode it kept (`delete` when WAL can't run);
both become `Error::JournalMode { requested, reason }`. `Runtime::start` turns that into
`StartError::JournalMode`, whose message names `[core] journal_mode` as the way out: for WAL, which
network file systems can't run, set `delete`; for any other mode (SQLite refuses to leave WAL while
something else has the file open), stop that program or pick another mode. Only WAL is recorded in
the database file (the rollback modes are per connection and an unrecorded file reads as `delete`),
so changing the setting in either direction rewrites the file header once at the next start, with no
manual step and no data copied. Leaving WAL needs no other connection open; the daemon's
single-instance lock makes that so for Doozers, and the writer connects before the readers. A `-wal`
file left by a crash is recovered and removed by that first connection.
`OpenOptions::keep_journal_mode()` opens in whatever mode the file is in. The
`doozers <kind> rename` commands use it: they run without loading `doozers.toml` (the file may be
half renamed), so they can't know the configured mode, and opening with the default would switch a
database on a file system without WAL to WAL and fail.

**What changes in the rollback modes** (`delete`, `truncate`, `persist`), where readers and the
writer exclude each other:

- A writer can start while readers read (it takes `RESERVED`), but its commit needs every reader
  gone, and while it waits no new reader may start. All of that waiting is `busy_timeout`: reads and
  commits wait for each other instead of failing, and a test pins both directions (a commit waits
  for a running read; a read during an open write transaction sees the committed state). Under WAL
  the same test shows the commit does *not* wait.
- Nothing in the store takes a deadlock-prone path: the read connections are read-only, so no reader
  tries to become the writer (the upgrade SQLite fails immediately, and `SQLITE_BUSY_SNAPSHOT`), and
  the writer starts every transaction with `BEGIN IMMEDIATE`, so it never holds a read lock while
  asking for the write lock. The pool therefore keeps its size: readers only share a lock.
- The remaining failure is a read that outlasts `busy_timeout` (5 s) while a writer commits, which
  fails that commit. Store reads are short single statements or small transactions; the one long
  read is `VACUUM INTO`, which is why in these modes it runs on the **writer** connection instead of
  a reader: writes queue in Tokio for its duration, reads carry on, and no commit can time out
  behind it. The pre-migration snapshot already runs on the writer, before the readers open.
- `synchronous` is `FULL` (SQLite's default), not `NORMAL`: with a rollback journal, `NORMAL` can
  corrupt the file on a power loss at the wrong moment.
- `truncate` and `persist` keep the journal file between transactions (empty, or invalidated).
  Neither is recorded in the database file, so when the last `Store` clone drops, the writer
  switches to `delete` before it closes, which removes the file. A clean shutdown leaves no
  `-journal` or `-wal` file in any mode (a test runs every mode). After a crash a hot `-journal`
  stays; the next writer connection rolls it back before the readers open.

## Migrations

Migrations are SQL files in `crates/doozers-store/src/migrations/`, embedded with `include_str!`.
The schema version is the length of the list and lives in SQLite's `user_version` (a fresh file is
version 0). Opening:

1. refuses a database whose version is newer than the binary's (`Error::SchemaTooNew`), so an older
   binary never writes to a schema it doesn't know;
2. if the database is at version 1 or later and behind, calls the `OpenOptions::before_migrate` hook
   with a `MigrationPlan` (from and to versions, and `vacuum_into(dest)` for a consistent copy). The
   core uses it to write the pre-upgrade snapshot to `backups/` (PLAN 11.4;
   [Backups](backups.md#before-migrations)). An error from the hook aborts the open before anything
   changes. Fresh databases skip the hook;
3. applies every pending migration and the new `user_version` in one `IMMEDIATE` transaction, so a
   failing step leaves the database exactly as it was. Foreign keys are off while it runs, which is
   how SQLite says to rebuild a table (dropping one that others refer to would otherwise cascade
   into them), and the transaction checks every foreign key before it commits.

Reopening an up-to-date database runs nothing. A released migration file is never edited; schema
changes are new files.

`MemoryStore` opens `memory.db` with its own list, so its version counts that list alone; the same
rules apply, and `before_migrate` receives that file's plan. Its migration 2 turns the group owners'
channel instance names into instance ids: `MemoryStore::open` takes the `doozers.db` to read them
from, and gives each name the file has an `instances` row before it migrates. It reads the names on
the writer connection, after SQLite has dealt with any hot journal. The core opens every memory
database, including the removed agents' in `trash/agents/`, when it starts, so each is migrated
against the instances as they are then.

## Conventions

- Times are Unix milliseconds in `INTEGER` columns. They sort and compare in SQL without parsing,
  and `doozers_types::Timestamp` converts both ways; values come back truncated to the millisecond.
  Methods that depend on the current time take it as a `now` argument, so tests control the clock.
- Tables are `STRICT`. JSON columns are `TEXT` holding the `serde_json` form of the domain type.
- Row ids are opaque newtypes (`SessionId`, ...) over SQLite rowids.
- Agent, user, and conversation ids are stored as their string forms. A plugin instance is stored as
  the id of its row in `instances`, a foreign key in a column named `..._instance_id`.

## Schema (version 32)

The files in `crates/doozers-store/src/migrations/` are the authority. `0001_initial.sql` has every
table but `blobs`, `routes`, `toolsets`, `workspaces`, `secrets`, `secret_key`,
`archived_conversations`, `ssh_keys`, `ssh_known_hosts`, `users`, `user_identities`,
`users_imported`, `user_invites`, `user_passwords`, `user_passkeys`, `passkey_fake_key`,
`oidc_providers`, `user_oidc_connections`, `user_link_codes`, `conversation_titles`, `plugins`,
`plugins_imported`, and `instances_imported`, which `0002_blobs.sql`, `0003_routes.sql`,
`0004_toolsets.sql`, `0005_workspaces.sql`, `0007_secrets.sql`, `0009_archived_conversations.sql`,
`0012_ssh_keys.sql`, `0014_ssh_known_hosts.sql`, `0015_users.sql`, `0018_user_invites.sql`,
`0019_user_passwords.sql`, `0020_user_passkeys.sql`, `0021_oidc.sql`, `0022_user_link_codes.sql`,
`0026_conversation_titles.sql`, and `0030_plugins.sql` add (`0013_workspace_key_user.sql` adds
`workspaces.key_user`, `0016_workspace_user.sql` adds `workspaces.user_id`, `0018_user_invites.sql`
adds `web_sessions.method`, `0023_web_session_account.sql` adds `web_sessions.id`, `last_seen_at`,
and `reverified_at`, `0024_user_last_sign_in.sql` adds `users.last_sign_in_at`,
`0025_user_date_time_formats.sql` adds `users.date_format` and `users.time_format`,
`0027_user_language_locale.sql` adds `users.language` and `users.locale`, `0028_instances.sql` adds
`instances`, `0029_instance_ids.sql` replaces every instance name with a reference to it,
`0031_instance_settings.sql` adds `instances.plugin`, `owner`, `settings`, `state`, `created_at`,
and `updated_at`, and `instances_imported`, `0032_instances_awaiting_import.sql` adds
`instances_awaiting_import`, and `0033_instance_keys.sql` adds `instances.instance_key`). This is
their outline.

| Table          | Columns and rules                                                                    |
| -------------- | ------------------------------------------------------------------------------------ |
| `sessions`     | `agent`, `kind` (`direct`, `group`, `job`), `channel_instance_id` and `conversation` (both null for `job`), `user_id`, `started_at`, `ended_at`. A partial unique index allows one open session per (agent, channel instance, conversation). |
| `messages`     | `session_id`, `seq` (unique per session), `role`, `content` (JSON `Vec<Block>`), `meta` (JSON `MessageMeta`, without its `provider`), `provider_instance_id` (the provider instance that wrote an assistant message, else null), `tool_use_id`, `created_at`. `content` is null only for an empty tool-result slot. |
| `summaries`    | `session_id`, `from_seq`, `through_seq`, `content` (text), `created_at`.               |
| `search`       | FTS5 over the top-level `Text` blocks of `messages`, `rowid` = message id.            |
| `inbox`        | `instance_id`, `event_id` (unique together), `session_id`, `user_id`, `payload` (JSON), `state` (`queued`, `started`, `done`, `unknown`), `received_at`. |
| `outbox`       | `instance_id`, `target` (`recipient` or `conversation`), `recipient` (an identity, or a conversation id on the instance), `kind`, `user_id`, `payload` (JSON), `attempts`, `last_error`, `created_at`, `next_attempt_at`, `expires_at`. |
| `jobs`         | Runtime jobs: `agent`, `creator`, `spec` (JSON, without the `conversation.channel` the job was scheduled in), `channel_instance_id` (that channel instance, or null), `created_at`; ids never reused. |
| `job_runs`     | (`agent`, `job`) to `last_run_at`; `job` is `config:<id>` or `runtime:<jobs.id>`.      |
| `usage`        | `at`, `provider_instance_id`, `model`, `agent`, `user_id`, `session_id`, four token counts, `fallback`. |
| `web_sessions` | `token_hash` (SHA-256 of the cookie token), `id` (random, unique: what the account page names the session by), `user_id`, `method` (how it signed in: `invite`, `recovery`, `password`, `passkey`, `oidc`), `created_at`, `expires_at`, `last_seen_at`, `reverified_at`. |
| `blobs`        | `id` (hex SHA-256), `size`, `media_type`, `name`, `created_at`, `stored_at` (latest put). |
| `routes`       | The ordered routing rules: `position` (dense, 0 first), `channel_instance_id`, `kind` (`direct`, `group`), `conversation` (each null for any), `agent`. Ids are `AUTOINCREMENT`, never reused. |
| `routes_imported` | One row, once the `[[routes]]` of `doozers.toml` were imported: `at`.                |
| `toolsets`     | The remote MCP servers stored before toolsets were instances, until they are imported: `name` (primary key, `NOCASE`), `spec` (JSON text), `created_at`, `updated_at`. |
| `plugins`      | How the core connects to a remote plugin: `kind` (`channel`, `environment`) and `name` (together the primary key, `name` is `NOCASE`), `connection` (JSON text), `created_at`, `updated_at`. See [Plugin connections](#plugin-connections). |
| `plugins_imported` | One row, once the `auth` of the `doozers.toml` tables was imported: `at`.         |
| `workspaces`   | The environment workspaces: `id` (core-assigned, primary key), `environment_instance_id`, the owner (`agent`, `channel_instance_id`, `conversation`, or `job_session`; exactly one form), `options` (JSON), the plugin's `description`, `working_directory`, `persistence`, `state` (`creating`, `active`, `deleting`, `deleted`), `created_at`, `last_used_at`, `deleted_at`, `delete_reason`, `user_id` (the user of a direct conversation's owner, or null), `key_user` (the user whose SSH keys it gets, or null). Partial unique indexes allow one `creating` or `active` row per owner. See [Workspaces](#workspaces). |
| `secrets`      | The local secret store: `path` (primary key), `description`, `algorithm`, `nonce`, `ciphertext` (the sealed value), `created_at`, `created_by`, `updated_at`, `updated_by` (user ids, null when no user did it). See [Secrets](#secrets). |
| `secret_key`   | One row, once the secret store has a data key: `source` (the key source that wrapped it), `algorithm`, `nonce`, `wrapped`, `created_at`. |
| `archived_conversations` | The conversations their user archived: (`channel_instance_id`, `conversation`) as the primary key, `archived_at`. No foreign key to sessions, since a conversation is a set of sessions. See [Conversations](#conversations). |
| `conversation_titles` | The titles users gave their conversations: (`channel_instance_id`, `conversation`) as the primary key, `title` (never empty). No foreign key to sessions, like `archived_conversations`. See [Conversations](#conversations). |
| `ssh_keys`     | The metadata of users' SSH keys: `id` (`AUTOINCREMENT`, never reused), `user_id`, `label`, `algorithm`, `public_key`, `fingerprint`, `created_at`, `last_used_at`. `UNIQUE (user_id, fingerprint)`. The private keys are secrets. See [SSH keys](#ssh-keys). |
| `ssh_known_hosts` | The SSH host keys workspaces trust, one set per environment instance: `id` (`AUTOINCREMENT`, never reused), `environment_instance_id`, `host` (lowercased, no brackets or port), `port`, `key_type`, `public_key` (base64 blob), `fingerprint`, `first_seen_at`, `first_workspace`, `first_agent`, `first_user` (null for a pinned key), `added_by` (the admin who pinned it, else null), `last_used_at`. `UNIQUE (environment_instance_id, host, port, public_key)`. See [Known SSH hosts](#known-ssh-hosts). |
| `users`        | The users: `id` (opaque, never changes), `username` (unique, `NOCASE`), `display_name`, `role` (`admin`, `member`), `state` (`active`, `disabled`), `timezone` (an IANA name, or null), `date_format` and `time_format` (the stored name of a format, or null for the default; the store keeps the text and the web channel decides what it means), `language` and `locale` (BCP 47 tags, or null for not set; the store keeps the text and `Users` checks it is well formed), `default_identity` (one of the user's identities, or null), `created_at`, `updated_at`, `last_sign_in_at` (when a web session was last started for the user, or null). See [Users](#users). |
| `user_identities` | The channel identities of users: (`namespace`, `native_id`) as the primary key, `user_id` (cascades), `verified_at`, `verification` (`link`, `admin`, `imported`), and `identity`, the generated joined `<namespace>:<native id>`, which is unique. |
| `users_imported` | One row, once the `[owner]` of `doozers.toml` was imported: `at`.                  |
| `user_invites` | The one-time invite and recovery links: `token_hash` (SHA-256 of the token), `user_id` (cascades), `kind` (`invite`, `recovery`), `created_by` (null for the operator, and set null when that admin is removed), `created_at`, `expires_at`, `used_at`. See [User invites](#user-invites). |
| `user_passwords` | The passwords users sign in with: `user_id` (primary key, cascades), `hash` (an Argon2id PHC string), `changed_at`. See [User passwords](#user-passwords). |
| `user_passkeys` | The passkeys users sign in with: `id` (`AUTOINCREMENT`, never reused), `user_id` (cascades), `credential_id` (unique across users), `credential` (the WebAuthn library's serialized credential, JSON), `kind` (`discoverable`, `non_resident`), `name`, `created_at`, `last_used_at`. See [User passkeys](#user-passkeys). |
| `passkey_fake_key` | One row, once a sign-in page has needed it: the 32-byte key stand-in credential ids are made with. See [User passkeys](#user-passkeys). |
| `oidc_providers` | The OpenID Connect identity providers admins configure: `id` (a slug, primary key), `display_name`, `issuer`, `client_id`, `client_secret` (the name of the secret in the secret store, or null), `scopes` (space-separated, `openid` among them), `enabled`, `created_at`, `updated_at`. See [OpenID Connect providers](#openid-connect-providers). |
| `user_oidc_connections` | Which provider account signs in as which user: (`provider_id`, `issuer`, `subject`) as the primary key, `user_id`, `connected_at`. `UNIQUE (provider_id, user_id)`. Both foreign keys cascade. |
| `user_link_codes` | The codes users send from a channel identity to link it: (`user_id` (cascades), `namespace`) as the primary key, `salt`, `code_hash` (SHA-256 of the salt and the code), `created_at`, `expires_at`, `attempts`. See [User link codes](#user-link-codes). |
| `instances`    | The plugin instances: `id` (`AUTOINCREMENT`, never reused), `kind` (`provider`, `channel`, `toolset`, `environment`), `name`, `deleted_at` (set on a tombstone), `plugin` (the plugin it is of, empty for a row that only names an instance), `owner` (the user who created it, null for a global instance), `settings` (JSON text: the settings that aren't secrets), `state` (a blob no kind of instance uses yet), `created_at`, `updated_at` (the stale-update token), `instance_key` (16 random bytes, never changed), `access_listed` (whether the users listed in `instance_access` are the only ones whose own agents may use a global instance, `0` for every user), `admin_disabled` (`1` while an admin has disabled an instance a user owns: it isn't started until an admin enables it, and removing it clears the flag). A unique index on (`kind`, `owner`, `name`, ignoring case) covers the rows that aren't deleted, with the global instances as one owner. See [Instances](#instances). |
| `instances_imported` | One row per kind, once the `[<kind>.<name>]` tables of `doozers.toml` were imported as instances: `kind`, `at`. |
| `instances_awaiting_import` | The instances imported before their settings could be: `instance_id`. A row ends when the settings are stored or an admin saves the instance. |
| `instance_access` | The users a listed global instance is open to: (`instance_id`, `user_id`) as the primary key. `user_id` has no foreign key: forgetting a user deletes their rows ([`instance_access_forget_user`](#forgetting-a-user)), and removing an instance deletes its rows. |
| `user_channel_identities` | The identities users linked through one of their own channel instances: (`channel_instance_id`, `namespace`, `native_id`) as the primary key, `user_id` (cascades), `verified_at`. They act as the user on that channel only, so `user_identities` never has them and only the router's per-channel lookup reads them. Removing the instance deletes the rows, as does forgetting the user. See [User link codes](#user-link-codes). |

`pairings` is deferred with multi-user support (PLAN 1.1, D49) and doesn't exist yet.

Deleting a session cascades to its messages and summaries and clears `session_id` in `inbox` and
`usage`, which keeps [forgetting a user](#forgetting-a-user) (PLAN 11.4) a matter of deleting rows.

## Sessions

A session is one conversation's history with one agent (PLAN 6.2), keyed by (agent, channel
instance, conversation id). Isolated job runs get keyless `job` sessions.

| Method                | Contract                                                              |
| --------------------- | --------------------------------------------------------------------- |
| `open_session`        | Returns the open session for a key, or creates it; the flag says which. Concurrent calls for one key create one session. |
| `create_job_session`  | A new keyless session for an isolated job run.                        |
| `find_open_session`   | The open session for a key, if any.                                   |
| `session`             | A session by id, open or ended.                                       |
| `end_session`         | Sets `ended_at` (`/new`, idle reset, end of a job run); `false` if already ended. The next `open_session` for the key starts a new session. |
| `open_sessions`       | Every open session, oldest first.                                     |
| `list_sessions`       | Sessions with their message counts (`SessionSummary`), newest activity (last message, else start) first; optionally one agent's, optionally with ended ones (admin `ListSessions`). |
| `latest_direct_session` | The direct session of a user with an agent on one of the given channel instances with the newest activity, open or ended: where a job finds the user's DM (PLAN 6.11). |
| `delete_session`      | Deletes a session with its messages and summaries; inbox and usage rows keep theirs with the session cleared (an isolated job run that replied `NO_REPLY`). |

`Session::last_message_at` is the `created_at` of the session's last message, for `idle_reset`.

## Messages and tool-result slots

Each message is one `messages` row: its `seq` (1, 2, ... per session), role, `content` as the JSON
array of `doozers_types::Block`, `meta` as JSON `MessageMeta`, and `created_at = meta.at`. Message
ids in the API are `StoredMessageId`.

The transcript invariant (every `ToolUse` has a `ToolResult`, PLAN 6.3) is kept with **slots**: a
slot is a `User` message row reserved for one `ToolUse` result, with `tool_use_id` set and `content`
null until it's filled. `append_messages` stores an assistant message and one slot per `ToolUse`
block (in block order, numbered right after it) in the same transaction. Filling a slot writes a
`User` message with one `ToolResult` block, so a loaded transcript is exactly what a provider needs;
adapters merge consecutive `User` messages where an API requires alternating roles (PLAN 5).

| Method                 | Contract                                                             |
| ---------------------- | -------------------------------------------------------------------- |
| `append_messages`      | Appends messages in one transaction, numbering them after the last; returns each one's id, seq, and slots. `NotFound` for a missing session; ended sessions still accept messages. |
| `fill_slot`            | Fills an empty slot with `ToolResult { content, is_error }`. `NotFound` if the id isn't a slot, `Conflict` if it's filled. |
| `fill_empty_slots`     | Fills a session's empty slots with an error result (`cancelled`, `denied`, `iteration limit`, ...). |
| `fill_all_empty_slots` | Startup recovery: the same for every session (`interrupted`); returns the sessions affected, so the core can tell each requester. |
| `load_history`         | The newest summary (highest `through_seq`) and every message after it. Empty slots come back as `Entry::EmptySlot`. |
| `recent_messages`      | The last N messages in order (a job's `dm_excerpt`).                 |
| `last_seq`             | The seq of the last message, 0 if none.                              |
| `truncate_messages`    | Deletes the messages after a seq and the summaries covering any of them (a `dm` job run that replied `NO_REPLY`). |
| `insert_summary`       | Stores a compaction summary of `from_seq..=through_seq`; rejects empty ranges, ranges past the last message, and a cut between a `ToolUse` and its slots. |

The store doesn't decide when to compact or what a synthetic result says; the agent loop does.

## Conversations

A conversation is every keyed session with one channel instance and conversation id, whatever the
agent, ended sessions included. The web channel reads its chat list and chat history this way, and
archives and deletes chats.

A conversation is archived while `archived_conversations` has a row for its instance and id. The row
is keyed like the conversation, so it covers sessions that `/new` or an idle reset start later.

| Method                  | Contract                                                            |
| ----------------------- | ------------------------------------------------------------------- |
| `channel_conversations` | A user's conversations on one instance, archived ones or the others, most recently active first (last message, else last session start), with when the first session started, the text of the first user message if it starts with a text block (filled slots skipped; a job run's prompt gives the job's own prompt, from `meta.job`, not the text the model reads), and the title its user gave it, if any. |
| `conversation_transcript` | In one read transaction: the last N transcript rows of a conversation's sessions that belong to the user, oldest first, each with its session (sessions in id order, then by `seq`; summarized messages included, as a transcript to show, not a prompt; empty slots as `Entry::EmptySlot`), and the `waiting` inbox rows routed to those sessions that are `queued` or `started`, oldest first. Another user's conversation reads as empty. A started row's message may be in the transcript already (its turn stores it). |
| `conversation_archived_at` | When a conversation was archived, or `None`.                     |
| `conversation_access`   | How a user stands to a conversation: `Unstarted` (no session), `Own` (every session, ended ones included, is the user's), or `Foreign` (any session is someone else's, or has no user). The web pages and the pump's check for web chats use it. |
| `open_conversation_access` | The same, counting only open sessions: a conversation is free once the sessions in it have ended. The pump's check for other channels, whose conversation ids can pass from one user to another. |
| `archive_conversation`  | Archives a user's conversation at `now`, keeping the first time if it's archived already; `false` if the user has no session in it. |
| `unarchive_conversation` | Removes the archive row of a user's conversation; whether there was one. `false`, changing nothing, if the user has no session in it. |
| `set_conversation_title` | Gives a user's conversation a title, replacing one it has, or clears it with `None`; `false`, changing nothing, if the user has no session in it. An empty title is an error: the caller trims and limits it. Archiving doesn't touch it. |
| `delete_conversation`   | In one transaction: refuses (`Busy`) while an inbox row of the user's sessions in the conversation is `queued` or `started`; otherwise deletes those sessions (with their messages and summaries), their inbox rows, the outbox rows going into the conversation, and its archive row and title. Usage rows stay without their session. Returns the agents the sessions were with, which name the conversation's workspaces, and whether it was archived; `NotFound` if the user has no session in it. |

None has an index of its own: they scan `sessions` (small: one row per conversation and reset).

## Search

`search` is an FTS5 table over messages for `memory_search` (PLAN 6.7). It holds the top-level
`Text` blocks of each message, joined by newlines; tool inputs and results, reasoning, and media are
left out. Three triggers on `messages` maintain it on insert, on update of `content` (so a tombstone
from [forgetting a user](#forgetting-a-user) replaces the old text), and on delete (including
deletes that cascade from a session). The extraction runs in SQL (`json_each` over `content`), so no
code path can forget to update the index. The tokenizer is `porter unicode61 remove_diacritics 2`:
English stemming, case and accent folding.

`Store::search(scope, query, limit)`:

- `SearchScope` always names the agent and can narrow by session kind, user, channel, and
  conversation. `SearchScope::direct(agent, user)` is a DM's scope (that user's direct sessions with
  the agent on every channel); `SearchScope::conversation` is a group's.
- The query is free text. Each word with a letter or digit becomes a quoted FTS5 string, and the
  words are OR-ed, so the model can't write a malformed query and BM25 ranks messages matching more
  and rarer words first.
- Each hit has the message's ids, seq, role, time, the session's channel and conversation, and a
  snippet with matches wrapped in `**`.

## Memory database

Each agent has its own database, `agents/<agent>/memory.db`, owned by `doozers-store`.
`MemoryStore::open(path, options)` opens it through the same connection machinery as `doozers.db`
(one writer, a pool of readers, the journal mode from `OpenOptions`, the `before_migrate` hook), but
it is a separate file with its own migration list, `crates/doozers-store/src/memory_migrations/`,
and its own `user_version` (`MEMORY_SCHEMA_VERSION`, independent of `SCHEMA_VERSION`). `MemoryStore`
wraps the handle and exposes only the memory methods, never `doozers.db`'s. `MemoryStore::path()`
and `MemoryStore::vacuum_into(dest)` (the same `VACUUM INTO` as `Store::vacuum_into`) are for the
backup code.

The first open creates the missing parent directories with mode 0700 and the file with mode 0600
(SQLite gives the `-wal` and `-shm` files the same mode). An existing file or directory keeps its
mode.

Schema (version 1):

| Table           | Columns and rules                                                                    |
| --------------- | ------------------------------------------------------------------------------------ |
| `memories`      | `id` (integer, what the model names a memory by), `content`, owner (`owner_kind` of `user`, `group`, or `none`, with `owner_user`, or `owner_instance` (the id of the group's channel instance in `doozers.db`) and `owner_conversation`; checks keep the columns consistent with the kind), `shared`, `core`, `created_at`, `updated_at`, `source_session`. |
| `memory_search` | FTS5 over `content`, `rowid` = memory id.                                            |

`source_session` is the `doozers.db` session the memory was written in. It is only recorded: the
session is in another file, so it isn't a foreign key, and it stays after the session is deleted.
Partial indexes serve the core totals: core memories of the shared scope, and private memories by
owner.

`memory_search` is an ordinary FTS5 table like `search`, with the same tokenizer
(`porter unicode61 remove_diacritics 2`). Three triggers on `memories` maintain it on insert, on
update of `content`, and on delete, so no code path can forget to update the index.

**Owner.** The owner is who created the memory: a user (internal user id), a group (channel instance
and conversation), or nobody (`none`: a config job, which has no requester). It is kept for shared
memories too, as their author. A group's instance is an id because the instance can be renamed;
another file can't hold a foreign key, but ids are never reused, so the id names the same instance
for good. The methods take and return the instance's name, the way other rows call it:
`<owner>:<name>` for a user's instance and a plain name for a global one. `MemoryStore` looks the id
up in the `instances` table of the `doozers.db` it was opened with, and a name with no live instance
matches no memory. A plain name finds a global instance only, so a user's `discord` never takes the
place of the global `discord`, and writing a memory for a user's instance that isn't there fails
with `NoSuchInstance`. A new instance that takes the name of a removed one starts with no memories.
An id with no row, which a restored copy of a database can have, shows as `(unknown instance <id>)`,
so the agent's other memories stay readable.

**Visibility.** Every method takes a `MemoryViewer`: the session's owner scope (`MemoryOwner::User`,
`Group`, or `None`) and `can_write_shared`, true for admins' turns, for config jobs, and for the
turns of a user agent's owner.

- A private memory is visible to viewers whose owner scope equals its owner exactly: one user's
  sessions, or one group conversation. Two users, two groups (same conversation id on another
  instance counts), and a user's DMs versus a group they're in are all separate.
- A shared memory is visible to every viewer.
- A config job (`None`) sees shared memories only. It can't write a private memory, which nothing
  could read back, so the `none` owner only ever has shared memories and has no core scope of its
  own.
- A memory the viewer can't see gives `Error::UnknownMemory`, the same error, with the same message,
  as an id that doesn't exist, so ids of other scopes' memories leak nothing. Visibility is checked
  before permissions, so a hidden id never reaches the shared-write check.
- Only a viewer with `can_write_shared` can create a shared memory, mark a private memory shared, or
  edit or forget a shared memory (including un-sharing it); the others get
  `Error::SharedWriteForbidden`. A shared memory keeps its author as owner. Un-sharing makes it
  private to the viewer who un-shared it.

**Methods** (`now` and `core_cap` are arguments, as elsewhere):

- `add(viewer, NewMemory, core_cap, now)`, `edit(viewer, id, MemoryEdit, core_cap, now)`,
  `forget(viewer, id)`, and `get(viewer, id)`. `edit` replaces the whole content and changes `core`
  and `shared` when set, and always sets `updated_at`. An edit that changes nothing is
  `Error::InvalidRequest`. `forget` deletes the row, keeping no history.
- `MemoryEdit.expected_updated_at` is an optional compare-and-swap for callers that show a memory
  and save it later (the web page). When set and the stored `updated_at` differs, `edit` fails with
  `Error::StaleMemory(id)` and changes nothing; the compare and the write are one transaction, so a
  change by another writer between the caller's load and save is always caught. The check runs right
  after the visibility check and before every other rule: an invisible or missing id is
  `UnknownMemory` even with a mismatching timestamp, and a stale edit never reaches the
  shared-write, empty-edit, or limit checks. Timestamps compare at the stored millisecond precision,
  so an edit made in the same millisecond as the one it follows isn't detected. The model's tools
  leave it `None`.
- `core_memories(viewer)`: the core memories the viewer sees as `CoreMemories`, the shared scope
  first and then the viewer's own, each ordered by id with its total characters.
- `list(viewer, limit)`: every memory the viewer sees (shared ones and its own private ones, core
  ones included), newest first by `updated_at`, then id newest first. At least one row is returned,
  like `recall`. It is the web page's listing; the same visibility as `recall`, so another user's or
  another group's private memories never appear.
- `group_owners()`: the group conversations that own private memories, as `MemoryGroup` (`instance`,
  `conversation`, `memories`), ordered by instance name and then conversation. Only private memories
  count: a shared memory a group authored is everyone's and doesn't list its group, and user-owned
  or ownerless memories never do. It isn't filtered by viewer; the caller restricts it (the web page
  shows it to admins only, who then lists a group's memories with a `MemoryViewer` for that group).
- `user_memories(user)` and `forget_user(user)` are for [forgetting a user](#forgetting-a-user), so
  they take no viewer. `user_memories` counts the user's private memories. `forget_user` deletes
  them and, in the same transaction, makes a shared memory they wrote ownerless (`owner_kind`
  `none`, no author), since it belongs to everyone; it turns on FTS5's `secure-delete` for
  `memory_search` first, so no word of a deleted memory stays in the index. It returns how many
  memories were deleted and how many lost their author, and does nothing the second time.
- `recall(viewer, query, limit)`: FTS5 over the visible memories, core ones included. The query is
  turned into FTS5 syntax as for transcript search: each word with a letter or digit becomes a
  quoted string (so `"`, `*`, `-`, `:`, `(`, `AND`, `NEAR` in the query are matched as text) and the
  words are OR-ed. A query with no words returns nothing. Results are ordered by BM25, then
  `updated_at` newest first, then id newest first. The caller clamps `limit`; at least one row is
  returned.

**Limits.** Each write is one `IMMEDIATE` transaction on the single writer connection, and the
limits are checked inside it, after the memory is read and before it's written, so no other write
can interleave:

- Content is trimmed and must not be empty (`Error::InvalidRequest`). It has at most
  `MAX_MEMORY_CHARS` (1,000) characters, counted as characters and not bytes
  (`Error::MemoryTooLong`).
- The core memories of one scope must total at most `core_cap` characters. A scope is the shared
  memories, or the private memories of one owner (a user, a group). An add or edit that would take a
  scope over the cap fails with `Error::CoreCapExceeded` and writes nothing. The error carries a
  `CoreOverflow`: the scope, its current core memories, their characters (`used`), the cap, and the
  overflow (how far over the rejected write would have gone), so the model can trim or demote some.
  An edit that grows a core memory, turns `core` on, or moves a core memory into a scope (sharing
  moves it into the shared scope, un-sharing into the viewer's own) is checked against that scope;
  the memory's old content never counts twice. A write that doesn't grow its scope's total is always
  allowed, so a scope that is over a lowered cap can still shrink.

Concurrent writers can't break the cap because the single writer connection runs the writes one at a
time (a test has 20 tasks adding core memories against a small cap).

## Inbox

Every acked inbound event is an `inbox` row (PLAN 8.5): the channel instance, the event id, the
routed session and sender, the whole event as JSON, and a state. `inbox_insert` uses
`ON CONFLICT (instance, event_id) DO NOTHING`, so inserting and deduplicating are one statement in
one transaction, and the core acks only after it returns. Duplicates return `None` and change
nothing.

```text
insert(queued) -> queued -> started -> done
                            started -> unknown   (startup recovery)
insert(done)                                     (dedupe key only: status events, dropped messages)
```

| Method                       | Contract                                                       |
| ---------------------------- | -------------------------------------------------------------- |
| `inbox_insert`               | Insert-or-dedupe; `state` must be `Queued` (with a session) or `Done`. |
| `inbox_entry`                | One row by id.                                                 |
| `inbox_queued`               | A session's queued rows, oldest first: the next turn's messages. |
| `inbox_sessions_with_queued` | Sessions with queued rows, by oldest row: the turns to run after a restart. |
| `inbox_start`, `inbox_finish` | Queued to started, started to done; all rows in the batch or none (`Conflict`, `NotFound`). |
| `inbox_discard` | Queued to done with no turn: the core drops the rows of a disabled user. |
| `inbox_interrupt`            | Startup: every started row becomes `unknown` and is returned, so the requester can be told. |
| `inbox_prune(before)`        | Deletes `done` and `unknown` rows received strictly before `before` (now minus 30 days). Queued and started rows are never pruned. |

## Outbox

Proactive sends wait in `outbox` until the channel accepts them or they expire (PLAN 6.11). A row is
due while `next_attempt_at <= now < expires_at`, and expired once `expires_at <= now`. The backoff
schedule belongs to the sender ([Outbox](outbox.md)); the store records attempts, the last error,
and the next attempt time. Only one sender loop may run, since rows aren't leased.

| Method               | Contract                                                               |
| -------------------- | ---------------------------------------------------------------------- |
| `outbox_enqueue`     | New row, due at `created_at`; `expires_at` must be later.              |
| `outbox_due`         | Due rows, earliest attempt first, up to a limit.                       |
| `outbox_next_wakeup` | The earliest `next_attempt_at` or `expires_at`, for the sender's sleep. |
| `outbox_retry`       | Records a failure: `attempts + 1`, `last_error`, next attempt time.    |
| `outbox_delete`      | Delivered, or its approval was resolved.                               |
| `outbox_expire`      | Deletes and returns expired rows, for logging instance, target, and kind.    |
| `outbox_expire_kind` | Deletes and returns every row of a kind, due or not: at startup, the prompts of approvals that died with the old process. |

## Jobs

Config jobs live in `agent.toml`; runtime jobs (from the `schedule` tool) are `jobs` rows with the
agent, the creator, and the scheduler's JSON `spec`, which the store doesn't interpret except for
`conversation.channel`, which is the `channel_instance_id` column ([Instances](#instances)). Their
ids use `AUTOINCREMENT`, so a deleted job's id is never reused. `job_runs` keeps the last run of
every job, keyed by agent and `JobKey`: `Config(id)` is stored as `config:<id>` and `Runtime(id)` as
`runtime:<row id>`, so config and runtime ids can't collide. A trigger deletes a runtime job's
`job_runs` row with the job.

| Method                               | Contract                                         |
| ------------------------------------ | ------------------------------------------------ |
| `job_create`                         | New runtime job.                                 |
| `job`, `jobs(agent?, creator?)`      | One job; jobs filtered by agent and creator, oldest first. |
| `job_update_spec`, `job_delete`      | `false` if the job doesn't exist.                |
| `agent_jobs_delete(agent)`           | Deletes the agent's runtime jobs and all its `job_runs` rows in one transaction (a removed agent, [Web Channel](web-channel.md#removing)); returns how many jobs. |
| `job_last_run`, `job_set_last_run`   | Read and upsert the last run time.               |

## Usage

`record_usage` stores one row per provider request (PLAN 11.7): time, provider instance, model,
agent, user, session, the four token counts of `doozers_types::Usage`, and the fallback flag.
`usage_by_agent(since)` sums requests, fallbacks, and tokens per agent;
`usage_by_model(since, until)` per agent, provider instance, and model (`since` inclusive, `until`
exclusive; the admin `UsageReport`). The prompt cache hit rate,
`doozers_types::Usage::cache_hit_rate`, is cache-read tokens over all input tokens (uncached input +
cache reads + cache writes), since `input_tokens` excludes cached tokens. Token counts above
`i64::MAX` are rejected, not truncated.

## Instances

`instances` gives each plugin instance (PLAN 7.2) an id that is never reused. Names are what people
see, and they won't stay unique across the install, so no row refers to an instance by name: rows
hold the id, as a foreign key. A name is unique per kind ignoring case, among the instances that
aren't deleted.

A removed instance keeps its row with `deleted_at` set, a tombstone. Rows that refer to it keep
their key, and its name is free for a new instance, which gets a new id. A name in a store method
always means the live instance of that name, so a new instance starts with no history.

- `ensure_instance(kind, name)` and `ensure_instances(...)` return the live instance of that name
  and create it if there is none. Doozers calls the second for every configured instance when it
  starts. A method that writes a row for a name does the same inside its transaction, so a name that
  no configuration mentions (a route to a removed channel) still gets a row.
- `instance(kind, name)` finds a live instance, and `instances()` lists every row, tombstones
  included.
- `remove_instance(kind, name, at)` leaves a tombstone, which keeps its `plugin` and loses its
  `settings`.

Migration 0028 creates the table and gives every exact spelling of every name the existing rows use
a row. Spellings that differ only in case can't all be live, so the all-lowercase one (else the
first in name order) stays live and the others are tombstones, which keep their rows. An empty name
gets a row too: the store refuses one, but a migration must not stop Doozers from starting.
Migration 0029 turns each name into a reference to the row, and rebuilds the tables to do it.
Migration 0031 adds the columns of a managed instance; every existing row starts with no plugin.
Migration 0032 adds `instances_awaiting_import`.

Every row has an `instance_key`: 128 random bits, given to the row when it is created (a trigger
does it, so no insert has to), kept by a rename, and left with a tombstone. It is neither the name,
which changes and which a new instance can take, nor the id, which two Doozers installs that share a
remote plugin server would both use. It is what tells one instance from every other to something
outside the database that keeps state for it. Migration 0033 adds the column, gives each existing
row a key, and adds the trigger.

### Managed instances

A row with a `plugin` is a managed instance: one the web UI creates, edits, and removes while
Doozers runs (providers, toolsets, and channels). A row with none only names an instance, for the
data that refers to it. `settings` is the JSON object of the settings that aren't secrets, keyed the
way the plugin's fields name them (a dotted key such as `imap.host` is a nested object). The store
keeps it as given and checks nothing: parsing and validating it is the core's business
(`doozers_core::instances`). Secrets never reach the store, they are in the secret store at
`instances/<id>/<field>`, or `users/<user>/instances/<id>/<field>` for an instance a user owns.
`owner` is null for a global instance and the user's id for one that user created.

Rows that refer to a channel instance by name (sessions, the inbox, the outbox, routes, runtime
jobs, workspaces, search scopes) call a global instance by its name and a user's by
`<owner>:<name>`, which no global name can be, because names never contain `:`. A user's `libera`
and the global `libera` are two channels with their own sessions and routes. The store finds an
instance's id from the name it is called by and reads the name back the same way. Writing a row for
a user's instance that isn't there fails with `NoSuchInstance` and never creates one: its owner
does.

| Method                                          | Contract                                       |
| ----------------------------------------------- | ---------------------------------------------- |
| `managed_instances(kind)`                       | The live instances of the kind that have a plugin, ordered by lower-cased name. |
| `instance_by_id(id)`                            | The live instance with the id.                 |
| `instance_create(kind, name, plugin, settings, now)` | Adds a global instance, or adopts the row that only names a live instance of that name, so the history of the name stays with it. `InstanceExists` if a managed instance has the name ignoring case. |
| `instance_update(id, settings, expected_updated_at, now)` | Replaces the settings and stamps `updated_at` with `now`, or just past the stored value if that is later. `StaleInstance` if `expected_updated_at` is set and differs. The compare and the write are one transaction. |
| `instance_restore(row)`                         | Writes a row's name, settings, and both times back, for a caller that has to undo a change. |
| `instance_unmanage(before)`                     | Makes an instance a row that only names one again, as `before` had it, for a caller that has to undo an `instance_create` that adopted such a row. |
| `instance_create_owned(kind, owner, name, plugin, settings, now)` | Adds an instance a user owns. Names are unique per owner and kind, ignoring case, and never checked against the global instances' or another owner's: `InstanceExists`. |
| `instance_rename_owned(id, new, now)`           | Renames an instance a user owns. Rows that refer to it do so by its id. |
| `remove_instance(kind, name, at)`, `remove_owned_instance(kind, owner, name, at)` | Turn the live instance into a tombstone. A global instance's access list is forgotten. |
| `instances_forget_user(user, kind, at)`         | Tombstones every live instance of the kind the user owns and gives every row of theirs of that kind no owner, with the name `my:<name>`, which no live instance can have. Their instances of another kind keep their owner, for that kind's own step. Idempotent. What removing a user does last for their instances of a kind. |
| `instance_admin_disabled(id)`, `instance_admin_disabled_set(id, disabled)` | Whether an admin disabled the live instance, and sets it. `NoSuchInstance` for an instance that isn't live; `InvalidRequest` when setting it on a global instance. |
| `instance_access(id)`, `instance_accesses(kind)` | The `Access` of a live global instance (`Everyone`, or `Users(set)`), or of every listed instance of a kind. `NoSuchInstance` for an instance that isn't live and global. |
| `instance_access_set(id, access)`               | Replaces who may use the instance in their own agents, in one transaction. |
| `instance_create_with_access(kind, name, plugin, settings, access, now)` | `instance_create` that writes the access in the same transaction as the row, so a new instance is never seen with another. |
| `instance_access_of(user)`, `instance_access_forget_user(user)` | The live instances whose list names the user, and the same with the user taken out of every list. A list this empties stays listed, so no user's agents use the instance. Idempotent. |
| `instance_awaiting_import(id)`                  | Whether the instance was imported before its settings could be, and still waits for them. |
| `instance_import_complete(id, settings, now)`   | Stores the settings of an instance that waits for them, stamps it, and ends the wait, in one transaction. `None`, changing nothing, if it doesn't wait (an edit or an earlier completion ended it). |
| `instances_imported(kind)`                      | Whether the import below has run.              |
| `instances_import(kind, instances, now)`        | Runs the import once.                          |
| `instances_import_awaiting(kind, instances, awaiting, now)` | The import with instances that wait for their settings: each of `awaiting` is stored and marked in the same transaction. |

`instances_import` is the one-time import of the `[<kind>.<name>]` tables, with the same shape as
the [routes](#routes) and [plugin connections](#plugin-connections) imports. If `instances_imported`
has no row for the kind it inserts one, and makes each instance given an instance of its plugin,
unless a managed instance already has its name. The marker and the rows are one transaction. It
returns how many instances it stored, or `None` when the import had run before, whatever it was
given. `instances_import_awaiting` marks the instances it is given as awaiting in
`instances_awaiting_import`: a channel's plugin says which of its table's settings are secrets, so
the channel is stored with no settings until the plugin has answered, and `instance_import_complete`
stores them. `instance_update` ends the wait too, because what an admin saved is the instance's
settings.

### What refers to an instance

The store's operations take the kind and touch only that kind's columns. Their methods still take
and return names, and look the id up (or create the row) inside the transaction.

- A channel is referred to by `sessions.channel_instance_id`, `inbox.instance_id`,
  `outbox.instance_id`, `workspaces.channel_instance_id` (the channel of a conversation that owns a
  workspace; a job run's workspace has none), `routes.channel_instance_id`,
  `archived_conversations.channel_instance_id`, `conversation_titles.channel_instance_id`, and
  `jobs.channel_instance_id`, the channel of the conversation a runtime job was scheduled in.
  `Store::job` puts it back into the spec's `conversation.channel`.
- A provider is referred to by `usage.provider_instance_id` and by `messages.provider_instance_id`,
  the provider that wrote an assistant message. `MessageMeta::provider` is that instance's name in
  the stored messages the store returns, and isn't in the `meta` column.
- An environment is referred to by `workspaces.environment_instance_id` and
  `ssh_known_hosts.environment_instance_id`.
- A toolset is referred to by none of these.

Nothing else holds one: `inbox.payload` and `outbox.payload` carry conversations and text but no
instance name, and identities use the namespace the channel reports, not the instance name.

### Renaming

`instance_rows(kind)` returns, per name of a live instance, how many rows of that kind refer to it:
sessions, inbox, and outbox rows, and workspaces for a channel, usage rows for a provider,
workspaces and known SSH hosts for an environment, and nothing for a toolset, which the database
doesn't key by name. Workspace rows count in every state, so a `deleted` row the sweep hasn't pruned
yet still holds its environment. It's what the rename command reads to see which names have data. It
leaves routes out on purpose: routes are settings, not data, and a route to a removed instance is
kept (the routes page flags it), so counting it would keep that name from being given to another
instance. The rename of a channel instance is the instance manager's, and routes refer to the id.
The rows of a tombstone don't count.

`rename_instance(kind, old, new, hook)` is one update of the instance's `instances` row, in one
`IMMEDIATE` transaction that runs `hook` after the update and before the commit. No other row
changes, because none of them holds the name. It returns how many rows refer to the instance
(counted before the update), which is what the commands print. Rows of another kind with the same
name aren't touched. A rename stamps the instance's `updated_at`, so a form opened before is stale.
A failing hook rolls the update back and comes back as `Error::Hook`; the caller does its filesystem
work in the hook, so that work and the rename succeed or fail together. The caller still has to undo
that work if the commit itself fails.

It refuses with `Conflict` if rows of that kind already refer to an instance named `new`, so two
instances' data are never merged (a runtime job whose conversation is on `new` counts, as
`RenamedRows::jobs`, and so do an archived chat and a chat title, as
`RenamedRows::archived_conversations` and `RenamedRows::titles`). An instance named `new` with no
data, such as a configured instance that never ran, gives up the name: it becomes a tombstone, and
the routes that named it name the renamed instance. Routes don't count as data
(`RenamedRows::routes` counts the routes of the renamed instance).

## Web sessions

`web_sessions` backs the login cookie (PLAN 3.4). The store hashes the cookie token with SHA-256 and
keeps only the hash, so a database copy can't be replayed as a login. The token is random with at
least 128 bits of entropy, so a plain hash suffices. `web_session_create` (`Conflict` on a token
collision) takes the `SignInMethod` the session signed in with, which `web_session(token, now)`
(only unexpired sessions) returns with it. Then `web_session_delete` (logout) and
`web_sessions_expire(now)`. The 30-day lifetime is the caller's `expires_at`. `web_session_create`
also sets `users.last_sign_in_at` to the session's creation time, in the same transaction, because a
session is deleted by logout, revocation, and expiry and so can't say when the user last signed in.
The router's `UserList` snapshot doesn't carry the time: the admin pages read it from the store
(`user`, `users`), because nothing replaces the snapshot when a session starts.
`user_logins_revoke(user)` deletes every session and every unspent invite or recovery link of a user
in one transaction, which is what disabling one does (and enabling one again, for what a failed
disable left). `web_session_create` refuses a disabled user (`Error::UserDisabled`) in the same
transaction as the insert, so a sign-in that was under way when the user was disabled can't leave a
session that is valid again once they are enabled. Sessions that existed before the column was added
are `recovery`, since the one-time login link they came from is what a recovery link replaced.

Each session also has an opaque `id`, 32 random hex digits made by the database when the row is
inserted. It has nothing to do with the token or its hash, so the account page can list and revoke
sessions without showing anything that could log someone in. `web_sessions_of(user, now)` lists a
user's unexpired sessions, newest first. `web_session_revoke(user, id)` deletes by user and id
together, so another user's id finds nothing (`false`). `web_session_seen(token, now)` sets
`last_seen_at`; the caller decides how often, because a write for every request would be a cost for
nothing. `web_session_reverified(token, now)` sets `reverified_at`, the time the user last proved
who they are again in that session, which tells the caller whether the user proved it recently
enough. The migration rebuilt the table to make `id` `NOT NULL` and `UNIQUE`, and gave every
existing session an id.

## Routes

`routes` is the ordered list of routing rules (PLAN 6.1); the first rule that matches a conversation
wins, so `position` is the order. The store keeps the rules as written and checks only their shape
(a non-empty channel, conversation, and agent, a known kind). That the channel instance and the
agent exist, and that no rule hides a later one, is checked by the core before it writes
(`Docs/technical/identity-and-routing.md`).

| Method                                  | Contract                                                         |
| --------------------------------------- | ---------------------------------------------------------------- |
| `routes`                                | Every route in order, with its id.                               |
| `route_insert(at, route)`               | Inserts at an index (past the end appends); returns the id.      |
| `route_update(id, route)`               | Replaces a rule, keeping its place; `false` if there is no such route. |
| `route_remove(id)`                      | Deletes a route; `false` if there is none.                       |
| `routes_remove_instance(id)`            | Deletes every route that names the channel instance, live or a tombstone, and returns how many. |
| `route_move(id, to)`                    | Moves a route to an index; `false` if there is none.             |
| `routes_imported`                       | Whether the import below has run.                                |
| `routes_import(routes, now)`            | The one-time import, below.                                      |

Every method keeps `position` dense (0, 1, 2, ...) inside its transaction. Ids are stable, so a form
that names a route can't act on a different one after the list changed.

`routes_import` is the import of the `[[routes]]` of `doozers.toml` (PLAN 11.2). If
`routes_imported` has no row it inserts one, and stores the routes in order unless routes exist
already; it returns how many it stored. If the row exists it does nothing and returns `None`, even
when `routes` holds something new and even when every route has since been deleted: the marker, not
the table being empty, says the import happened. A config with no `[[routes]]` still records the
import.

## Users

`users` and `user_identities` hold who uses this Doozers and which channel identities are theirs
(PLAN 1.1, 3.2). A user's `id` is opaque and never changes: sessions, inbox, usage, and outbox rows,
memories, and secret paths name it, so nothing is rewritten when a username changes. The user that
`[owner]` described keeps the id `owner`. `username` is unique without regard to ASCII case. The
store takes the id the caller gives and forgets it when `user_delete` removes the user, so the core
must never give a deleted user's id to another user (random ids do not) and must delete everything
keyed by it with the user.

An identity belongs to one user. `(namespace, native_id)` is the key, and `identity`, the two joined
with `:`, is unique as well. A namespace can contain `:` (`irc:libera.chat`), so two splits of one
string are one identity, and the unique `identity` refuses the second. The import records an
identity's namespace as the part before its first `:`, as the import can't tell where a namespace
ends. Matching never depends on the split: the core compares joined strings
([Identity and routing](identity-and-routing.md#matching-identities)). `verification` says how the
identity was established: `link` (the user sent a link code from it), `admin` (an admin or the
operator set it, such as a proxy login identity), or `imported`.

An identity is stored in its canonical form, `canonical_identity`: the domain of an `email` identity
(first segment `email`, after the last `@`) is lowercased, as the core compares it, so one sender
can't belong to two users by differing in the case of a domain. Other identities are exact.

The store checks the shapes the schema can: ids, usernames, and identities are unique, and a default
identity is one of the user's identities. What a username may look like, which time zones exist, and
who may do what are for the layer above the store to decide. One rule about roles is the store's,
because it must hold when changes race: the last active admin (role `admin`, state `active`) can't
be disabled, demoted, or deleted. `user_set_state`, `user_set_role`, and `user_delete` check it
inside the write transaction of the change.

| Method                                  | Contract                                                         |
| --------------------------------------- | ---------------------------------------------------------------- |
| `users`                                 | Every user with their identities, oldest first.                  |
| `user(id)`                              | One user, or `None`.                                             |
| `user_create(user, identities, now)`    | Creates an active user with identities verified at `now`. `Error::UserIdTaken`, `Error::UsernameTaken`, or `Error::IdentityTaken` store nothing. The default identity must be one of the identities. |
| `user_set_state(id, state, now)`        | Sets `active` or `disabled`; `Error::NoSuchUser` if absent. `Error::LastAdmin` for disabling the last active admin. |
| `user_set_role(id, role, now)`          | Sets `admin` or `member`; `Error::NoSuchUser` if absent. `Error::LastAdmin` for demoting the last active admin. |
| `user_profile_set(id, display_name, preferences, now)` | Sets the display name and preferences (`UserPreferences`: time zone, date format, and time format, each none for the default) a user edits on their account page. `Error::NoSuchUser` if absent, `Error::InvalidRequest` for an empty display name. |
| `user_details_set(id, username, display_name, preferences, now)` | Sets the username, display name, and preferences together, which an admin edits on the user's page. `Error::UsernameTaken` if another user has the username in any case (the user's own can change case), `Error::InvalidRequest` for an empty username or display name, `Error::NoSuchUser` if absent. Nothing changes when it fails. |
| `user_delete(id)`                       | Deletes the user and, by cascade, their identities, invite links, link codes, password, passkeys, and OpenID Connect connections, clears `created_by` on the links they made, and returns the user as it was; what else the user owns (web login sessions, conversations, memories, secrets, workspaces) stays, and [forgetting the user](#forgetting-a-user) deletes it first. `Error::NoSuchUser` if absent, `Error::LastAdmin` for the last active admin. |
| `user_identity_add(id, identity, now)`  | Adds an identity; the user's first becomes their default. `Error::IdentityTaken` if any user has it. |
| `user_identity_remove(id, identity, now)` | Removes an identity, named as `<namespace>:<native id>`. If it was the default, the oldest one left is, or there is none. |
| `user_default_identity_set(id, identity, now)` | Makes one of the user's identities their default. `Error::NoSuchUser` if absent, `Error::NotFound` if they don't have it. |
| `user_proxy_identity_set(id, namespace, login, native_id, now)` | Sets the identity a trusted proxy logs the user in as, verified as `admin`, or none: it replaces the user's other identities in `namespace` except `login`, in one transaction, so a refused identity (`Error::IdentityTaken`) leaves the old one. If the user has the identity already, it is only verified as `admin`. |
| `users_imported`                        | Whether the import below has run.                                |
| `users_import(owner, now)`              | The one-time import, below.                                      |

`users_import` is the import of the `[owner]` of `doozers.toml` (PLAN 11.2). It takes the identities
as joined strings and splits each at its first `:`. If `users_imported` has no row it inserts one
and creates the user, with its identities stored as `imported`, unless users exist already; it
returns whether it created the user. If the row exists it does nothing and returns `None`, even when
`owner` holds something new and even when every user has since been deleted: the marker, not the
table being empty, says the import happened. A config with no `[owner]` still records the import, so
a fresh install's first admin, made by `doozers admin login-link`, is never followed by an import.

## User invites

`user_invites` holds the one-time links that sign a user in: an `invite` sets up a new account, and
a `recovery` link gets a user who lost every sign-in method back in (PLAN 3.4). Like
[web sessions](#web-sessions), the table keeps only the SHA-256 of the 256-bit token, so a database
copy can't be used to sign in. A link lasts until `expires_at`, which the caller sets 72 hours after
`created_at`, and works once. A link that is spent stays in the table, with `used_at`, until it
expires. `created_by` is the admin who made the link, and null for the operator's
`doozers admin login-link`.

| Method                                                                 | Contract                                                         |
| ---------------------------------------------------------------------- | ---------------------------------------------------------------- |
| `user_invite_create(token, user, kind, created_by, now, expires_at)`   | Stores a link. `Error::NoSuchUser` if the user or `created_by` doesn't exist, `Error::Conflict` for a token collision. |
| `user_invite(token, now)`                                              | The link, if it exists, is unused, and hasn't expired. Doesn't use it up. |
| `user_invite_redeem(token, now)`                                       | Marks the link used and returns it, in one statement, so of two requests with the same token one gets `None`. |
| `user_invites_expire(now)`                                             | Deletes every expired link, used or not.                         |

## User link codes

`user_link_codes` holds the codes a user sends from a channel identity to prove it is theirs (PLAN
3.2). A code is for one user and one identity namespace, and a user has one per namespace: making a
code replaces the one they had, so the page that shows the codes has at most one row for a channel.
The table keeps only `SHA-256(salt ‖ code)`, with a random 16-byte salt for each code, so a database
copy can't be read for the code. That is all the hash guarantees: the code has 40 bits, so someone
with a copy could find it by brute force in minutes, and a backup is safe because a code expires
within 10 minutes. What protects a code is that it lives 10 minutes (`expires_at`, set by the core)
and gets few guesses (`attempts`). A code that is used is deleted. One that expired stays, so the
page can say so, until the core prunes it.

`user_link_code_redeem` does everything one `/link <code>` message needs in a single write
transaction. It reads the codes that haven't expired, have fewer than `max_attempts` wrong guesses,
and belong to an active user, and finds the one whose namespace and salted hash match. If there is
one, it adds the identity to the code's user (verified as `link`, through the same step as
`user_identity_add`) and deletes the code. If the identity is taken, the transaction fails with
`Error::IdentityTaken` and the code stays. If there is none, it adds one to `attempts` of every
pending code in the sender's namespace, because a wrong code can't be told apart from a guess at any
of them, and a code for another namespace can't be what the sender guessed at. So two messages with
one code can't both link, and a code is never used up by a link that failed.

With `channel`, the `<owner>:<name>` of a user's own channel instance, which a message through that
channel sets, the redemption is scoped to the channel. The owner of a channel decides which sender
it reports (an IRC server of their own, a mailbox they can write into), so what they link through it
is theirs on that channel and nowhere else.

- Only the owner's codes are read, and a wrong code is counted against the owner's code alone. A
  code of another user sent through the channel is a wrong code.
- The identity goes into `user_channel_identities`, not `user_identities`. It is never one of the
  user's identities, and no other channel, outbox lookup, or admin page reads it.
- Whether another user has the same identity elsewhere doesn't matter. `Error::IdentityTaken` is for
  an identity that is linked on the same channel already.
- A channel that isn't live refuses the link (`LinkRedeemed::Refused`), and the name of a global
  instance is `Error::InvalidRequest`.
- Removing the channel instance and forgetting the user delete the rows, and so does revoking one
  link, which the owner does on the channel's page.

| Method                                                                 | Contract                                                         |
| ---------------------------------------------------------------------- | ---------------------------------------------------------------- |
| `user_link_code_create(user, namespace, code, salt, now, expires_at)`  | Stores a code, replacing the user's code for the namespace. `Error::NoSuchUser`, or `Error::InvalidRequest` for an empty namespace or code or an `expires_at` that isn't after `now`. |
| `user_link_codes(user)`                                                | The user's codes (namespace, created, expires, attempts), expired ones included, by namespace. |
| `user_link_code_redeem(namespace, native_id, code, now, max_attempts, channel)` | Links the identity or counts a wrong guess, as above. Returns `LinkRedeemed::Linked(user)` or `LinkRedeemed::Refused`. |
| `user_channel_identities()`                                            | Every identity linked through a live channel instance, as (`channel`, `identity`, `user`, `verified_at`), with the channel as `<owner>:<name>`. |
| `user_channel_identities_of(channel)`                                  | The same for one channel instance, by id. The channel's page lists them. |
| `user_channel_identity_remove(channel, identity)`                      | Deletes one link of a channel instance (`identity` is the joined `<namespace>:<native id>`); `false` if there was none. The owner revokes a link this way. |
| `user_link_codes_prune(cutoff)`                                        | Deletes the codes that expired at or before `cutoff`.            |

## User passwords

`user_passwords` holds the password a user signs in with: one row per user at most, with the
Argon2id hash as a PHC string (`$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`), so the salt and the
cost parameters travel with it, and `changed_at`. It is a table and not the [secret store](#secrets)
because a secret is a value Doozers hands back out, and nothing can recover a password from its
hash. The row goes when the user does. The store doesn't parse or check the string, and never sees a
password: hashing and checking belong to the caller. The web channel does them on a blocking thread
([Passwords](web-channel.md#passwords)).

| Method                                    | Contract                                                              |
| ----------------------------------------- | --------------------------------------------------------------------- |
| `user_password_set(user, hash, now)`      | Sets the hash, replacing the user's old one. `Error::NoSuchUser` if the user doesn't exist, `Error::InvalidRequest` for an empty string. |
| `user_password(user)`                     | The `StoredPassword` (`hash`, `changed_at`), if the user has one.     |

## User passkeys

`user_passkeys` holds the passkeys users sign in with, any number per user. The row keeps the
authenticator's `credential_id`, which is unique across all users because a sign-in finds the user
by it, and the `credential`: the JSON the WebAuthn library serializes for a `Passkey` (public key,
signature counter, backup flags, and the transports the browser reported). The store never parses
it. `kind` is `discoverable` for a passkey made with "Add a passkey" and `non_resident` for one made
with "Add a non-resident key" on the web channel's setup page. The rows go when the user does.

`passkey_fake_key` is one row of 32 random bytes. The login page answers a username that has no
passkeys, real or not, with credential ids made up from this key and the name, so the answer doesn't
say which usernames exist. The ids must be the same after a restart, or the change would tell
made-up ids from real ones, so the key is stored.

| Method                                         | Contract                                                      |
| ---------------------------------------------- | ------------------------------------------------------------- |
| `user_passkey_add(new, now)`                   | Adds a passkey and returns it. `Error::NoSuchUser` if the user doesn't exist, `Error::Conflict` if any passkey has the credential id, `Error::InvalidRequest` for an empty credential id, credential, or name. |
| `user_passkeys(user)`                          | The user's passkeys, oldest first.                            |
| `user_passkey_by_credential(credential_id)`    | The passkey with that credential id, whoever it belongs to.   |
| `user_passkey_used(id, credential, now)`       | Stores the new serialized credential (its counter moved) and `last_used_at`; `false` if there is no such passkey. |
| `user_passkey_rename(user, id, name)`          | Renames the user's passkey; `false` if the user has no such passkey (another user's id is none). `Error::InvalidRequest` for an empty name. |
| `passkey_fake_key(candidate)`                  | The stored stand-in key; if none is stored, stores `candidate` and returns it. |

## OpenID Connect providers

`oidc_providers` holds the identity providers an admin configures, and `user_oidc_connections` says
which account at a provider signs in as which user. The store keeps only what the admin typed. The
provider's endpoints, keys, and signing algorithms come from its discovery document, which the core
fetches ([OpenID Connect](web-channel.md#openid-connect)), and the client secret is in the
[secret store](#secrets) under the name in `client_secret`, never in this table.

A connection is the account `subject` at the `issuer`, under the provider the sign-in came through.
A sign-in is matched on exactly those three and never on an email address or a name, because the
subject is the only stable id a provider promises. A provider's current issuer is the one looked up,
so after an admin changes it the old connections stay in the table without matching anything, and
match again if the issuer is changed back. A user has one account per provider: connecting another
replaces it. Removing a provider removes its connections, and so does removing a user.

| Method                                                        | Contract                                                  |
| ------------------------------------------------------------- | --------------------------------------------------------- |
| `OidcProviderSettings::validate()`                            | The check `add` and `update` make, for a caller that must know before it changes anything else. |
| `oidc_provider_add(id, settings, now)`                        | Adds a provider and returns it. `Error::InvalidRequest` for an id that isn't a slug (`is_provider_id`) or settings that are blank, have control characters, or whose scopes lack `openid`; `Error::Conflict` if the id exists. |
| `oidc_provider_update(id, settings, now)`                     | Replaces every setting; `None` if there is no such provider. |
| `oidc_provider_set_enabled(id, enabled, now)`                 | Enables or disables; `false` if there is no such provider. |
| `oidc_provider_remove(id)`                                    | Removes the provider and its connections; `false` if there is no such provider. |
| `oidc_provider(id)`, `oidc_providers()`                       | One provider, or all of them by display name.             |
| `user_oidc_connect(provider, issuer, subject, user, now)`     | Connects the account, replacing the user's connection to that provider. The same account again changes nothing. `Error::NoSuchUser`, `Error::NotFound` (the provider), `Error::Conflict` (the account is another user's), `Error::InvalidRequest` (an empty issuer or subject, or a subject over 255 characters). |
| `user_oidc_user(provider, issuer, subject)`                   | The user the account is connected to, if any.             |
| `user_oidc_connections(user)`                                 | The user's connections, oldest first.                     |
| `oidc_connection_count(provider, issuer)`                     | How many accounts are connected with that issuer.         |
| `oidc_provider_connection_count(provider)`                    | How many accounts are connected, whatever their issuer: what removing the provider forgets. |

## Removing a sign-in method

A user's sign-in methods are the password (`user_passwords`), their passkeys (`user_passkeys`), and
their connections to identity providers (`user_oidc_connections`). Removing one is
`user_sign_in_method_remove(user, method, passkeys_work)`, with a `SignInMethodRef` (`Password`,
`Passkey(id)`, or `Oidc { provider }`). It returns `false` when the user doesn't have the method,
and another user's passkey id is no passkey of theirs. It refuses with `Error::LastSignInMethod` to
remove the only method that can sign the user in, and the check runs in the removal's own
transaction, so two removals at once can't take both of the last two.

A method counts when it can sign the user in now: the password always, and a connection while its
provider is enabled and still has the issuer the connection was made under. Passkeys count only when
the caller passes `passkeys_work`, because whether they can sign anyone in depends on the install
(the web channel needs a `public_url` that is a domain name on a secure origin), which the store
can't know. `user_sign_in_methods_usable(user, passkeys_work)` returns that count, so a page can say
that a user has one way left without counting again. Removing a method that doesn't count is always
allowed. A user with no method at all, such as one who was just invited and signs in with a link, is
never asked to keep one. The proxy login isn't a method of the user's: an admin sets it, and it
works only where a trusted proxy is set up, so it doesn't keep the last method from being refused.

## Forgetting a user

Removing a user from the web UI forgets their data (PLAN 11.4). The database's half is these store
methods, which the core calls in an order that a failed removal can be finished from.

| Method                   | Contract                                                                  |
| ------------------------ | ------------------------------------------------------------------------- |
| `user_data(user)`        | Counts what the next method changes, as `UserData`: one number per kind of row. The `identities` count is the user's row's to delete, not the next method's. |
| `user_data_forget(user)` | Changes it all in one transaction, and returns `UserDataDeletion::Done` with what it counted, the group sessions whose summaries it deleted, and the (channel instance, conversation) of the deleted direct sessions, or `UserDataDeletion::Busy`, changing nothing, while an inbox row of the user's, or one routed to their sessions, is `queued` or `started`. Idempotent: a second call finds nothing. |
| `user_session_ids(user)` | The ids of the sessions the previous method deletes, for the state in memory that is keyed by them. |
| `user_workspaces(user)`, `workspaces_forget_user(user)` | The workspace rows, [below](#workspaces). |
| `MemoryStore::user_memories(user)`, `MemoryStore::forget_user(user)` | The user's rows in an agent's `memory.db`, [above](#memory-database). |

`user_data_forget` does this, in this order:

- **Signs the user out and revokes their links.** Their link codes, invite and recovery links,
  passkeys, password, OpenID Connect connections, and web sessions are deleted. The links they made
  for others stay, with no creator.
- **Deletes their work.** Their runtime jobs (the trigger deletes the `job_runs`), their `inbox`
  rows and the inbox rows routed to their sessions, and their `outbox` rows and the ones addressed
  to one of their identities.
- **Handles group sessions.** A message the user sent in a `group` session (a user message whose
  `meta.sender` is theirs) keeps its row and its place in the transcript, but its content becomes
  one text block, `TOMBSTONE`, and its sender is removed, so an assistant message answering it still
  follows a message. Every summary whose range covers one of those messages is deleted. Summaries
  are cumulative (each covers everything from the first message), so that is every summary from the
  first one that reached the message on, and the session's history is the raw messages again, which
  may not fit a model's context. The core writes the summaries again from the tombstoned messages
  with its usual compaction, and the sessions it must do that for are the ones returned. A summary
  whose range stops short of those messages stays. The `search` index follows by its triggers. The
  token usage the assistant's messages in those sessions recorded is removed (`meta.usage`): it was
  measured against the summaries just deleted, and compaction's estimate would trust it.
- **Deletes their sessions.** Every session of the user that isn't a group's (direct sessions, and
  the sessions of the runs of their jobs) goes, and messages and summaries cascade. A group session
  that names the user as its user loses only the name. The archive and title rows of a conversation
  that has no session left are deleted.
- **Clears the rest.** `usage.user_id` becomes null, so the token counts stay; the SSH key rows are
  deleted; `ssh_known_hosts.first_user` and `added_by`, and `secrets.created_by` and `updated_by`,
  become null.

FTS5 keeps a deleted row's words in the index as delete markers until its segments are merged. So
that none of the user's words stay in the files, `user_data_forget` turns on FTS5's `secure-delete`
option for `search` before it deletes, and `MemoryStore::forget_user` does the same for
`memory_search`. The option is stored in the index, so it applies to every later delete too, and
setting it again does no harm; a merge of the whole index, which would hold the only writer, isn't
needed. Words of messages deleted before the first forget may stay in older segments until SQLite
merges them. SQLite also keeps what a delete frees in the file until the pages are reused or the
database is copied with `VACUUM INTO`, which `doozers backup` does, so a backup doesn't hold the
freed pages.

`doozers_core::forget::Forgetter::forget(acting, user)` runs the whole operation around those
methods. It is made to be run again after a failure, since a removal that stops halfway leaves the
user disabled:

1. It refuses (`Busy`, nothing changed) while the user is being worked for: a turn is running that
   they asked for or in a session of theirs, a holder (a job's turn or reply), or messages queued
   (`DaemonUserActivity`: `Sessions::user_busy`, and `Scheduler::user_busy` for a run of a job they
   made, an isolated run's turn included, which the session manager doesn't know; and
   `user_data_forget`'s own check). It doesn't stop the turn: the admin has the user send `/stop`,
   or waits. It refuses the admin's own removal (`Yourself`).
2. It disables the user. The last-active-admin guard is this step (`LastAdmin`, nothing changed). A
   disabled user can't sign in and their messages are dropped, so no new work starts. It looks for
   work again; if it finds some, it makes a user who was active active again, and refuses.
3. It calls `user_data_forget`, then denies the user's pending approvals
   (`ApprovalBoard::forget_user`) and tells the scheduler their jobs are gone, which stops them.
4. It deletes their workspaces through the plugins (`Workspaces::delete`, with the reason
   `chat_deleted` for a conversation's and `job_run_ended` for a job run's), then calls
   `workspaces_forget_user`. A plugin that can't be reached leaves the workspace `deleting`, which
   the sweep finishes.
5. It stops and removes the instances the user owns, each through the manager of its kind
   (`ForgetOptions::instances`, [Instances](instances.md#instances-users-own)), which deletes the
   instance's secrets and data. After each manager, it calls `Store::instances_forget_user` for the
   manager's kind, which turns the user's remaining live rows of that kind into tombstones with no
   settings, clears the owner of every row, and names each `my:<name>`, so the usage history that
   refers to an instance by id outlives the user without them. The call finds nothing the second
   time. An instance that its manager refuses to remove, one of a locked plugin, is logged and
   skipped, so it can't keep the user from being removed. The model providers aren't in this step:
   step 7 removes them.
6. It deletes every secret under `users/<user>/` in the secret store, SSH keys included.
7. It removes the model providers the user owns through the provider manager (`owned_rows`, then
   `remove` for each, which stops and withdraws the provider and deletes its secrets), then calls
   `instances_forget_user` for the provider kind, which gives the tombstones no owner and the name
   `my:<name>` and leaves the user's instances of another kind to that kind's own step. It takes the
   user out of every global provider's access list (`forget_access`, which also tells the registry).
   Running it again finds nothing to do.
8. It deletes the agents the user owns (`AgentConfig::owner`), one by one, holding the agent
   manager's lock so that none is created or edited meanwhile. Each is taken out of the running
   configuration (`LiveConfig::remove_agent`), its `memory.db` is closed (`MemoryDbs::close`), its
   runtime jobs and last-run times are deleted (`agent_jobs_delete`), and `agents/<agent>/` is
   renamed atomically to `agents/.<agent>.deleting`, which config loading skips like any dot name,
   and then deleted with everything in it, shared memories included. The rename comes first so a
   deletion that fails partway can't leave an `agents/<agent>/` without its `agent.toml`, which
   would stop the next start. The directory is deleted, not moved to `trash/agents/` as an admin's
   removal of an agent does, because the memories are the user's data and the trash isn't read by
   Doozers or backed up. If the jobs or the rename fail, the agent is put back in the configuration
   (`LiveConfig::add_agent`) untouched and the removal stops, so a retry finds the agent again. If
   deleting the renamed directory fails, it is logged and the removal goes on; the sweep of
   unfinished creations at startup (`remove_stale_staging`) deletes `.<agent>.deleting` directories
   too.
9. It deletes the user's private memories in every other `agents/<agent>/memory.db`. The agents
   deleted in step 8 are gone from `agents/`, so they have none left to read.
10. It removes `users/<user>/`.
11. It deletes the user (`Users::remove`), which cascades to their identities.
12. It writes the summaries of the group sessions `user_data_forget` returned again
    (`AgentLoop::recompact_session`). It starts right after step 3, since only that call knows which
    sessions lost summaries, and runs in the background, so the admin doesn't wait for the model and
    the removal's lock is released. It compacts as a turn does, outside a turn: summary requests to
    the agent's compaction model, each rolling the previous summary and the next messages into one,
    until the history is under the compaction threshold. The size is estimated from the messages,
    never from recorded usage. It is best effort: a provider that can't be reached is logged, and
    the session's next turn compacts what is left.

Every step finds its work again from what is stored, so a retry skips what is done: the user row,
which names the user until step 11, is how a retry finds them, and the agents' `owner` is how it
finds theirs. A disabled user that is forgotten again is handled as any other. `trash/agents/` holds
the `memory.db` of agents removed earlier, which Doozers doesn't read, so it isn't touched. Blobs
that only deleted messages referenced are left to the [blob sweep](#sweep), which finds references
by scanning the tables, so a message that is gone keeps none.

## Toolsets

`toolsets` holds the remote MCP servers that earlier versions stored, one row per server, `spec`
being the JSON of its definition. Toolsets are instances now, rows of [`instances`](#instances), and
Doozers imports each stored server as an instance of the built-in `mcp` plugin every time it starts
(`toolset_import`), which deletes the row. A row stays when an instance already has its name or its
spec can't be read, and the MCP servers page lists it until it is imported. The store keeps the spec
as the text it was given and checks nothing about it; parsing it is the core's business
(`doozers_core::config`). `name` is the primary key with `COLLATE NOCASE`, so `Files` and `files`
can't both exist and every lookup by name ignores ASCII case; the row keeps the spelling it was
written with. Because the table is in `doozers.db`, a [backup](backups.md) covers the rows that are
left with no extra step, and a restore brings them back.

| Method                                         | Contract                                                      |
| ---------------------------------------------- | ------------------------------------------------------------- |
| `toolsets`                                     | Every toolset, ordered by lower-cased name, then by name.     |
| `toolset_insert(name, spec, now)`              | Adds a toolset; `Error::ToolsetExists` if the name is taken in any case. |
| `toolset_update(name, spec, expected_updated_at, now)` | Replaces the spec and sets `updated_at`; `Error::NoSuchToolset` if absent, `Error::StaleToolset` on a stale expectation. |
| `toolset_remove(name)`                         | Deletes a toolset; `false` if there is none.                  |
| `toolset_import(name, plugin, settings, now)`  | Makes the stored toolset `name` an instance of `plugin` with `settings`, and deletes its row, in one transaction. The instance keeps the id the name had, and adopts the row that only names a live instance of that name, so its history stays with it. `Error::NoSuchToolset` if `name` has no row, `Error::InstanceExists` if a managed toolset instance has the name. |

`toolset_insert` and `toolset_update` return the stored row (`StoredToolset`: name, spec,
`created_at`, `updated_at`), `toolsets` returns every row, `toolset_remove` whether it removed one,
and `toolset_import` returns the new instance. `toolset_insert` and `toolset_update` take a `now` as
their last argument, like the other methods that depend on the current time. Insert stamps both
times with it. Update stamps `updated_at` with it too, but never earlier than a millisecond past the
stored value, so two changes in one millisecond, or after the clock stepped back, are told apart.

`updated_at` is the stale-update token, as it is for memories. A caller that loaded a toolset passes
the `updated_at` it saw; if the stored value differs, someone changed the toolset in between, and
`toolset_update` fails with `Error::StaleToolset` without changing anything. The compare and the
write are one transaction. `None` skips the check, for a caller that means to overwrite. The absence
check comes first: a missing toolset is `NoSuchToolset` whatever else is wrong.

## Plugin connections

`plugins` holds how the core connects to each remote plugin: one row per plugin that has had its
credentials set, `connection` being the JSON of the settings the core owns (the auth method, and for
OAuth the token URL, client id, and scopes). The credentials are secrets, in the secret store, so
the table holds none. The store keeps `connection` as the text it was given and checks nothing about
it; the core parses and validates it before it writes. A plugin with no row has no credentials yet.
Only channels and environments have rows (`Error::InvalidRequest` for another kind), and `name` is
`COLLATE NOCASE`, as it is for toolsets.

| Method                                    | Contract                                                         |
| ----------------------------------------- | ---------------------------------------------------------------- |
| `plugins`                                 | Every row, ordered by kind, then lower-cased name.               |
| `plugin(kind, name)`                      | The row, if the plugin has one.                                  |
| `plugin_set(kind, name, connection, now)` | Adds the row, or replaces `connection` and `updated_at` and keeps the name and `created_at`. |
| `plugins_imported`                        | Whether the import below has run.                                |
| `plugins_import(plugins, now)`            | Runs the import once.                                            |

`plugins_import` is the one-time import of the `auth` of the `doozers.toml` tables, with the same
shape as the [routes](#routes) import. If `plugins_imported` has no row it inserts one, and stores
each plugin that has no row yet. The marker and the rows are one transaction. It returns how many
rows it stored, or `None` when the import had run before, whatever it was given.

## Secrets

`secrets` and `secret_key` are the rows of the [local secret store](secret-store.md). The store
keeps sealed values and checks nothing about them. Validating paths, sealing, and opening are the
core's business (`doozers_core::secrets`), so no plaintext value ever reaches `doozers-store`.

| Method                                    | Contract                                                         |
| ----------------------------------------- | ---------------------------------------------------------------- |
| `secret(path)`                            | The record and sealed value at `path`, if any.                   |
| `secret_record(path)`                     | The record (path and metadata, no value) at `path`, if any.      |
| `secret_records(under)`                   | Records of paths starting with `under/`, or every record for `None`, ordered by path. |
| `secret_put(path, value, user, now)`      | Creates the secret with an empty description, or replaces its sealed value and keeps its description and creation. The update is `now` by `user`. |
| `secret_describe(path, description, user, now)` | Sets the description and the update. `None` if there is no such secret. |
| `secret_delete(path)`                     | Deletes the secret. `false` if there is none.                    |
| `secret_data_key()`                       | The wrapped data key, if one was stored.                         |
| `secret_count()`                          | How many secrets are stored.                                     |
| `secret_data_key_set(key)`                | Stores the wrapped data key, replacing any. `Error::Conflict` if a secret is stored, checked in the same transaction: every secret is sealed with the data key. |

Paths are compared byte for byte, because the core admits only lowercase paths. `secret_records`
selects the range from `under/` up to `under0` (`0` follows `/` in ASCII), so `ssh` lists `ssh/prod`
but not `ssh-old/a` or `ssh` itself.

## SSH keys

`ssh_keys` holds the metadata of the SSH keys users keep ([SSH keys](ssh.md)). The private key of
key `id` is the secret `users/<user>/ssh-keys/<id>`, which the core writes and reads through the
[secret store](secret-store.md): the store never sees key material, and checks nothing about the
public key or the fingerprint. The core parses keys and hands the results over. `id` is
`AUTOINCREMENT`, so a deleted key's id is never reused and a new key never meets an old key's
secret.

| Method                                  | Contract                                                         |
| --------------------------------------- | ---------------------------------------------------------------- |
| `ssh_key_insert(new, now)`              | Adds the key with `created_at = now` and no `last_used_at`, and returns it. `Error::SshKeyExists`, with the existing key's label, if the user has the fingerprint. Another user may hold it. |
| `ssh_key(id)`                           | The key `id`, whoever owns it, if any.                           |
| `ssh_keys(user)`                        | The user's keys, oldest first: the order of the web page.         |
| `ssh_keys_by_recent_use(user)`          | The user's keys in agent order: `last_used_at` newest first, keys never used last, ties by `created_at` newest first, then `id`. |
| `ssh_keys_all()`                        | Every user's keys, by user, then oldest first.                   |
| `ssh_key_rename(id, label)`             | Sets the label. `false` if there is no such key.                 |
| `ssh_key_delete(id)`                    | Deletes the row. `false` if there is none.                       |
| `ssh_key_touch_used(id, now)`           | Sets `last_used_at`. `false` if there is no such key.            |

## Known SSH hosts

`ssh_known_hosts` holds the host keys that `ssh` in a workspace trusts, one set per environment
instance ([SSH](ssh.md#known-hosts)). A row is one key of one host: a host may have a key of each
type, and `UNIQUE (environment_instance_id, host, port, public_key)` allows no key twice. The core
normalizes the host, parses and fingerprints the key, and decides what a lookup means. The store
enforces the uniqueness and makes the two ways in atomic. `id` is `AUTOINCREMENT`, so a deleted
key's id is never reused and a page that was open before a delete can't delete the next key
recorded. A row refers to its environment instance by id, so it stays with the instance through
`doozers environment rename` (`InstanceRows::known_hosts` counts them), and a [backup](backups.md)
holds them with the rest of `doozers.db`.

| Method                                         | Contract                                                         |
| ---------------------------------------------- | ---------------------------------------------------------------- |
| `known_host_record_first_use(new, now)`        | Adds the key with `first_seen_at = now`, only if the environment has no key for the host and port yet, and returns it. `None`, and nothing changes, if it has one: the key offered is then a match or a mismatch for the core to judge, never new trust. |
| `known_host_pin(new, now)`                     | Adds the key whether or not the host has others, and returns it. `None` if this exact key is already stored for the host and port. |
| `known_hosts_for(environment, host, port)`     | The keys of the host and port, oldest first.                     |
| `known_hosts_all()`                            | Every key, by environment, host, port, then oldest first: the order of the admin page. |
| `known_host(id)`                               | The key `id`, if any.                                            |
| `known_host_touch_used(id, now)`               | Sets `last_used_at`. `false` if there is no such key.            |
| `known_host_delete(id)`                        | Deletes the row. `false` if there is none.                       |

## Workspaces

`workspaces` records the workspaces the core created in environment plugins (PLAN 8.8); the life
cycle, the sweep, and the reconciliation are in [Environments](environments.md). The core assigns
`id` (`ws-` and 20 hex digits), and the plugin labels its resources with it, so a plugin's list and
the table meet on the id alone.

An owner is a conversation (`agent`, `channel_instance_id`, `conversation`: the key of a session,
and `user_id` for a direct conversation, null for a group's) or an isolated job run (`job_session`,
a `sessions.id` with no foreign key, because a run that replies `NO_REPLY` deletes its session while
the workspace may still need cleaning up). A `CHECK` allows exactly one form. `state` is `creating`,
`active`, `deleting` (the owner's slot is free but the plugin hasn't confirmed the delete), or
`deleted`; `deleted_at` and `delete_reason` are set exactly when the state is `deleting` or
`deleted`, and `description`, `working_directory` and `persistence` (what the plugin reported) are
set once it is `active`. Two partial unique indexes, over the conversation key and user
(`coalesce(user_id, '')`, since NULLs are distinct in a unique index) and over `job_session`, allow
one `creating` or `active` row per owner. Deleted rows stay so the model can be told when and why,
and are pruned after the instance's `delete_after`.

`user_id` is part of a conversation's owner. A conversation id can pass from one user to the next
(an IRC nickname's direct conversation), so two users of one id hold workspaces of their own and
every owner query (`workspace_current`, `workspace_last_deleted`, the delete and the activity calls)
names the user. `workspace_owner_activity` counts only sessions of the owner's user. Migration
`0016` gave existing conversation rows the user of their `key_user` (on an install made before users
existed, that is the `owner`), left a group's and a job's null, and rebuilt the unique index to
include the user. A conversation row with neither stays user-less and is treated as a group's.

`key_user` is the user whose [SSH keys](ssh.md#how-a-workspace-gets-its-keys) the workspace gets, or
null for none. The core sets it when it creates the workspace and never changes it. Migration `0013`
filled it for existing conversation rows from the user of the newest `direct` session of their key,
and left job rows null.

| Method                                       | Contract                                                              |
| -------------------------------------------- | --------------------------------------------------------------------- |
| `workspace_insert(new)`                      | Inserts a `creating` row; `Error::Conflict` naming the owner's current workspace, or a taken id. |
| `workspace_activate(id, ...)`                | `creating` to `active` with what the plugin reported; `Conflict` if it isn't `creating`. |
| `workspace(id)`, `workspace_current(owner)`  | A row in any state; the owner's `creating` or `active` row.           |
| `workspace_last_deleted(owner)`              | The owner's newest `deleting` or `deleted` row, leaving out failed creations. |
| `workspaces_of(environment)`                 | Every row of the instance, oldest first.                              |
| `workspace_touch(id, now)`                   | Moves an `active` row's `last_used_at` forward, never back.           |
| `workspace_begin_delete(id, reason, now)`, `workspace_begin_delete_for(owner, reason, now)` | `creating` or `active` to `deleting`: the owner's slot is free at once. `None` if there was nothing to delete. |
| `workspace_finish_delete(id)`                | `deleting` to `deleted`, keeping the time and reason.                 |
| `workspace_mark_gone(id, reason, now)`       | `active` straight to `deleted`: the environment no longer has it.     |
| `workspaces_fail_creating(until, now)`       | `creating` rows inserted at or before `until` become `deleting` (`creation_failed`). |
| `workspaces_end_job_runs(now)`               | Every `active` job-owned row becomes `deleting` (`job_run_ended`): at startup no run is alive. |
| `workspaces_all()`                           | Every row of every instance, in every state, oldest first: what the workspaces page shows. |
| `workspaces_prune(environment, before)`      | Removes `deleted` rows of the instance deleted before `before`.       |
| `user_workspaces(user)`                      | The `creating` and `active` rows that go with a user: a direct conversation's they own, and a job run's whose SSH keys are theirs. |
| `workspaces_forget_user(user)`               | Once those are deleted: removes the user's `deleted` rows and clears them from the rest (a `deleting` row, and a shared workspace's key user); `Error::Conflict` if a live one is left. |
| `workspace_owner_activity(owner)`            | A conversation's newest message across every session of its key, ended ones included (a session's start if it has none); `None` for a job. |

Because the table is in `doozers.db`, a [backup](backups.md) holds it, but not the workspaces'
contents, which live in the plugin's backend. After a restore the next reconciliation marks the rows
whose workspaces are gone `deleted` (`removed_outside_doozers`) and deletes the plugin's workspaces
that no row names.

## Blob store

`BlobStore` keeps attachments and tool media as content-addressed files (PLAN 11.5). The core opens
it once with `BlobStore::open(data_root.blobs_dir(), store)`; it takes the directory from the caller
and its metadata lives in the database.

```text
data/blobs/sha256/
  tmp/                    puts in progress; emptied when the store opens
  2c/
    2cf24dba...938b9824   one file per blob, named by its full hex SHA-256
```

- **Sharding.** Files sit in 256 directories named by the first two hex digits of the digest, so no
  directory grows past a few thousand entries for any realistic store, and listing for the sweep
  stays cheap, without the extra lookups of a deeper tree. Directories are created with mode 0700
  and files with 0600.
- **Put.** `put(reader, limit, meta, now)` streams an `AsyncRead` into a temp file in `sha256/tmp/`
  (same filesystem, so the final rename is atomic) while hashing it. Past `limit` bytes it stops
  with `Error::TooLarge`. Callers pass the smaller of the instance's `max_blob` and a transfer
  header's `size` (PLAN 8.3). The temp file is fsynced and renamed to its final name, and the shard
  directory is fsynced (and `sha256/` too when the shard directory is new), so a stored blob
  survives a power loss. The rename always replaces an existing copy of the same content: that costs
  a directory fsync per put, but a copy damaged in place (even one with the right size) is repaired
  by storing the content again, and readers with the old file open keep reading it. The temp file is
  deleted when a put fails or its future is dropped, and leftovers from a crash are deleted at open.
- **Metadata.** A `blobs` row (id, size, media type, name, `created_at`, `stored_at`) is upserted
  after the file is in place. Metadata is a table, not sidecar files, so the sweep can find
  unreferenced, old blobs with SQL, and a row and its file can't disagree about anything but
  existence. Media type and name are those of the first put; the returned `MediaRef`
  (`id = MediaId::from_digest`) carries the caller's own, since it describes that attachment.
  `stored_at` moves forward on every put, so content that's being sent again isn't swept as old.
- **Get.** `get(id)` returns the stored `MediaRef` and a `BlobReader`, or `None` for an unknown id.
  A missing file or one of the wrong size is `Error::BlobDamaged`; storing the same content again
  repairs it. The reader hashes as it goes, and the read that reaches the end fails with
  `InvalidData` if the content doesn't match its id, so a consumer that reads to the end never
  accepts damaged bytes. `stat(id)` returns the metadata alone.
- **Whose.** A blob has no owner: the same content is one file for every user who sent it.
  `reference_of(id, user)` asks whether a message of the user's refers to it: media blocks in the
  content of a message in one of the user's sessions (tool results included), an attachment of an
  inbox event of theirs, or an attachment of an outbox message for them. A text search for the hash
  finds the candidate rows; each is parsed, and only media in those places counts, never text or a
  tool call's input. It returns the user's own `MediaRef`, whose name and media type a download
  shows, since the blob row keeps the first sender's. Newest rows are tried first (the newest
  session's newest message, then back), the messages are reached through the user's sessions, and
  `0017_inbox_user.sql` indexes the sessions and the inbox by user for it, so a miss reads none of
  other users' messages. It is how the web channel decides who may see `/blobs/<sha256>`
  ([Web channel](web-channel.md#blobs)). The sweep's `REFERENCING_COLUMNS` is a different question
  (does anything refer to it?) and a wider one.

Concurrent puts of the same content need no lock among themselves: each writes its own temp file, a
rename over an existing file is atomic, and the row upsert is idempotent. Hashing runs on the async
task between reads, one 64 KiB chunk at a time, which takes well under a millisecond per chunk, so a
put never holds a runtime thread for long.

### Sweep

`BlobStore::sweep(now, grace)` removes what nothing uses (PLAN 11.5); the daemon runs it
periodically (see [Daemon](daemon.md)) with `SWEEP_GRACE`, 48 hours, and returns a `SweepReport`
(`blobs`, `orphan_files`, `bytes`). It's in `blobs/sweep.rs`.

- **What's garbage.** A `blobs` row whose `stored_at` is older than the grace period and whose id no
  reference mentions, and a file without a row (a crash, or a put cancelled between its rename and
  its row) whose mtime is older than the grace period and that no reference mentions. A row whose
  file is missing is removed the same way. Every put renames a fresh file into place, so a file's
  mtime is the time of its latest put, and `stored_at` moves forward on every put: content that was
  just sent again is young.
- **How references are found.** The sweep scans the text of every column that can hold a `MediaRef`,
  listed in `REFERENCING_COLUMNS`: `messages.content` and `messages.meta` (blocks, including
  tool-result content and `{"$media": id}` tool inputs), `summaries.content`, `inbox.payload`,
  `outbox.payload`, and `jobs.spec`. It doesn't parse their JSON: it looks for every 64-character
  run of lowercase hex (the shape of a `MediaId`) in the text, including windows inside longer runs.
  Any shape that carries an id, now or in a future version of the types, is found; the price is that
  a text that merely contains a blob's id also keeps it, which is the safe direction. A new table or
  column that stores a `MediaRef` must be added to the list.
- **Failing safe.** The decision and the row deletions happen in one write transaction on the writer
  connection, so no message or row referencing a blob can appear between the scan and the delete.
  Any error (listing the directories before the transaction, under the sweep lock, or a scan query
  inside it) means nothing is removed: the transaction aborts before any file is touched, and the
  sweep returns the error. Files are removed after the commit; a crash in between leaves rowless
  files, which the next sweep removes, and a file that can't be removed is logged and retried next
  time. A rowless file that is referenced is kept.
- **Lock.** It holds `BlobStore::lock_for_sweep()` (an exclusive `tokio::sync::RwLock` guard)
  throughout. Each put holds the shared side from just before its rename until its row is written.
  Without it, a sweep could delete a file whose row a put is about to write, or delete an old row
  and file just as a put of the same content commits, leaving a row without a file. Puts keep
  streaming into temp files while the sweep runs; only their commit waits. A backup takes the shared
  side too (`BlobStore::hold_off_sweep()`) from before it snapshots the database until its archive
  is written, so the sweep can't delete a blob the snapshot still refers to
  ([Backups](backups.md#the-archive)); that doesn't hold puts up.
- **What it leaves alone.** `sha256/tmp/` (puts in progress; a failed or cancelled put deletes its
  temp file, and opening the store clears a crash's leftovers) and anything under a shard directory
  that isn't a regular file named by a valid id in its own shard.
- **Cost.** The scan reads every message once. A still-referenced attachment older than 48 h stays a
  candidate on every sweep, so any install with older attachments does the full reference scan,
  holding the writer, every six hours; other writes wait while it runs. For the text volumes of a
  personal assistant that is a fraction of a second every few hours.

Blobs that only a plugin holds (its own copies, `DOOZERS_PLUGIN_DATA`) aren't the core's concern.

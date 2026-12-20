# Backups

`doozers backup` copies your Doozers data root while the daemon keeps running.

**Don't copy `data/doozers.db` or an agent's `memory.db` yourself.** Doozers writes to them while it
runs, so a plain file copy can miss recent writes or catch a half-written state.

## Making a backup

The daemon must be running, and the directory must exist:

```sh
mkdir -p /mnt/backups/doozers
doozers backup /mnt/backups/doozers
```

The command prints the two files it wrote:

```text
/mnt/backups/doozers/doozers-20261023T140312Z.db
/mnt/backups/doozers/doozers-20261023T140312Z.tar
```

The names carry the time in UTC, so backups sort in the order you made them.

Both files are readable only by you, but they aren't encrypted.
**Keep them somewhere as private as the data root**, or encrypt them yourself.

## What a backup holds

`doozers-<time>.db` is a copy of the whole database, `data/doozers.db`, including every
conversation.

`doozers-<time>.tar` holds the files:

- `doozers.toml`
- everything under `agents/`, `users/`, and `skills/`, including each agent's memory database
- attachments and tool results, under `data/blobs/`

A backup leaves out:

- `secret.key`. Keep your own copy. It unlocks the secrets stored in the database, and they can't be
  read without it. Keep a copy of `secrets.toml` too if you have one, because an environment's
  `config` and a channel that still waits for its import read it.
- The plugin binaries in `plugins/`. Install them again.
- The state plugins keep in `data/channel/` and `data/toolset/`, such as a WhatsApp session. A
  plugin that loses it asks you to link or log in again.
- The workspaces of [environments](configuration.md#environments). They live in the environment's
  own runtime, such as Docker volumes. Copy any files you want to keep out of a workspace before
  it's deleted.
- [Agents you removed](web.md#removing-an-agent), which are kept in `trash/`. Copy that directory
  yourself if you want them kept elsewhere.
- Symbolic links. If `doozers.toml` or an agent's `memory.db` is a link, as a dotfiles manager
  makes, neither the link nor its target is in the backup. `doozers backup` logs a warning for each
  one. Back those files up yourself.

## Restoring

Restore into the data root of a stopped Doozers, with the same or a newer version of the binary. The
`mkdir` is only needed on a new machine.

```sh
# 1. Stop `doozers serve`.
# 2. Make sure the directories exist, private to you (nothing changes if they do).
mkdir -p -m 700 ~/.doozers ~/.doozers/data
cd ~/.doozers
# 3. Put the database back. The -wal, -shm and -journal files belong to the old database; remove
#    them.
rm -f data/doozers.db data/doozers.db-wal data/doozers.db-shm data/doozers.db-journal
cp /mnt/backups/doozers/doozers-20261023T140312Z.db data/doozers.db
# 4. The same goes for the agents' memory databases: remove the leftovers of the old ones, so the
#    snapshots in the tar don't end up next to a stale WAL.
rm -f agents/*/memory.db-wal agents/*/memory.db-shm agents/*/memory.db-journal
# 5. Unpack the files over the data root. This includes every agent's memory database, which goes
#    back to `agents/<agent>/memory.db`.
tar -xf /mnt/backups/doozers/doozers-20261023T140312Z.tar
# 6. Start Doozers again.
doozers serve
```

On a new machine, add `secret.key` (mode 0600) and the plugin binaries before step 6. Add
`secrets.toml` too if an environment's `config` refers to it. If you set
[`secret_key_file`](configuration.md#secret_key_file), put the key there instead of `secret.key`.

If the data root isn't `~/.doozers`, use its path in steps 2 to 4, or set `DOOZERS_HOME` for
`doozers serve`.

Unpacking replaces files with the same name and leaves other files alone. To get back exactly what
the backup held, restore into an empty data root.

## Backups before an upgrade

A new version of Doozers can change the database's schema. Before it changes an existing database,
`doozers serve` writes a backup to `backups/` in the data root:

```text
~/.doozers/backups/doozers-20261023T140312Z-pre-migration-v1.db
~/.doozers/backups/doozers-20261023T140312Z-pre-migration-v1.tar
```

`v1` is the schema version the backup holds.

If Doozers can't write this backup, for example because the disk is full, it doesn't start. The
database is left untouched.

Doozers keeps the five newest pre-migration backups and deletes older ones. It never deletes backups
you make with `doozers backup`, even in `backups/`.

To go back after a bad upgrade, stop Doozers, install the older version, and [restore](#restoring)
the pre-migration backup. The older version refuses to start with the migrated database.

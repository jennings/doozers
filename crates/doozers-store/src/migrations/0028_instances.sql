-- Plugin instances, keyed by an id that is never reused. Names stay what people see; the rows
-- that belong to an instance will refer to its id (the next migration), so an instance can be
-- renamed with one update and a removed instance keeps its history.
--
-- `kind` is the kind of component (`doozers_types::Kind`). `deleted_at` (Unix milliseconds) marks a
-- tombstone: a removed instance keeps its row so that rows which refer to it still resolve, and its
-- name is free for a new instance. A name is unique per kind ignoring case, among the instances
-- that aren't deleted.
--
-- AUTOINCREMENT so a deleted row's id is never reused. The ids also appear in memory databases
-- (`memories.owner_instance`), which are other files and can't hold a foreign key.
--
-- The store refuses an empty name, but the table doesn't: rows written before ids may have one, and
-- a migration must not stop Doozers from starting.
CREATE TABLE instances (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    kind       TEXT    NOT NULL CHECK (kind IN ('provider', 'channel', 'toolset', 'environment')),
    name       TEXT    NOT NULL,
    deleted_at INTEGER
) STRICT;

CREATE UNIQUE INDEX instances_live_name ON instances (kind, name COLLATE NOCASE)
    WHERE deleted_at IS NULL;

-- A row for every exact spelling of every name the database already uses, so that no migration
-- merges two rows' data. Spellings that differ only in case can't all be live (the index above),
-- so the all-lowercase one (else the first, in name order) stays live and the others are
-- tombstones (`deleted_at` 0); each keeps the rows that used it. The outbox is the one table whose
-- `instance` can be something else: an identity's row records the instances that could send it,
-- joined with a comma, or nothing when none is known yet. Those are labels, not instances.
--
-- Configured instances get their rows when Doozers starts, and the names in the memory databases
-- when a memory database is opened.
INSERT INTO instances (kind, name, deleted_at)
SELECT kind, name,
       CASE WHEN row_number() OVER (
                PARTITION BY kind, lower(name) ORDER BY name <> lower(name), name) = 1
            THEN NULL ELSE 0 END
FROM (
    SELECT 'channel' AS kind, channel AS name FROM sessions WHERE channel IS NOT NULL
    UNION SELECT 'channel', instance FROM inbox
    UNION SELECT 'channel', instance FROM outbox WHERE instance <> '' AND instance NOT LIKE '%,%'
    UNION SELECT 'channel', channel FROM workspaces WHERE channel IS NOT NULL
    UNION SELECT 'channel', channel FROM routes WHERE channel IS NOT NULL
    UNION SELECT 'channel', channel FROM archived_conversations
    UNION SELECT 'channel', channel FROM conversation_titles
    UNION SELECT 'channel', spec ->> '$.conversation.channel' FROM jobs
        WHERE spec ->> '$.conversation.channel' IS NOT NULL
    UNION SELECT 'provider', provider FROM usage
    UNION SELECT 'provider', meta ->> '$.provider' FROM messages
        WHERE meta ->> '$.provider' IS NOT NULL
    UNION SELECT 'environment', environment FROM workspaces
    UNION SELECT 'environment', environment FROM ssh_known_hosts
)
ORDER BY kind, name;

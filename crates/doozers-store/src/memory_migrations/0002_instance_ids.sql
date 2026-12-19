-- A group's channel instance is the id of its row in `instances` in doozers.db instead of its
-- name, so a rename of the instance doesn't touch this file. The id crosses a database boundary,
-- so it can't be a foreign key; ids are never reused, so it names the same instance for good.
--
-- SQLite can't change a column's type in place, so `memories` is rebuilt with the same columns,
-- checks, and indexes. The names become ids through `memory_instance_ids`, a temporary table
-- the opener fills (`MemoryStore::open`) with every group owner name this database has. A new
-- database has no memories and the table stays empty. The full-text index and its triggers are
-- rebuilt too: they belong to the table that is dropped, and the index itself keeps its rows, since
-- the memories keep their ids.
CREATE TEMP TABLE IF NOT EXISTS memory_instance_ids (
    name TEXT    NOT NULL PRIMARY KEY COLLATE NOCASE,
    id   INTEGER NOT NULL
) STRICT;

CREATE TABLE memories_new (
    id                 INTEGER PRIMARY KEY,
    content            TEXT    NOT NULL CHECK (content <> ''),
    owner_kind         TEXT    NOT NULL CHECK (owner_kind IN ('user', 'group', 'none')),
    owner_user         TEXT,
    owner_instance     INTEGER,
    owner_conversation TEXT,
    shared             INTEGER NOT NULL CHECK (shared IN (0, 1)),
    core               INTEGER NOT NULL CHECK (core IN (0, 1)),
    created_at         INTEGER NOT NULL,
    updated_at         INTEGER NOT NULL,
    source_session     INTEGER,
    CHECK (
        CASE owner_kind
            WHEN 'user' THEN owner_user IS NOT NULL
                AND owner_instance IS NULL AND owner_conversation IS NULL
            WHEN 'group' THEN owner_user IS NULL
                AND owner_instance IS NOT NULL AND owner_conversation IS NOT NULL
            ELSE owner_user IS NULL
                AND owner_instance IS NULL AND owner_conversation IS NULL
        END
    ),
    CHECK (shared = 1 OR owner_kind <> 'none')
) STRICT;

INSERT INTO memories_new
SELECT m.id, m.content, m.owner_kind, m.owner_user,
       (SELECT i.id FROM memory_instance_ids i WHERE i.name = m.owner_instance),
       m.owner_conversation, m.shared, m.core, m.created_at, m.updated_at, m.source_session
FROM memories m;
DROP TABLE memories;
ALTER TABLE memories_new RENAME TO memories;
DROP TABLE temp.memory_instance_ids;

CREATE INDEX memories_shared_core ON memories (id) WHERE shared = 1 AND core = 1;
CREATE INDEX memories_private_owner
    ON memories (owner_kind, owner_user, owner_instance, owner_conversation, core)
    WHERE shared = 0;

CREATE TRIGGER memories_search_insert AFTER INSERT ON memories BEGIN
    INSERT INTO memory_search (rowid, content) VALUES (new.id, new.content);
END;

CREATE TRIGGER memories_search_update AFTER UPDATE OF content ON memories BEGIN
    DELETE FROM memory_search WHERE rowid = old.id;
    INSERT INTO memory_search (rowid, content) VALUES (new.id, new.content);
END;

CREATE TRIGGER memories_search_delete AFTER DELETE ON memories BEGIN
    DELETE FROM memory_search WHERE rowid = old.id;
END;

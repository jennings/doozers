-- Rows that belong to a plugin instance refer to its id in `instances` instead of its name, so an
-- instance can be renamed with one update and a removed instance keeps its history.
--
--   sessions.channel                     -> sessions.channel_instance_id
--   inbox.instance                       -> inbox.instance_id
--   outbox.instance                      -> outbox.instance_id
--   workspaces.channel                   -> workspaces.channel_instance_id
--   workspaces.environment               -> workspaces.environment_instance_id
--   routes.channel                       -> routes.channel_instance_id
--   archived_conversations.channel       -> archived_conversations.channel_instance_id
--   conversation_titles.channel          -> conversation_titles.channel_instance_id
--   usage.provider                       -> usage.provider_instance_id
--   ssh_known_hosts.environment          -> ssh_known_hosts.environment_instance_id
--   messages.meta ->> '$.provider'       -> messages.provider_instance_id
--   jobs.spec ->> '$.conversation.channel' -> jobs.channel_instance_id
--
-- SQLite can't change a column's type or constraints in place, so each table is rebuilt with the
-- same columns, checks, and indexes, in the order the old tables had them (the migration runner
-- turns foreign keys off for the duration, so dropping `sessions` doesn't cascade). Rows are
-- copied with their ids. Every exact spelling of a name these tables hold has a row in `instances`
-- (migration 0028), and a row refers to the one that spells its name the same way, so spellings
-- that differ only in case keep separate rows. An outbox row of an identity that no one instance
-- could send has no instance (`outbox.instance_id` is null).

-- sessions
CREATE TABLE sessions_new (
    id                  INTEGER PRIMARY KEY,
    agent               TEXT    NOT NULL,
    kind                TEXT    NOT NULL CHECK (kind IN ('direct', 'group', 'job')),
    channel_instance_id INTEGER REFERENCES instances (id),
    conversation        TEXT,
    user_id             TEXT,
    started_at          INTEGER NOT NULL,
    ended_at            INTEGER,
    CHECK ((channel_instance_id IS NULL) = (conversation IS NULL)),
    CHECK ((kind = 'job') = (channel_instance_id IS NULL))
) STRICT;

INSERT INTO sessions_new
SELECT s.id, s.agent, s.kind,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = s.channel),
       s.conversation, s.user_id, s.started_at, s.ended_at
FROM sessions s;
DROP TABLE sessions;
ALTER TABLE sessions_new RENAME TO sessions;

CREATE UNIQUE INDEX sessions_open_key ON sessions (agent, channel_instance_id, conversation)
    WHERE ended_at IS NULL AND channel_instance_id IS NOT NULL;
CREATE INDEX sessions_agent_user ON sessions (agent, user_id);
CREATE INDEX sessions_user ON sessions (user_id);

-- inbox
CREATE TABLE inbox_new (
    id          INTEGER PRIMARY KEY,
    instance_id INTEGER NOT NULL REFERENCES instances (id),
    event_id    TEXT    NOT NULL,
    session_id  INTEGER REFERENCES sessions (id) ON DELETE SET NULL,
    user_id     TEXT,
    payload     TEXT    NOT NULL,
    state       TEXT    NOT NULL CHECK (state IN ('queued', 'started', 'done', 'unknown')),
    received_at INTEGER NOT NULL,
    UNIQUE (instance_id, event_id)
) STRICT;

INSERT INTO inbox_new
SELECT b.id,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = b.instance),
       b.event_id, b.session_id, b.user_id, b.payload, b.state, b.received_at
FROM inbox b;
DROP TABLE inbox;
ALTER TABLE inbox_new RENAME TO inbox;

CREATE INDEX inbox_session_state ON inbox (session_id, state);
CREATE INDEX inbox_state_received ON inbox (state, received_at);
CREATE INDEX inbox_user ON inbox (user_id) WHERE user_id IS NOT NULL;

-- outbox
CREATE TABLE outbox_new (
    id              INTEGER PRIMARY KEY,
    instance_id     INTEGER REFERENCES instances (id),
    recipient       TEXT    NOT NULL,
    kind            TEXT    NOT NULL,
    user_id         TEXT,
    payload         TEXT    NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    created_at      INTEGER NOT NULL,
    next_attempt_at INTEGER NOT NULL,
    expires_at      INTEGER NOT NULL,
    target          TEXT    NOT NULL DEFAULT 'recipient'
        CHECK (target IN ('recipient', 'conversation')),
    CHECK (target = 'recipient' OR instance_id IS NOT NULL)
) STRICT;

INSERT INTO outbox_new
SELECT o.id,
       CASE WHEN o.instance = '' OR o.instance LIKE '%,%' THEN NULL ELSE
           (SELECT i.id FROM instances i
            WHERE i.kind = 'channel' AND i.name = o.instance)
       END,
       o.recipient, o.kind, o.user_id, o.payload, o.attempts, o.last_error, o.created_at,
       o.next_attempt_at, o.expires_at, o.target
FROM outbox o;
DROP TABLE outbox;
ALTER TABLE outbox_new RENAME TO outbox;

CREATE INDEX outbox_next_attempt ON outbox (next_attempt_at);
CREATE INDEX outbox_expires ON outbox (expires_at);

-- workspaces
CREATE TABLE workspaces_new (
    id                      TEXT    NOT NULL PRIMARY KEY CHECK (id <> ''),
    environment_instance_id INTEGER NOT NULL REFERENCES instances (id),
    agent                   TEXT    CHECK (agent <> ''),
    channel_instance_id     INTEGER REFERENCES instances (id),
    conversation            TEXT    CHECK (conversation <> ''),
    job_session             INTEGER,
    options                 TEXT    NOT NULL,
    description             TEXT,
    working_directory       TEXT,
    persistence             TEXT,
    state                   TEXT    NOT NULL
        CHECK (state IN ('creating', 'active', 'deleting', 'deleted')),
    created_at              INTEGER NOT NULL,
    last_used_at            INTEGER NOT NULL,
    deleted_at              INTEGER,
    delete_reason           TEXT    CHECK (delete_reason IN (
        'user_reset', 'model_reset', 'model_delete', 'inactive', 'job_run_ended',
        'removed_outside_doozers', 'chat_archived', 'creation_failed', 'operator',
        'chat_deleted'
    )),
    key_user                TEXT    CHECK (key_user <> ''),
    user_id                 TEXT    CHECK (user_id <> ''),
    CHECK (
        (job_session IS NULL AND agent IS NOT NULL AND channel_instance_id IS NOT NULL
            AND conversation IS NOT NULL)
        OR (job_session IS NOT NULL AND agent IS NULL AND channel_instance_id IS NULL
            AND conversation IS NULL)
    ),
    CHECK ((state IN ('deleting', 'deleted')) = (deleted_at IS NOT NULL)),
    CHECK ((state IN ('deleting', 'deleted')) = (delete_reason IS NOT NULL)),
    CHECK (state IN ('creating', 'deleting', 'deleted') OR description IS NOT NULL)
) STRICT;

INSERT INTO workspaces_new
SELECT w.id,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'environment' AND i.name = w.environment),
       w.agent,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = w.channel),
       w.conversation, w.job_session, w.options, w.description, w.working_directory,
       w.persistence, w.state, w.created_at, w.last_used_at, w.deleted_at, w.delete_reason,
       w.key_user, w.user_id
FROM workspaces w;
DROP TABLE workspaces;
ALTER TABLE workspaces_new RENAME TO workspaces;

CREATE UNIQUE INDEX workspaces_job_owner ON workspaces (job_session)
    WHERE state IN ('creating', 'active') AND job_session IS NOT NULL;
CREATE INDEX workspaces_environment ON workspaces (environment_instance_id, state);
CREATE UNIQUE INDEX workspaces_conversation_owner
    ON workspaces (agent, channel_instance_id, conversation, coalesce(user_id, ''))
    WHERE state IN ('creating', 'active') AND job_session IS NULL;

-- routes
CREATE TABLE routes_new (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    position            INTEGER NOT NULL CHECK (position >= 0),
    channel_instance_id INTEGER REFERENCES instances (id),
    kind                TEXT    CHECK (kind IN ('direct', 'group')),
    conversation        TEXT    CHECK (conversation <> ''),
    agent               TEXT    NOT NULL CHECK (agent <> '')
) STRICT;

INSERT INTO routes_new
SELECT r.id, r.position,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = r.channel),
       r.kind, r.conversation, r.agent
FROM routes r;
DROP TABLE routes;
ALTER TABLE routes_new RENAME TO routes;

CREATE INDEX routes_position ON routes (position, id);

-- archived_conversations
CREATE TABLE archived_conversations_new (
    channel_instance_id INTEGER NOT NULL REFERENCES instances (id),
    conversation        TEXT    NOT NULL CHECK (conversation <> ''),
    archived_at         INTEGER NOT NULL,
    PRIMARY KEY (channel_instance_id, conversation)
) STRICT, WITHOUT ROWID;

INSERT INTO archived_conversations_new
SELECT (SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = a.channel),
       a.conversation, a.archived_at
FROM archived_conversations a;
DROP TABLE archived_conversations;
ALTER TABLE archived_conversations_new RENAME TO archived_conversations;

-- conversation_titles
CREATE TABLE conversation_titles_new (
    channel_instance_id INTEGER NOT NULL REFERENCES instances (id),
    conversation        TEXT    NOT NULL CHECK (conversation <> ''),
    title               TEXT    NOT NULL CHECK (title <> ''),
    PRIMARY KEY (channel_instance_id, conversation)
) STRICT, WITHOUT ROWID;

INSERT INTO conversation_titles_new
SELECT (SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = t.channel),
       t.conversation, t.title
FROM conversation_titles t;
DROP TABLE conversation_titles;
ALTER TABLE conversation_titles_new RENAME TO conversation_titles;

-- usage
CREATE TABLE usage_new (
    id                   INTEGER PRIMARY KEY,
    at                   INTEGER NOT NULL,
    provider_instance_id INTEGER NOT NULL REFERENCES instances (id),
    model                TEXT    NOT NULL,
    agent                TEXT    NOT NULL,
    user_id              TEXT,
    session_id           INTEGER REFERENCES sessions (id) ON DELETE SET NULL,
    input_tokens         INTEGER NOT NULL CHECK (input_tokens >= 0),
    output_tokens        INTEGER NOT NULL CHECK (output_tokens >= 0),
    cache_read_tokens    INTEGER NOT NULL CHECK (cache_read_tokens >= 0),
    cache_write_tokens   INTEGER NOT NULL CHECK (cache_write_tokens >= 0),
    fallback             INTEGER NOT NULL CHECK (fallback IN (0, 1))
) STRICT;

INSERT INTO usage_new
SELECT u.id, u.at,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'provider' AND i.name = u.provider),
       u.model, u.agent, u.user_id, u.session_id, u.input_tokens, u.output_tokens,
       u.cache_read_tokens, u.cache_write_tokens, u.fallback
FROM usage u;
DROP TABLE usage;
ALTER TABLE usage_new RENAME TO usage;

CREATE INDEX usage_at ON usage (at);
CREATE INDEX usage_session ON usage (session_id);

-- ssh_known_hosts
CREATE TABLE ssh_known_hosts_new (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    environment_instance_id INTEGER NOT NULL REFERENCES instances (id),
    host                    TEXT    NOT NULL CHECK (host <> ''),
    port                    INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    key_type                TEXT    NOT NULL CHECK (key_type <> ''),
    public_key              TEXT    NOT NULL CHECK (public_key <> ''),
    fingerprint             TEXT    NOT NULL CHECK (fingerprint <> ''),
    first_seen_at           INTEGER NOT NULL,
    first_workspace         TEXT,
    first_agent             TEXT,
    first_user              TEXT,
    added_by                TEXT,
    last_used_at            INTEGER,
    UNIQUE (environment_instance_id, host, port, public_key)
) STRICT;

INSERT INTO ssh_known_hosts_new
SELECT k.id,
       (SELECT i.id FROM instances i
        WHERE i.kind = 'environment' AND i.name = k.environment),
       k.host, k.port, k.key_type, k.public_key, k.fingerprint, k.first_seen_at,
       k.first_workspace, k.first_agent, k.first_user, k.added_by, k.last_used_at
FROM ssh_known_hosts k;
DROP TABLE ssh_known_hosts;
ALTER TABLE ssh_known_hosts_new RENAME TO ssh_known_hosts;

-- messages: the provider that wrote an assistant message moves out of `meta`. `meta` is only
-- rewritten, never `content`, so the search index (updated by `UPDATE OF content`) is untouched.
ALTER TABLE messages ADD COLUMN provider_instance_id INTEGER REFERENCES instances (id);

UPDATE messages
SET provider_instance_id = (
        SELECT i.id FROM instances i
        WHERE i.kind = 'provider' AND i.name = messages.meta ->> '$.provider'),
    meta = json_remove(meta, '$.provider')
WHERE meta ->> '$.provider' IS NOT NULL;

-- jobs: the channel of the conversation a runtime job was scheduled in moves out of `spec`.
ALTER TABLE jobs ADD COLUMN channel_instance_id INTEGER REFERENCES instances (id);

UPDATE jobs
SET channel_instance_id = (
        SELECT i.id FROM instances i
        WHERE i.kind = 'channel' AND i.name = jobs.spec ->> '$.conversation.channel'),
    spec = json_remove(spec, '$.conversation.channel')
WHERE spec ->> '$.conversation.channel' IS NOT NULL;

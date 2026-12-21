-- What an instance is and how it is set up, for the instances the web UI manages (PLAN 7.2). Until
-- now a row only named the instance; its plugin and settings were in doozers.toml.
--
-- `plugin` is the name of the plugin (`doozers_core::config::Plugin`) the instance is of, empty for
-- a row that only names an instance: the history of one that is configured elsewhere (a channel
-- or an environment in doozers.toml for now) or that no longer exists. A row with a plugin is a
-- managed instance. `owner` is the user who created it, null for a global instance. `settings` is
-- the JSON object of the settings that aren't secrets, as the form's fields name them; the secrets
-- are in `secrets`, at `instances/<id>/<field>`. `state` is for state a plugin asks the core to
-- keep for the instance; no kind of instance has any yet. Times are Unix milliseconds; `updated_at`
-- is the stale-update token of an edit, and 0 for a row nothing has changed.
--
-- A tombstone keeps its plugin, so its history says what it was, and has no settings.
ALTER TABLE instances ADD COLUMN plugin     TEXT    NOT NULL DEFAULT '';
ALTER TABLE instances ADD COLUMN owner      TEXT;
ALTER TABLE instances ADD COLUMN settings   TEXT    NOT NULL DEFAULT '{}';
ALTER TABLE instances ADD COLUMN state      BLOB;
ALTER TABLE instances ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE instances ADD COLUMN updated_at INTEGER NOT NULL DEFAULT 0;

-- A row exists for a kind once the `[<kind>.<name>]` tables of doozers.toml were imported as
-- instances (or found nothing to import). After that doozers.toml's settings are never read again.
CREATE TABLE instances_imported (
    kind TEXT    PRIMARY KEY CHECK (kind IN ('provider', 'channel', 'toolset', 'environment')),
    at   INTEGER NOT NULL
) STRICT;

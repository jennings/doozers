-- How the core connects to a remote plugin, set in the web UI (PLAN 7.6). `kind` is `channel` or
-- `environment`, and `name` is the plugin's name in `doozers.toml`: the NOCASE collation makes the
-- primary key unique regardless of ASCII case, as the config loader already requires. `connection`
-- is the JSON of the settings the core owns (the auth method, and for OAuth the token URL, client
-- id, and scopes); the store keeps it as written and the core parses it. The credentials
-- themselves (the bearer token, the OAuth client secret) are in `secrets`, at
-- `plugins/<kind>/<name>/...`. A plugin with no row has no credentials yet and is not connected.
-- Only channels and environments have rows for now, which the core checks (so no CHECK on `kind`
-- stops a later kind of remote plugin). Times are Unix milliseconds.
CREATE TABLE plugins (
    kind       TEXT    NOT NULL CHECK (kind <> ''),
    name       TEXT    NOT NULL COLLATE NOCASE CHECK (name <> ''),
    connection TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (kind, name)
) STRICT;

-- A row exists once the `auth` of the `doozers.toml` tables have been imported (or found nothing
-- to import). After that doozers.toml's `auth` is never read again.
CREATE TABLE plugins_imported (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    at INTEGER NOT NULL
) STRICT;

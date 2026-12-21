-- The instances that were imported from a `[<kind>.<name>]` table of doozers.toml before their
-- plugin could say which of the table's settings are secrets. Such an instance exists, with no
-- settings and no secrets in the database, and runs on the table's `config` until its plugin
-- answers; then the settings and secrets are stored and the row here is deleted. An edit of the
-- instance's settings deletes it too: what an admin saved is the instance's settings.
CREATE TABLE instances_awaiting_import (
    instance_id INTEGER PRIMARY KEY REFERENCES instances(id)
) STRICT;

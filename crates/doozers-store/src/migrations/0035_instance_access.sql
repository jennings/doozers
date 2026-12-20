-- Who may use a global instance in their own agents (PLAN 6.10). A global provider is used by every
-- global agent whoever talks to it. Whether a user's own agents may use it too is the instance's
-- access: everyone (`access_listed` is 0, the default, and what every existing instance has) or
-- the listed users (`access_listed` is 1, and `instance_access` has one row for each user).
-- A listed instance with no rows is open to no user's agents.
--
-- `user_id` doesn't refer to `users`: removing a user prunes their rows in the same step that
-- removes their other data, which counts what it pruned, and the access of an instance never
-- depends on the user directory being in the database.
ALTER TABLE instances ADD COLUMN access_listed INTEGER NOT NULL DEFAULT 0
    CHECK (access_listed IN (0, 1));

CREATE TABLE instance_access (
    instance_id INTEGER NOT NULL REFERENCES instances (id),
    user_id     TEXT    NOT NULL CHECK (user_id <> ''),
    PRIMARY KEY (instance_id, user_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX instance_access_user ON instance_access (user_id);

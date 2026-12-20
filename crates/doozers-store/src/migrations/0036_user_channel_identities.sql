-- Identities a user linked through one of their own channel instances (PLAN 3.2). A user's channel
-- is theirs alone, and its owner picks how the channel decides who a sender is (an IRC server, a
-- mailbox), so an identity linked through it is the user's on that channel and nowhere else: it
-- is never in `user_identities`, which every other channel and the rest of Doozers read.
--
-- The row goes with the instance: removing the instance deletes its rows (the instance row stays
-- as a tombstone, so the cascade is not the foreign key's), and removing the user deletes theirs.
-- `native_id` is stored the way `user_identities` stores it, in canonical form.
CREATE TABLE user_channel_identities (
    channel_instance_id INTEGER NOT NULL REFERENCES instances (id),
    namespace           TEXT    NOT NULL CHECK (namespace <> ''),
    native_id           TEXT    NOT NULL CHECK (native_id <> ''),
    user_id             TEXT    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    verified_at         INTEGER NOT NULL,
    PRIMARY KEY (channel_instance_id, namespace, native_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX user_channel_identities_user ON user_channel_identities (user_id);

-- A key for each instance: 128 random bits, assigned when the row is created and never changed or
-- reused. The core sends it to a remote plugin in `Configure`, and the plugin keeps the instance's
-- state under it, so the state follows the instance across reconnects. It isn't the name, which
-- people change and which another instance can take after a removal, and it isn't the id, which
-- two installs of Doozers sharing one plugin server would both have.
--
-- A trigger gives every new row its key, so no code that inserts an instance has to remember to.
-- Rows that exist now get theirs here, tombstones and imported instances included.
ALTER TABLE instances ADD COLUMN instance_key BLOB;

UPDATE instances SET instance_key = randomblob(16);

CREATE TRIGGER instances_key AFTER INSERT ON instances
WHEN NEW.instance_key IS NULL
BEGIN
    UPDATE instances SET instance_key = randomblob(16) WHERE id = NEW.id;
END;

-- An admin can disable an instance a user owns. The instance keeps its row, its settings and its
-- secrets, but doesn't run, and its owner can't start it again: only an admin enables it.
-- `admin_disabled` is 1 for such an instance. A global instance never has it, and a removed one
-- has it cleared.
ALTER TABLE instances ADD COLUMN admin_disabled INTEGER NOT NULL DEFAULT 0
    CHECK (admin_disabled IN (0, 1));

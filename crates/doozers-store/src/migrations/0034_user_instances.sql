-- Instances that belong to a user (PLAN 7.2). A name was unique per kind among the live
-- instances; now it is unique among the global instances of a kind (`owner` is null) or among one
-- user's instances of a kind. The two are never checked against each other: a user may call a
-- provider `ollama` when a global provider has that name too.
--
-- An empty owner can't exist (the store refuses an empty user id), so `coalesce` gives the global
-- instances one owner of their own for the index.
DROP INDEX instances_live_name;

CREATE UNIQUE INDEX instances_live_name
    ON instances (kind, coalesce(owner, ''), name COLLATE NOCASE)
    WHERE deleted_at IS NULL;

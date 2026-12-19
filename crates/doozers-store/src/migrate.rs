//! Schema migrations, embedded in the binary and tracked by SQLite's `user_version`.
//!
//! Migration `n` (1-based) is the SQL that takes the schema from version `n - 1` to `n`. A fresh
//! database is version 0. Opening applies every pending migration in one `IMMEDIATE` transaction
//! and sets `user_version` in the same transaction, so a failed upgrade leaves the database as it
//! was. Migrations are append-only: a released file is never edited.

use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};

use crate::{BoxError, Error, Result};

/// One embedded migration.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Migration {
    /// File name without extension, for logs.
    pub(crate) name: &'static str,
    /// The SQL, run with `execute_batch`.
    pub(crate) sql: &'static str,
}

/// Every migration, oldest first. The schema version is the length of this list.
pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        name: "0001_initial",
        sql: include_str!("migrations/0001_initial.sql"),
    },
    Migration {
        name: "0002_blobs",
        sql: include_str!("migrations/0002_blobs.sql"),
    },
    Migration {
        name: "0003_routes",
        sql: include_str!("migrations/0003_routes.sql"),
    },
    Migration {
        name: "0004_toolsets",
        sql: include_str!("migrations/0004_toolsets.sql"),
    },
    Migration {
        name: "0005_workspaces",
        sql: include_str!("migrations/0005_workspaces.sql"),
    },
    Migration {
        name: "0006_workspace_operator_reason",
        sql: include_str!("migrations/0006_workspace_operator_reason.sql"),
    },
    Migration {
        name: "0007_secrets",
        sql: include_str!("migrations/0007_secrets.sql"),
    },
    Migration {
        name: "0008_outbox_conversations",
        sql: include_str!("migrations/0008_outbox_conversations.sql"),
    },
    Migration {
        name: "0009_archived_conversations",
        sql: include_str!("migrations/0009_archived_conversations.sql"),
    },
    Migration {
        name: "0010_workspace_chat_deleted_reason",
        sql: include_str!("migrations/0010_workspace_chat_deleted_reason.sql"),
    },
    Migration {
        name: "0011_workspace_removed_outside_doozers",
        sql: include_str!("migrations/0011_workspace_removed_outside_doozers.sql"),
    },
    Migration {
        name: "0012_ssh_keys",
        sql: include_str!("migrations/0012_ssh_keys.sql"),
    },
    Migration {
        name: "0013_workspace_key_user",
        sql: include_str!("migrations/0013_workspace_key_user.sql"),
    },
    Migration {
        name: "0014_ssh_known_hosts",
        sql: include_str!("migrations/0014_ssh_known_hosts.sql"),
    },
    Migration {
        name: "0015_users",
        sql: include_str!("migrations/0015_users.sql"),
    },
    Migration {
        name: "0016_workspace_user",
        sql: include_str!("migrations/0016_workspace_user.sql"),
    },
    Migration {
        name: "0017_inbox_user",
        sql: include_str!("migrations/0017_inbox_user.sql"),
    },
    Migration {
        name: "0018_user_invites",
        sql: include_str!("migrations/0018_user_invites.sql"),
    },
    Migration {
        name: "0019_user_passwords",
        sql: include_str!("migrations/0019_user_passwords.sql"),
    },
    Migration {
        name: "0020_user_passkeys",
        sql: include_str!("migrations/0020_user_passkeys.sql"),
    },
    Migration {
        name: "0021_oidc",
        sql: include_str!("migrations/0021_oidc.sql"),
    },
    Migration {
        name: "0022_user_link_codes",
        sql: include_str!("migrations/0022_user_link_codes.sql"),
    },
    Migration {
        name: "0023_web_session_account",
        sql: include_str!("migrations/0023_web_session_account.sql"),
    },
    Migration {
        name: "0024_user_last_sign_in",
        sql: include_str!("migrations/0024_user_last_sign_in.sql"),
    },
    Migration {
        name: "0025_user_date_time_formats",
        sql: include_str!("migrations/0025_user_date_time_formats.sql"),
    },
    Migration {
        name: "0026_conversation_titles",
        sql: include_str!("migrations/0026_conversation_titles.sql"),
    },
    Migration {
        name: "0027_user_language_locale",
        sql: include_str!("migrations/0027_user_language_locale.sql"),
    },
    Migration {
        name: "0028_instances",
        sql: include_str!("migrations/0028_instances.sql"),
    },
];

/// The schema version this binary writes.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Every migration of the per-agent memory database (`memory.db`), oldest first. It has its own
/// `user_version`, independent of [`MIGRATIONS`].
pub(crate) const MEMORY_MIGRATIONS: &[Migration] = &[Migration {
    name: "memory_0001_initial",
    sql: include_str!("memory_migrations/0001_initial.sql"),
}];

/// The schema version of the memory database this binary writes.
pub const MEMORY_SCHEMA_VERSION: i64 = MEMORY_MIGRATIONS.len() as i64;

/// The hook [`crate::OpenOptions::before_migrate`] installs.
pub(crate) type BeforeMigrate =
    Box<dyn FnOnce(&MigrationPlan<'_>) -> Result<(), BoxError> + Send + 'static>;

/// An upgrade about to run on an existing database, passed to the
/// [`before_migrate`](crate::OpenOptions::before_migrate) hook.
///
/// The hook runs after the database is open and before any migration starts, outside any
/// transaction. It's the place to snapshot the database (PLAN 11.4: backups before migrations).
pub struct MigrationPlan<'a> {
    from: i64,
    to: i64,
    conn: &'a Connection,
}

impl MigrationPlan<'_> {
    /// The database's current schema version (at least 1: fresh databases have nothing to back
    /// up, so the hook isn't called for them).
    pub fn from_version(&self) -> i64 {
        self.from
    }

    /// The version the migrations will leave it at ([`SCHEMA_VERSION`]).
    pub fn to_version(&self) -> i64 {
        self.to
    }

    /// Writes a consistent copy of the database to `dest` with `VACUUM INTO`. `dest` must not
    /// exist and must be valid UTF-8.
    pub fn vacuum_into(&self, dest: &Path) -> Result<()> {
        vacuum_into(self.conn, dest)
    }
}

pub(crate) fn vacuum_into(conn: &Connection, dest: &Path) -> Result<()> {
    let dest = dest
        .to_str()
        .ok_or_else(|| Error::invalid(format!("path {} is not UTF-8", dest.display())))?;
    conn.execute("VACUUM INTO ?1", [dest])?;
    Ok(())
}

fn user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// Brings `conn` to the newest schema in `migrations`. Returns the version it started from.
pub(crate) fn migrate(
    conn: &mut Connection,
    migrations: &[Migration],
    before: Option<BeforeMigrate>,
) -> Result<i64> {
    let latest = i64::try_from(migrations.len()).expect("a handful of migrations");
    let found = user_version(conn)?;
    if found > latest {
        return Err(Error::SchemaTooNew {
            found,
            supported: latest,
        });
    }
    if found == latest {
        return Ok(found);
    }
    if found > 0
        && let Some(before) = before
    {
        let plan = MigrationPlan {
            from: found,
            to: latest,
            conn,
        };
        before(&plan).map_err(Error::BeforeMigrate)?;
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another process may have migrated between the check and the lock; start from what's there.
    let current = user_version(&tx)?;
    if current > latest {
        return Err(Error::SchemaTooNew {
            found: current,
            supported: latest,
        });
    }
    let start = usize::try_from(current).map_err(|_| Error::corrupt("negative user_version"))?;
    for migration in &migrations[start..] {
        tracing::info!(migration = migration.name, "applying database migration");
        tx.execute_batch(migration.sql)?;
    }
    tx.pragma_update(None, "user_version", latest)?;
    tx.commit()?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: Migration = Migration {
        name: "first",
        sql: "CREATE TABLE a (x INTEGER) STRICT;",
    };
    const SECOND: Migration = Migration {
        name: "second",
        sql: "CREATE TABLE b (y INTEGER) STRICT;",
    };
    const BROKEN: Migration = Migration {
        name: "broken",
        sql: "CREATE TABLE c (z INTEGER) STRICT; THIS IS NOT SQL;",
    };

    fn tables(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn upgrades_step_by_step_and_calls_the_hook_only_for_existing_databases() {
        let mut conn = Connection::open_in_memory().unwrap();
        let fresh_hook: BeforeMigrate = Box::new(|_| panic!("no backup of a fresh database"));
        assert_eq!(migrate(&mut conn, &[FIRST], Some(fresh_hook)).unwrap(), 0);
        assert_eq!(user_version(&conn).unwrap(), 1);

        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let hook: BeforeMigrate = Box::new(move |plan| {
            // The hook sees the database before the upgrade.
            let has_b = plan
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name = 'b'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap();
            *record.lock().unwrap() = Some((plan.from_version(), plan.to_version(), has_b));
            Ok(())
        });
        assert_eq!(migrate(&mut conn, &[FIRST, SECOND], Some(hook)).unwrap(), 1);
        assert_eq!(*seen.lock().unwrap(), Some((1, 2, 0)));
        assert_eq!(tables(&conn), ["a", "b"]);
        assert_eq!(user_version(&conn).unwrap(), 2);

        // Up to date: nothing runs, the hook isn't called.
        let idle_hook: BeforeMigrate = Box::new(|_| panic!("nothing to migrate"));
        assert_eq!(
            migrate(&mut conn, &[FIRST, SECOND], Some(idle_hook)).unwrap(),
            2
        );
    }

    #[test]
    fn a_failed_migration_rolls_back_every_pending_step() {
        let mut conn = Connection::open_in_memory().unwrap();
        let err = migrate(&mut conn, &[FIRST, BROKEN], None).unwrap_err();
        assert!(matches!(err, Error::Database(_)), "{err}");
        assert_eq!(user_version(&conn).unwrap(), 0);
        assert!(tables(&conn).is_empty());
    }

    #[test]
    fn a_failing_hook_stops_the_upgrade() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &[FIRST], None).unwrap();
        let hook: BeforeMigrate = Box::new(|_| Err("disk full".into()));
        let err = migrate(&mut conn, &[FIRST, SECOND], Some(hook)).unwrap_err();
        assert!(matches!(err, Error::BeforeMigrate(_)), "{err}");
        assert_eq!(user_version(&conn).unwrap(), 1);
        assert_eq!(tables(&conn), ["a"]);
    }

    #[test]
    fn refuses_a_database_from_a_newer_binary() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &[FIRST, SECOND], None).unwrap();
        let err = migrate(&mut conn, &[FIRST], None).unwrap_err();
        assert!(
            matches!(
                err,
                Error::SchemaTooNew {
                    found: 2,
                    supported: 1
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn the_embedded_schema_applies_to_an_empty_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, MIGRATIONS, None).unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        for table in [
            "sessions",
            "messages",
            "summaries",
            "search",
            "inbox",
            "outbox",
            "jobs",
            "job_runs",
            "usage",
            "web_sessions",
            "blobs",
            "routes",
            "routes_imported",
            "toolsets",
            "workspaces",
            "secrets",
            "secret_key",
            "archived_conversations",
            "conversation_titles",
            "user_invites",
            "user_passwords",
            "user_passkeys",
            "passkey_fake_key",
            "oidc_providers",
            "user_oidc_connections",
            "user_link_codes",
            "instances",
        ] {
            assert!(tables(&conn).iter().any(|t| t == table), "missing {table}");
        }
    }

    /// The last migration before instances got ids.
    const BEFORE_INSTANCES: &str = "0027_user_language_locale";

    /// A database as it was before instances got ids, with rows that name channels (`libera`,
    /// `oftc`, `web`), a provider (`anthropic`), and an environment (`box`) in every place.
    fn database_with_named_instances() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        let end = MIGRATIONS
            .iter()
            .position(|m| m.name == BEFORE_INSTANCES)
            .unwrap()
            + 1;
        migrate(&mut conn, &MIGRATIONS[..end], None).unwrap();
        conn.execute_batch(
            r##"INSERT INTO sessions (id, agent, kind, channel, conversation, user_id, started_at)
               VALUES (1, 'jeeves', 'direct', 'libera', '#a', 'owner', 1),
                      (2, 'jeeves', 'direct', 'oftc', '#b', 'owner', 1),
                      (3, 'jeeves', 'job', NULL, NULL, 'owner', 1);
               INSERT INTO messages (session_id, seq, role, content, meta, created_at)
               VALUES (1, 1, 'user', '[]', '{"at":"2026-01-01T00:00:00Z"}', 1),
                      (1, 2, 'assistant', '[]',
                       '{"at":"2026-01-01T00:00:01Z","provider":"anthropic","model":"m"}', 2);
               INSERT INTO inbox (instance, event_id, session_id, payload, state, received_at)
               VALUES ('libera', 'e1', 1, '{}', 'done', 1);
               INSERT INTO outbox (instance, recipient, kind, payload, created_at,
                                   next_attempt_at, expires_at)
               VALUES ('web', 'irc:libera:account:me', 'notice', '{}', 1, 1, 9);
               INSERT INTO workspaces (id, environment, agent, channel, conversation, job_session,
                                       options, description, state, created_at, last_used_at)
               VALUES ('w1', 'box', 'jeeves', 'libera', '#a', NULL, '{}', 'd', 'active', 1, 1),
                      ('w2', 'box', NULL, NULL, NULL, 3, '{}', 'd', 'active', 1, 1);
               INSERT INTO routes (position, channel, agent)
               VALUES (0, 'libera', 'jeeves'), (1, NULL, 'jeeves');
               INSERT INTO archived_conversations (channel, conversation, archived_at)
               VALUES ('libera', '#a', 5);
               INSERT INTO conversation_titles (channel, conversation, title)
               VALUES ('oftc', '#b', 'Named');
               INSERT INTO jobs (agent, creator, spec, created_at)
               VALUES ('jeeves', 'owner',
                       '{"cron":"0 9 * * *","prompt":"p","conversation":{"channel":"libera","id":"#a"}}',
                       1),
                      ('jeeves', 'owner', '{"cron":"0 9 * * *","prompt":"p"}', 1);
               INSERT INTO usage (at, provider, model, agent, session_id, input_tokens,
                                  output_tokens, cache_read_tokens, cache_write_tokens, fallback)
               VALUES (2, 'anthropic', 'm', 'jeeves', 1, 1, 1, 0, 0, 0);
               INSERT INTO ssh_known_hosts (environment, host, port, key_type, public_key,
                                            fingerprint, first_seen_at)
               VALUES ('box', 'example.com', 22, 'ssh-ed25519', 'AAAA', 'SHA256:x', 1);"##,
        )
        .unwrap();
        conn
    }

    fn instances(conn: &Connection) -> Vec<(String, String)> {
        conn.prepare("SELECT kind, name FROM instances ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn the_instances_migration_gives_every_name_in_use_a_row() {
        let mut conn = database_with_named_instances();
        migrate(&mut conn, MIGRATIONS, None).unwrap();
        let pair = |kind: &str, name: &str| (kind.to_owned(), name.to_owned());
        assert_eq!(
            instances(&conn),
            [
                pair("channel", "libera"),
                pair("channel", "oftc"),
                pair("channel", "web"),
                pair("environment", "box"),
                pair("provider", "anthropic"),
            ]
        );
    }

    #[test]
    fn the_web_session_migration_keeps_sessions_and_gives_each_an_id() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..22], None).unwrap();
        conn.execute_batch(
            "INSERT INTO web_sessions (token_hash, user_id, method, created_at, expires_at)
             VALUES (zeroblob(32), 'ann', 'password', 1, 9),
                    (x'0101010101010101010101010101010101010101010101010101010101010101',
                     'bob', 'recovery', 2, 9);",
        )
        .unwrap();
        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 22);
        type Row = (String, String, String, Option<i64>, Option<i64>);
        let rows: Vec<Row> = conn
            .prepare(
                "SELECT id, user_id, method, last_seen_at, reverified_at
                 FROM web_sessions ORDER BY created_at",
            )
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].1.as_str(), rows[0].2.as_str()),
            ("ann", "password")
        );
        assert_eq!(
            (rows[1].1.as_str(), rows[1].2.as_str()),
            ("bob", "recovery")
        );
        assert!(
            rows.iter()
                .all(|r| r.0.len() == 32 && r.3.is_none() && r.4.is_none())
        );
        assert_ne!(rows[0].0, rows[1].0);
        // The rebuilt table keeps the method's check and makes ids unique.
        let unknown = conn.execute(
            "INSERT INTO web_sessions (token_hash, id, user_id, method, created_at, expires_at)
             VALUES (zeroblob(31) || x'02', lower(hex(randomblob(16))), 'ann', 'telepathy', 1, 2)",
            [],
        );
        assert!(unknown.is_err(), "the method is one the store knows");
        let duplicate = conn.execute(
            "INSERT INTO web_sessions (token_hash, id, user_id, method, created_at, expires_at)
             SELECT zeroblob(31) || x'03', id, 'ann', 'password', 1, 2 FROM web_sessions LIMIT 1",
            [],
        );
        assert!(duplicate.is_err(), "a session id is unique");
    }

    #[test]
    fn the_last_sign_in_migration_starts_from_each_users_newest_session() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..23], None).unwrap();
        conn.execute_batch(
            "INSERT INTO users (id, username, display_name, role, state, created_at, updated_at)
             VALUES ('ann', 'ann', 'Ann', 'member', 'active', 1, 1),
                    ('bob', 'bob', 'Bob', 'member', 'active', 1, 1);
             INSERT INTO web_sessions (token_hash, id, user_id, method, created_at, expires_at)
             VALUES (zeroblob(32), lower(hex(randomblob(16))), 'ann', 'password', 5, 99),
                    (x'0202020202020202020202020202020202020202020202020202020202020202',
                     lower(hex(randomblob(16))), 'ann', 'passkey', 8, 99);",
        )
        .unwrap();
        migrate(&mut conn, MIGRATIONS, None).unwrap();
        let times: Vec<(String, Option<i64>)> = conn
            .prepare("SELECT id, last_sign_in_at FROM users ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            times,
            [("ann".to_owned(), Some(8)), ("bob".to_owned(), None)]
        );
    }

    #[test]
    fn the_date_time_format_migration_leaves_existing_users_on_the_defaults() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..24], None).unwrap();
        conn.execute_batch(
            "INSERT INTO users (id, username, display_name, role, state, created_at, updated_at)
             VALUES ('ann', 'ann', 'Ann', 'member', 'active', 1, 1);",
        )
        .unwrap();
        migrate(&mut conn, MIGRATIONS, None).unwrap();
        let formats: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT date_format, time_format FROM users WHERE id = 'ann'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(formats, (None, None));
        conn.execute(
            "UPDATE users SET date_format = 'yyyy-mm-dd', time_format = 'HH:mm'",
            [],
        )
        .unwrap();
        let empty = conn.execute("UPDATE users SET date_format = ''", []);
        assert!(empty.is_err(), "an empty name is not a format");
    }

    #[test]
    fn the_language_locale_migration_leaves_existing_users_unset() {
        let mut conn = Connection::open_in_memory().unwrap();
        let before = MIGRATIONS
            .iter()
            .position(|m| m.name == "0027_user_language_locale")
            .unwrap();
        migrate(&mut conn, &MIGRATIONS[..before], None).unwrap();
        conn.execute_batch(
            "INSERT INTO users (id, username, display_name, role, state, created_at, updated_at)
             VALUES ('ann', 'ann', 'Ann', 'member', 'active', 1, 1);",
        )
        .unwrap();
        migrate(&mut conn, MIGRATIONS, None).unwrap();
        let tags: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT language, locale FROM users WHERE id = 'ann'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(tags, (None, None));
        conn.execute("UPDATE users SET language = 'fr', locale = 'pt-BR'", [])
            .unwrap();
        let empty = conn.execute("UPDATE users SET locale = ''", []);
        assert!(empty.is_err(), "an empty tag is not a locale");
    }

    #[test]
    fn the_operator_reason_migration_keeps_workspaces_and_allows_the_reason() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..5], None).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                 description, state, created_at, last_used_at, deleted_at, delete_reason)
             VALUES ('ws-1', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'deleted', 1, 1, 2,
                 'model_delete'),
                    ('ws-2', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'active', 3, 3, NULL,
                 NULL);",
        )
        .unwrap();
        let rejected = conn.execute(
            "UPDATE workspaces SET delete_reason = 'operator' WHERE id = 'ws-1'",
            [],
        );
        assert!(rejected.is_err(), "0005 doesn't know the reason");

        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 5);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM workspaces ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(ids, ["ws-1", "ws-2"]);
        conn.execute(
            "UPDATE workspaces SET delete_reason = 'operator' WHERE id = 'ws-1'",
            [],
        )
        .unwrap();
        // The one-active-workspace-per-owner index came along.
        let second = conn.execute(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                 description, state, created_at, last_used_at)
             VALUES ('ws-3', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'active', 4, 4)",
            [],
        );
        assert!(second.is_err());
    }

    #[test]
    fn the_chat_deleted_reason_migration_keeps_workspaces_and_allows_the_reason() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..9], None).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                 description, state, created_at, last_used_at, deleted_at, delete_reason)
             VALUES ('ws-1', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'deleted', 1, 1, 2,
                 'operator'),
                    ('ws-2', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'active', 3, 3, NULL,
                 NULL);",
        )
        .unwrap();
        let set_reason = "UPDATE workspaces SET delete_reason = 'chat_deleted' WHERE id = 'ws-1'";
        assert!(
            conn.execute(set_reason, []).is_err(),
            "0006 doesn't know the reason"
        );

        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 9);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT id, state FROM workspaces ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("ws-1".to_owned(), "deleted".to_owned()),
                ("ws-2".to_owned(), "active".to_owned())
            ]
        );
        conn.execute(set_reason, []).unwrap();
        let second = conn.execute(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                 description, state, created_at, last_used_at)
             VALUES ('ws-3', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'active', 4, 4)",
            [],
        );
        assert!(second.is_err(), "the one-active-workspace index came along");
    }

    #[test]
    fn the_doozers_reason_migration_renames_the_stored_reason() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..10], None).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                 description, state, created_at, last_used_at, deleted_at, delete_reason)
             VALUES ('ws-1', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'deleted', 1, 1, 2,
                 'removed_outside_giles'),
                    ('ws-2', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'deleted', 3, 3, 4,
                 'operator'),
                    ('ws-3', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'active', 5, 5, NULL,
                 NULL);",
        )
        .unwrap();

        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 10);
        let rows: Vec<(String, Option<String>)> = conn
            .prepare("SELECT id, delete_reason FROM workspaces ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (
                    "ws-1".to_owned(),
                    Some("removed_outside_doozers".to_owned())
                ),
                ("ws-2".to_owned(), Some("operator".to_owned())),
                ("ws-3".to_owned(), None),
            ]
        );
        let old = "UPDATE workspaces SET delete_reason = 'removed_outside_giles' WHERE id = 'ws-1'";
        assert!(conn.execute(old, []).is_err(), "the old name is gone");
        let second = conn.execute(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                 description, state, created_at, last_used_at)
             VALUES ('ws-4', 'box', 'jeeves', 'web', 'c1', '{}', 'a box', 'active', 6, 6)",
            [],
        );
        assert!(second.is_err(), "the one-active-workspace index came along");
    }

    #[test]
    fn the_key_user_migration_backfills_conversations_from_their_direct_sessions() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..12], None).unwrap();
        conn.execute_batch(
            "INSERT INTO sessions (id, agent, kind, channel, conversation, user_id, started_at,
                 ended_at)
             VALUES (1, 'jeeves', 'direct', 'web', 'c1', 'old', 1, 2),
                    (2, 'jeeves', 'direct', 'web', 'c1', 'owner', 3, NULL),
                    (3, 'jeeves', 'group', 'chat', 'g1', NULL, 1, NULL),
                    (4, 'jeeves', 'direct', 'web', 'c3', 'owner', 1, NULL),
                    (5, 'jeeves', 'job', NULL, NULL, 'owner', 1, NULL);
             INSERT INTO workspaces (id, environment, agent, channel, conversation, job_session,
                 options, description, state, created_at, last_used_at, deleted_at, delete_reason)
             VALUES ('ws-direct', 'box', 'jeeves', 'web', 'c1', NULL, '{}', 'a box', 'active', 1,
                 1, NULL, NULL),
                    ('ws-group', 'box', 'jeeves', 'chat', 'g1', NULL, '{}', 'a box', 'active', 1,
                 1, NULL, NULL),
                    ('ws-nosession', 'box', 'jeeves', 'web', 'c2', NULL, '{}', 'a box', 'active',
                 1, 1, NULL, NULL),
                    ('ws-old', 'box', 'jeeves', 'web', 'c3', NULL, '{}', 'a box', 'deleted', 1, 1,
                 2, 'operator'),
                    ('ws-job', 'box', NULL, NULL, NULL, 5, '{}', 'a box', 'active', 1, 1, NULL,
                 NULL);",
        )
        .unwrap();

        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 12);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let rows: Vec<(String, Option<String>)> = conn
            .prepare("SELECT id, key_user FROM workspaces ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("ws-direct".to_owned(), Some("owner".to_owned())),
                ("ws-group".to_owned(), None),
                ("ws-job".to_owned(), None),
                ("ws-nosession".to_owned(), None),
                ("ws-old".to_owned(), Some("owner".to_owned())),
            ]
        );
    }

    #[test]
    fn the_workspace_user_migration_gives_conversation_workspaces_their_key_user_as_owner() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..15], None).unwrap();
        conn.execute_batch(
            "INSERT INTO workspaces (id, environment, agent, channel, conversation, job_session,
                 options, description, state, created_at, last_used_at, deleted_at, delete_reason,
                 key_user)
             VALUES ('ws-direct', 'box', 'jeeves', 'web', 'c1', NULL, '{}', 'a box', 'active', 1,
                 1, NULL, NULL, 'owner'),
                    ('ws-group', 'box', 'jeeves', 'chat', 'g1', NULL, '{}', 'a box', 'active', 1,
                 1, NULL, NULL, NULL),
                    ('ws-old', 'box', 'jeeves', 'web', 'c1', NULL, '{}', 'a box', 'deleted', 1, 1,
                 2, 'operator', 'owner'),
                    ('ws-job', 'box', NULL, NULL, NULL, 5, '{}', 'a box', 'active', 1, 1, NULL,
                 NULL, 'owner');",
        )
        .unwrap();

        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 15);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let rows: Vec<(String, Option<String>)> = conn
            .prepare("SELECT id, user_id FROM workspaces ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("ws-direct".to_owned(), Some("owner".to_owned())),
                ("ws-group".to_owned(), None),
                ("ws-job".to_owned(), None),
                ("ws-old".to_owned(), Some("owner".to_owned())),
            ]
        );

        // The one-active-workspace index now allows one per user, and still one per group.
        let insert = |id: &str, channel: &str, user: Option<&str>| {
            conn.execute(
                "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                     description, state, created_at, last_used_at, user_id)
                 VALUES (?1, 'box', 'jeeves', ?2, 'c1', '{}', 'a box', 'active', 6, 6, ?3)",
                rusqlite::params![id, channel, user],
            )
        };
        assert!(insert("ws-again", "web", Some("owner")).is_err());
        insert("ws-bob", "web", Some("bob")).unwrap();
        assert!(
            conn.execute(
                "INSERT INTO workspaces (id, environment, agent, channel, conversation, options,
                     description, state, created_at, last_used_at)
                 VALUES ('ws-group-twice', 'box', 'jeeves', 'chat', 'g1', '{}', 'a box', 'active',
                     6, 6)",
                [],
            )
            .is_err(),
            "a group conversation still has one"
        );
    }

    #[test]
    fn the_user_invites_migration_calls_existing_sessions_recovery_logins() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..17], None).unwrap();
        conn.execute(
            "INSERT INTO web_sessions (token_hash, user_id, created_at, expires_at)
             VALUES (zeroblob(32), 'owner', 1, 2)",
            [],
        )
        .unwrap();

        assert_eq!(migrate(&mut conn, MIGRATIONS, None).unwrap(), 17);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        let method: String = conn
            .query_row("SELECT method FROM web_sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(method, "recovery");
        let unknown = conn.execute(
            "INSERT INTO web_sessions (token_hash, id, user_id, method, created_at, expires_at)
             VALUES (zeroblob(31) || x'01', lower(hex(randomblob(16))), 'owner', 'telepathy', 1, 2)",
            [],
        );
        assert!(unknown.is_err(), "the method is one the store knows");
    }
}

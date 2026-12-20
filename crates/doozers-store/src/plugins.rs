//! `plugins`: how the core connects to each remote plugin, set in the web UI.
//!
//! A row holds the settings of the connection the core owns, as the JSON text the core gave
//! (the auth method, and for OAuth the token URL, client id, and scopes). The store checks nothing
//! about it: parsing and validating it is the core's business (`doozers_core::plugins`). The
//! credentials themselves are secrets, in the secret store. A plugin with no row has no
//! credentials yet.
//!
//! Plugins are named as in `doozers.toml`, unique per kind without regard to ASCII case (the
//! column's `NOCASE` collation), and every lookup ignores case too; the name comes back as it was
//! first written.
//!
//! The `auth` of the `doozers.toml` tables is imported once ([`Store::plugins_import`]), the way
//! `[[routes]]` are: a marker row says it ran, and after that the file's `auth` is never read.

use doozers_types::{Kind, Timestamp};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::time::to_millis;
use crate::{Error, Result, Store, get_time, query_all};

/// A plugin's stored connection settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPlugin {
    /// The plugin's kind: a channel or an environment.
    pub kind: Kind,
    /// The plugin's name, as written.
    pub name: String,
    /// The settings, as JSON text.
    pub connection: String,
    /// When the settings were first stored.
    pub created_at: Timestamp,
    /// When the settings were last changed.
    pub updated_at: Timestamp,
}

const COLUMNS: &str = "kind, name, connection, created_at, updated_at";

fn parse_kind(text: &str) -> Result<Kind> {
    Kind::ALL
        .into_iter()
        .find(|kind| kind.as_str() == text)
        .ok_or_else(|| Error::corrupt(format!("plugin kind {text:?}")))
}

fn from_row(row: &Row<'_>) -> Result<StoredPlugin> {
    Ok(StoredPlugin {
        kind: parse_kind(&row.get::<_, String>(0)?)?,
        name: row.get(1)?,
        connection: row.get(2)?,
        created_at: get_time(row, 3)?,
        updated_at: get_time(row, 4)?,
    })
}

/// Remote channels, environments, and providers have connection settings. A toolset has its own.
fn check_kind(kind: Kind) -> Result<()> {
    match kind {
        Kind::Channel | Kind::Environment | Kind::Provider => Ok(()),
        Kind::Toolset => Err(Error::InvalidRequest(format!(
            "a {kind} plugin has no stored connection"
        ))),
    }
}

fn find(conn: &Connection, kind: Kind, name: &str) -> Result<Option<StoredPlugin>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM plugins WHERE kind = ?1 AND name = ?2"
    ))?;
    stmt.query_row(params![kind.as_str(), name], |row| Ok(from_row(row)))
        .optional()?
        .transpose()
}

/// A plugin's connection settings to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPlugin {
    /// The plugin's kind: a channel or an environment.
    pub kind: Kind,
    /// The plugin's name.
    pub name: String,
    /// The settings, as JSON text.
    pub connection: String,
}

impl Store {
    /// Every plugin with stored settings, ordered by kind, then lower-cased name.
    pub async fn plugins(&self) -> Result<Vec<StoredPlugin>> {
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM plugins ORDER BY kind, lower(name), name"
            ))?;
            query_all(&mut stmt, [], from_row)
        })
        .await
    }

    /// The stored settings of the `kind` plugin `name` (any case), if it has any.
    pub async fn plugin(&self, kind: Kind, name: &str) -> Result<Option<StoredPlugin>> {
        let name = name.to_owned();
        self.read(move |conn| find(conn, kind, &name)).await
    }

    /// Stores `connection` as the settings of the `kind` plugin `name`: adds the row, or replaces
    /// the settings of the one there (any case), keeping its name and `created_at`. Returns the
    /// row.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for a kind that has no connection settings.
    pub async fn plugin_set(
        &self,
        kind: Kind,
        name: &str,
        connection: &str,
        now: Timestamp,
    ) -> Result<StoredPlugin> {
        check_kind(kind)?;
        let (name, connection) = (name.to_owned(), connection.to_owned());
        self.write(move |conn| {
            let now = to_millis(now);
            conn.prepare_cached(
                "INSERT INTO plugins (kind, name, connection, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT (kind, name)
                 DO UPDATE SET connection = excluded.connection, updated_at = excluded.updated_at",
            )?
            .execute(params![kind.as_str(), name, connection, now])?;
            find(conn, kind, &name)?.ok_or_else(|| Error::corrupt("a plugin row just stored"))
        })
        .await
    }

    /// Renames the `kind` plugin `old` (any case) to `new`, keeping its settings and times.
    /// Returns `false` if there is no such row.
    ///
    /// # Errors
    ///
    /// [`Error::Conflict`] if `new` is another plugin's name; a change of case alone is allowed.
    pub async fn plugin_rename(
        &self,
        kind: Kind,
        old: &str,
        new: &str,
        _now: Timestamp,
    ) -> Result<bool> {
        check_kind(kind)?;
        let (old, new) = (old.to_owned(), new.to_owned());
        self.write(move |conn| {
            let Some(row) = find(conn, kind, &old)? else {
                return Ok(false);
            };
            if !row.name.eq_ignore_ascii_case(&new) && find(conn, kind, &new)?.is_some() {
                return Err(Error::Conflict(format!(
                    "the {kind} plugin {new:?} has connection credentials already"
                )));
            }
            conn.prepare_cached("UPDATE plugins SET name = ?3 WHERE kind = ?1 AND name = ?2")?
                .execute(params![kind.as_str(), old, new])?;
            Ok(true)
        })
        .await
    }

    /// Whether the import of the `auth` of `doozers.toml` has run
    /// ([`plugins_import`](Self::plugins_import)).
    pub async fn plugins_imported(&self) -> Result<bool> {
        self.read(|conn| {
            let done: i64 =
                conn.query_row("SELECT count(*) FROM plugins_imported", [], |r| r.get(0))?;
            Ok(done > 0)
        })
        .await
    }

    /// Imports `plugins`, once: if the import has never run, it stores each one that has no row
    /// yet and records that it ran. Returns how many rows it stored, or `None` if the import had
    /// run before, in which case nothing changes, whatever `plugins` holds. Nothing is stored if
    /// the import fails.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for a kind that has no connection settings.
    pub async fn plugins_import(
        &self,
        plugins: Vec<NewPlugin>,
        now: Timestamp,
    ) -> Result<Option<usize>> {
        for plugin in &plugins {
            check_kind(plugin.kind)?;
        }
        self.write(move |conn| {
            let done: i64 =
                conn.query_row("SELECT count(*) FROM plugins_imported", [], |r| r.get(0))?;
            if done > 0 {
                return Ok(None);
            }
            let now = to_millis(now);
            conn.execute(
                "INSERT INTO plugins_imported (id, at) VALUES (1, ?1)",
                [now],
            )?;
            let mut stored = 0;
            for plugin in &plugins {
                stored += conn
                    .prepare_cached(
                        "INSERT OR IGNORE INTO plugins
                         (kind, name, connection, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?4)",
                    )?
                    .execute(params![
                        plugin.kind.as_str(),
                        plugin.name,
                        plugin.connection,
                        now
                    ])?;
            }
            Ok(Some(stored))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::tests::{at, store};

    fn new(kind: Kind, name: &str, connection: &str) -> NewPlugin {
        NewPlugin {
            kind,
            name: name.to_owned(),
            connection: connection.to_owned(),
        }
    }

    #[tokio::test]
    async fn a_plugin_with_no_row_has_no_settings() {
        let (_dir, store) = store().await;
        assert!(store.plugins().await.unwrap().is_empty());
        assert_eq!(store.plugin(Kind::Channel, "mail").await.unwrap(), None);
    }

    #[tokio::test]
    async fn settings_are_per_kind_and_ignore_case() {
        let (_dir, store) = store().await;
        let mail = store
            .plugin_set(Kind::Channel, "Mail", r#"{"auth":"none"}"#, at(0))
            .await
            .unwrap();
        assert_eq!((mail.name.as_str(), mail.created_at), ("Mail", at(0)));
        // A lookup in any case finds it, and a plugin of another kind with the name is another.
        assert_eq!(
            store.plugin(Kind::Channel, "mail").await.unwrap(),
            Some(mail)
        );
        assert_eq!(store.plugin(Kind::Environment, "mail").await.unwrap(), None);

        // Setting it again replaces the settings, and keeps the name and the first time.
        let again = store
            .plugin_set(Kind::Channel, "MAIL", r#"{"auth":"bearer"}"#, at(5))
            .await
            .unwrap();
        assert_eq!(again.name, "Mail");
        assert_eq!(again.connection, r#"{"auth":"bearer"}"#);
        assert_eq!((again.created_at, again.updated_at), (at(0), at(5)));
        assert_eq!(store.plugins().await.unwrap(), [again]);
    }

    #[tokio::test]
    async fn a_rename_keeps_the_settings_and_never_merges() {
        let (_dir, store) = store().await;
        assert!(
            !store
                .plugin_rename(Kind::Channel, "a", "b", at(0))
                .await
                .unwrap()
        );
        store
            .plugin_set(Kind::Channel, "a", "{\"auth\":\"none\"}", at(0))
            .await
            .unwrap();
        store
            .plugin_set(Kind::Channel, "c", "{}", at(0))
            .await
            .unwrap();
        let err = store
            .plugin_rename(Kind::Channel, "a", "C", at(1))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        assert!(
            store
                .plugin_rename(Kind::Channel, "A", "b", at(1))
                .await
                .unwrap()
        );
        assert_eq!(store.plugin(Kind::Channel, "a").await.unwrap(), None);
        let moved = store.plugin(Kind::Channel, "b").await.unwrap().unwrap();
        assert_eq!((moved.name.as_str(), moved.created_at), ("b", at(0)));
        assert_eq!(moved.connection, "{\"auth\":\"none\"}");
        // A change of case alone is the same plugin.
        assert!(
            store
                .plugin_rename(Kind::Channel, "b", "B", at(2))
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .plugin(Kind::Channel, "b")
                .await
                .unwrap()
                .unwrap()
                .name,
            "B"
        );
    }

    #[tokio::test]
    async fn a_toolset_has_no_settings_and_a_provider_has() {
        let (_dir, store) = store().await;
        let toolset = Kind::Toolset;
        let err = store
            .plugin_set(toolset, "x", "{}", at(0))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        let err = store
            .plugins_import(vec![new(toolset, "x", "{}")], at(0))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert!(!store.plugins_imported().await.unwrap());
        store
            .plugin_set(Kind::Provider, "x", "{}", at(0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_import_runs_once() {
        let (_dir, store) = store().await;
        assert!(!store.plugins_imported().await.unwrap());
        let imported = store
            .plugins_import(
                vec![
                    new(Kind::Channel, "mail", r#"{"auth":"none"}"#),
                    new(Kind::Environment, "docker", r#"{"auth":"none"}"#),
                ],
                at(0),
            )
            .await
            .unwrap();
        assert_eq!(imported, Some(2));
        assert!(store.plugins_imported().await.unwrap());

        // The file is not read again: later rows are not imported.
        let again = store
            .plugins_import(vec![new(Kind::Channel, "late", "{}")], at(1))
            .await
            .unwrap();
        assert_eq!(again, None);
        let names: Vec<String> = store
            .plugins()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["mail", "docker"]);
    }

    #[tokio::test]
    async fn an_empty_import_still_counts_and_an_import_keeps_what_is_there() {
        let (_dir, store) = store().await;
        assert_eq!(
            store.plugins_import(Vec::new(), at(0)).await.unwrap(),
            Some(0)
        );
        assert_eq!(
            store
                .plugins_import(vec![new(Kind::Channel, "late", "{}")], at(1))
                .await
                .unwrap(),
            None
        );
        assert!(store.plugins().await.unwrap().is_empty());

        let (_dir, other) = crate::sessions::tests::store().await;
        let store = other;
        store
            .plugin_set(Kind::Channel, "mail", r#"{"auth":"bearer"}"#, at(0))
            .await
            .unwrap();
        let imported = store
            .plugins_import(
                vec![new(Kind::Channel, "Mail", r#"{"auth":"none"}"#)],
                at(1),
            )
            .await
            .unwrap();
        assert_eq!(imported, Some(0));
        let kept = store.plugin(Kind::Channel, "mail").await.unwrap().unwrap();
        assert_eq!(kept.connection, r#"{"auth":"bearer"}"#);
    }
}

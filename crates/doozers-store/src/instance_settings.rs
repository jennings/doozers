//! The instances the web UI manages: their plugin and settings, in the `instances` rows that give
//! every instance its id ([`crate::instances`]).
//!
//! A row with a `plugin` is a managed instance. The store keeps its `settings` as the JSON object
//! it was given and checks nothing about it: parsing and validating settings is the core's
//! business (`doozers_core::instances`), and secrets never get here, they are in the secret store
//! under the instance's id. Rows with no plugin only name an instance, for the data that refers to
//! it ([`Store::managed_instances`] leaves them out).
//!
//! Names are unique per kind ignoring case among the live global instances (`owner` is null),
//! managed or not, and among the live instances one user owns. The two are never checked against
//! each other. A name that only a row without a plugin has is adopted by the global instance
//! created with it, so the history of that name stays with the new instance, as it does for an
//! instance a configuration names. An instance a user owns is always new: no history is held
//! under a user's name, and the rows that refer to it do so by its id.
//!
//! `updated_at` is the stale-update token: [`Store::instance_update`] can name the value the
//! caller loaded and fails with [`Error::StaleInstance`] if it has moved. An update or rename
//! stamps it with the caller's `now`, but never earlier than a millisecond past the stored value,
//! so two writes in the same millisecond, or after the clock stepped back, still differ.
//!
//! Importing the `[<kind>.<name>]` tables of `doozers.toml` as instances happens once per kind: a
//! row in `instances_imported` says it did ([`Store::instances_import`]), the way the routes and
//! the remote plugins' `auth` are imported.

use doozers_types::{Kind, Timestamp, UserId};
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::instances::{Instance, InstanceId, SELECT_INSTANCE, ensure_live, find_live, find_owned};
use crate::time::to_millis;
use crate::toolsets::next_stamp;
use crate::{Error, Result, Store, query_all, query_opt};

/// An instance to import: a table of `doozers.toml`, as the instance it becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewInstance {
    /// The instance's name.
    pub name: String,
    /// The plugin it is of.
    pub plugin: String,
    /// The settings that aren't secrets, a JSON object.
    pub settings: Value,
}

/// `settings` as the text stored.
pub(crate) fn settings_text(settings: &Value) -> Result<String> {
    if settings.is_object() {
        Ok(settings.to_string())
    } else {
        Err(Error::invalid("an instance's settings are a JSON object"))
    }
}

/// The live instance with `id`.
fn find_id(conn: &Connection, id: InstanceId) -> Result<Option<Instance>> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SELECT_INSTANCE} WHERE id = ?1 AND deleted_at IS NULL"
    ))?;
    query_opt(&mut stmt, [id], crate::instances::instance_from_row)
}

pub(crate) fn require(conn: &Connection, id: InstanceId) -> Result<Instance> {
    find_id(conn, id)?.ok_or(Error::NoSuchInstance)
}

/// Whether the instance `id` is awaiting the import of its settings.
fn is_awaiting(conn: &Connection, id: InstanceId) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT count(*) FROM instances_awaiting_import WHERE instance_id = ?1")?
        .query_row([id], |row| row.get::<_, i64>(0))?
        == 1)
}

fn clear_awaiting(conn: &Connection, id: InstanceId) -> Result<()> {
    conn.prepare_cached("DELETE FROM instances_awaiting_import WHERE instance_id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Makes the live instance `name` of `kind` an instance of `plugin` with `settings`, if it isn't
/// managed yet: adopts the row that only names it, or adds one. Returns `None` if a managed
/// instance has the name. The name is stored as given.
pub(crate) fn adopt(
    conn: &Connection,
    kind: Kind,
    name: &str,
    plugin: &str,
    settings: &str,
    now: i64,
) -> Result<Option<InstanceId>> {
    if name.is_empty() || plugin.is_empty() {
        return Err(Error::invalid("an instance needs a name and a plugin"));
    }
    let row = ensure_live(conn, kind, name)?;
    if !row.plugin.is_empty() {
        return Ok(None);
    }
    conn.prepare_cached(
        "UPDATE instances
         SET name = ?2, plugin = ?3, owner = NULL, settings = ?4, created_at = ?5, updated_at = ?5
         WHERE id = ?1",
    )?
    .execute(params![row.id, name, plugin, settings, now])?;
    Ok(Some(row.id))
}

impl Store {
    /// The live instances of `kind` that have a plugin, global and owned by users, ordered by
    /// lower-cased name, then name.
    pub async fn managed_instances(&self, kind: Kind) -> Result<Vec<Instance>> {
        self.read(move |conn| {
            let mut stmt = conn.prepare_cached(&format!(
                "{SELECT_INSTANCE}
                 WHERE kind = ?1 AND deleted_at IS NULL AND plugin <> ''
                 ORDER BY lower(name), name"
            ))?;
            query_all(
                &mut stmt,
                [kind.as_str()],
                crate::instances::instance_from_row,
            )
        })
        .await
    }

    /// The live instance with `id`, if there is one.
    pub async fn instance_by_id(&self, id: InstanceId) -> Result<Option<Instance>> {
        self.read(move |conn| find_id(conn, id)).await
    }

    /// Adds the instance `name` of `kind`, global, of `plugin` with `settings`, stamped `now`, and
    /// returns it. A row that only names an instance called `name` (ignoring case) is adopted: the
    /// new instance keeps its id, and so the history that refers to it.
    ///
    /// # Errors
    ///
    /// [`Error::InstanceExists`] if a managed instance of `kind` has the name, ignoring ASCII case;
    /// [`Error::InvalidRequest`] if `name` or `plugin` is empty or `settings` isn't an object.
    /// Nothing changes in either case.
    pub async fn instance_create(
        &self,
        kind: Kind,
        name: &str,
        plugin: &str,
        settings: &Value,
        now: Timestamp,
    ) -> Result<Instance> {
        let (name, plugin, settings) =
            (name.to_owned(), plugin.to_owned(), settings_text(settings)?);
        self.write(move |conn| {
            let id = adopt(conn, kind, &name, &plugin, &settings, to_millis(now))?
                .ok_or(Error::InstanceExists)?;
            require(conn, id)
        })
        .await
    }

    /// Adds the instance `name` of `kind` that `owner` owns, of `plugin` with `settings`, stamped
    /// `now`, and returns it. Names are unique per owner and kind, ignoring ASCII case, and never
    /// checked against the global instances' or another owner's.
    ///
    /// # Errors
    ///
    /// [`Error::InstanceExists`] if `owner` has an instance of `kind` with the name;
    /// [`Error::InvalidRequest`] if `name` or `plugin` is empty or `settings` isn't an object.
    /// Nothing changes in either case.
    pub async fn instance_create_owned(
        &self,
        kind: Kind,
        owner: &UserId,
        name: &str,
        plugin: &str,
        settings: &Value,
        now: Timestamp,
    ) -> Result<Instance> {
        if name.is_empty() || plugin.is_empty() {
            return Err(Error::invalid("an instance needs a name and a plugin"));
        }
        let (owner, name, plugin, settings) = (
            owner.clone(),
            name.to_owned(),
            plugin.to_owned(),
            settings_text(settings)?,
        );
        self.write(move |conn| {
            if find_owned(conn, kind, &owner, &name)?.is_some() {
                return Err(Error::InstanceExists);
            }
            let now = to_millis(now);
            conn.prepare_cached(
                "INSERT INTO instances
                    (kind, name, plugin, owner, settings, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            )?
            .execute(params![
                kind.as_str(),
                name,
                plugin,
                owner.as_str(),
                settings,
                now
            ])?;
            find_owned(conn, kind, &owner, &name)?
                .ok_or_else(|| Error::corrupt("an instance vanished after it was inserted"))
        })
        .await
    }

    /// Renames the live instance `id` to `new`, and stamps it `now` (or just past the stored
    /// `updated_at`, whichever is later). For an instance a user owns, whose name no history
    /// holds: the rows that refer to it do so by its id. Returns the renamed instance.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if there is no live instance with the id;
    /// [`Error::InstanceExists`] if another live instance with the same owner and kind has the
    /// name, ignoring ASCII case; [`Error::InvalidRequest`] if `new` is empty. Nothing changes.
    pub async fn instance_rename_owned(
        &self,
        id: InstanceId,
        new: &str,
        now: Timestamp,
    ) -> Result<Instance> {
        if new.is_empty() {
            return Err(Error::invalid("an instance needs a name"));
        }
        let new = new.to_owned();
        self.write(move |conn| {
            let current = require(conn, id)?;
            let Some(owner) = &current.owner else {
                return Err(Error::invalid(
                    "only an instance a user owns is renamed here",
                ));
            };
            if find_owned(conn, current.kind, owner, &new)?.is_some_and(|other| other.id != id) {
                return Err(Error::InstanceExists);
            }
            let stamp = next_stamp(now, current.updated_at)?;
            conn.prepare_cached("UPDATE instances SET name = ?2, updated_at = ?3 WHERE id = ?1")?
                .execute(params![id, new, stamp])?;
            require(conn, id)
        })
        .await
    }

    /// Removes every instance of `kind` that `user` owns, live or not, from the user: a live one
    /// becomes a tombstone at `at` with no settings, and every row loses its owner. The name of
    /// each becomes `my:<name>`, which no live instance can have (names never contain `:`), so
    /// the history that refers to it (usage) still says it was a user's instance and no one's.
    /// Returns how many instances were live. What forgetting a user does last for their
    /// instances of one kind, after that kind's manager stopped them. The user's instances of
    /// another kind keep their owner, for that kind's own step to find.
    pub async fn instances_forget_user(
        &self,
        user: &UserId,
        kind: Kind,
        at: Timestamp,
    ) -> Result<usize> {
        let user = user.to_string();
        self.write(move |conn| {
            // What was linked through a channel of theirs goes with it, when the instance
            // wasn't removed through the manager first.
            conn.prepare_cached(
                "DELETE FROM user_channel_identities WHERE channel_instance_id IN
                    (SELECT id FROM instances WHERE owner = ?1 AND kind = ?2)",
            )?
            .execute(params![user, kind.as_str()])?;
            let live = conn
                .prepare_cached(
                    "UPDATE instances
                     SET deleted_at = ?3, settings = '{}', state = NULL, admin_disabled = 0
                     WHERE owner = ?1 AND kind = ?2 AND deleted_at IS NULL",
                )?
                .execute(params![user, kind.as_str(), to_millis(at)])?;
            conn.prepare_cached(
                "UPDATE instances SET name = 'my:' || name, owner = NULL
                 WHERE owner = ?1 AND kind = ?2",
            )?
            .execute(params![user, kind.as_str()])?;
            Ok(live)
        })
        .await
    }

    /// Replaces the settings of the live instance `id`, stamps it `now` (or just past the stored
    /// `updated_at`, whichever is later), and returns it. When `expected_updated_at` is set, it
    /// must equal the stored `updated_at`; the compare and the write are one transaction, so a
    /// concurrent change can't slip between.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if there is no live instance with the id (checked first);
    /// [`Error::StaleInstance`] if `expected_updated_at` is set and differs from the stored
    /// value; [`Error::InvalidRequest`] if `settings` isn't an object. Nothing changes in any
    /// case.
    pub async fn instance_update(
        &self,
        id: InstanceId,
        settings: &Value,
        expected_updated_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<Instance> {
        let settings = settings_text(settings)?;
        self.write(move |conn| {
            let current = require(conn, id)?;
            if expected_updated_at
                .is_some_and(|expected| to_millis(expected) != to_millis(current.updated_at))
            {
                return Err(Error::StaleInstance);
            }
            let stamp = next_stamp(now, current.updated_at)?;
            conn.prepare_cached(
                "UPDATE instances SET settings = ?2, updated_at = ?3 WHERE id = ?1",
            )?
            .execute(params![id, settings, stamp])?;
            // What an admin saved is the instance's settings: nothing is left to import.
            clear_awaiting(conn, id)?;
            require(conn, id)
        })
        .await
    }

    /// Writes `row` over the live instance with its id: its name, settings, and both times,
    /// exactly as `row` has them. A caller that changed an instance and then has to take the
    /// change back uses this to leave it as it was, `updated_at` included (an update or rename
    /// moves that on, and a form opened before would then be stale).
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if no live instance has the id (checked first);
    /// [`Error::InstanceExists`] if `row.name` belongs to another live instance of the kind.
    /// Nothing changes in either case.
    pub async fn instance_restore(&self, row: &Instance) -> Result<()> {
        let row = row.clone();
        let settings = settings_text(&row.settings)?;
        self.write(move |conn| {
            let current = require(conn, row.id)?;
            let other = match &current.owner {
                Some(owner) => find_owned(conn, current.kind, owner, &row.name)?,
                None => find_live(conn, current.kind, &row.name)?,
            };
            if other.is_some_and(|other| other.id != row.id) {
                return Err(Error::InstanceExists);
            }
            conn.prepare_cached(
                "UPDATE instances
                 SET name = ?2, settings = ?3, created_at = ?4, updated_at = ?5
                 WHERE id = ?1",
            )?
            .execute(params![
                row.id,
                row.name,
                settings,
                to_millis(row.created_at),
                to_millis(row.updated_at),
            ])?;
            Ok(())
        })
        .await
    }

    /// Takes the plugin and settings off the live instance `before.id`, leaving the row as
    /// `before` had it: a row that only names an instance. What a caller uses to take back an
    /// [`instance_create`](Self::instance_create) that adopted such a row, so its history stays
    /// with the name instead of ending in a tombstone.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if no live instance has the id. Nothing changes.
    pub async fn instance_unmanage(&self, before: &Instance) -> Result<()> {
        let before = before.clone();
        self.write(move |conn| {
            require(conn, before.id)?;
            conn.prepare_cached(
                "UPDATE instances
                 SET name = ?2, plugin = '', owner = NULL, settings = '{}', state = NULL,
                     created_at = ?3, updated_at = ?4
                 WHERE id = ?1",
            )?
            .execute(params![
                before.id,
                before.name,
                to_millis(before.created_at),
                to_millis(before.updated_at),
            ])?;
            // A row that names an instance has no access: the next instance of the name starts
            // open.
            crate::instance_access::clear_access(conn, before.id)?;
            Ok(())
        })
        .await
    }

    /// Whether the live instance `id` is awaiting the import of its settings
    /// ([`instances_import_awaiting`](Self::instances_import_awaiting)).
    pub async fn instance_awaiting_import(&self, id: InstanceId) -> Result<bool> {
        self.read(move |conn| is_awaiting(conn, id)).await
    }

    /// Stores `settings` as the settings of the live instance `id`, stamps it `now` (or just past
    /// the stored `updated_at`, whichever is later), and ends its wait for the import, in one
    /// transaction. Returns the instance, or `None` if it isn't awaiting the import (it was
    /// edited, or imported, since the caller looked): nothing changes then.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] if `settings` isn't an object, [`Error::NoSuchInstance`] if
    /// there is no live instance with the id. Nothing changes.
    pub async fn instance_import_complete(
        &self,
        id: InstanceId,
        settings: &Value,
        now: Timestamp,
    ) -> Result<Option<Instance>> {
        let settings = settings_text(settings)?;
        self.write(move |conn| {
            let current = require(conn, id)?;
            if !is_awaiting(conn, id)? {
                return Ok(None);
            }
            let stamp = next_stamp(now, current.updated_at)?;
            conn.prepare_cached(
                "UPDATE instances SET settings = ?2, updated_at = ?3 WHERE id = ?1",
            )?
            .execute(params![id, settings, stamp])?;
            clear_awaiting(conn, id)?;
            require(conn, id).map(Some)
        })
        .await
    }

    /// Whether the tables of `doozers.toml` were imported as instances of `kind`.
    pub async fn instances_imported(&self, kind: Kind) -> Result<bool> {
        self.read(move |conn| {
            Ok(conn
                .prepare_cached("SELECT count(*) FROM instances_imported WHERE kind = ?1")?
                .query_row([kind.as_str()], |row| row.get::<_, i64>(0))?
                == 1)
        })
        .await
    }

    /// The one-time import of the `[<kind>.<name>]` tables of `doozers.toml`: if no import of
    /// `kind` has run, records that one did and makes every instance in `instances` that no
    /// managed instance has the name of (ignoring case) an instance of its plugin, stamped `now`.
    /// The marker and the rows are one transaction. Returns how many instances it stored, or
    /// `None` when the import had run before, whatever it was given.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] if a name or plugin is empty or settings aren't an object; then
    /// nothing is recorded.
    pub async fn instances_import(
        &self,
        kind: Kind,
        instances: Vec<NewInstance>,
        now: Timestamp,
    ) -> Result<Option<usize>> {
        self.instances_import_awaiting(kind, instances, Vec::new(), now)
            .await
    }

    /// [`instances_import`](Self::instances_import) with instances whose settings can't be
    /// imported yet: each of `awaiting` becomes an instance of its plugin too, with the settings
    /// it is given (none, for a table whose plugin couldn't be asked), and is marked as awaiting
    /// the import of its settings, which
    /// [`instance_import_complete`](Self::instance_import_complete) ends. The marks are in the
    /// same transaction as the marker and the rows.
    pub async fn instances_import_awaiting(
        &self,
        kind: Kind,
        instances: Vec<NewInstance>,
        awaiting: Vec<NewInstance>,
        now: Timestamp,
    ) -> Result<Option<usize>> {
        let rows = instances
            .into_iter()
            .map(|row| (row, false))
            .chain(awaiting.into_iter().map(|row| (row, true)))
            .map(|(row, waits)| Ok((row.name, row.plugin, settings_text(&row.settings)?, waits)))
            .collect::<Result<Vec<_>>>()?;
        self.write(move |conn| {
            let now = to_millis(now);
            let recorded = conn
                .prepare_cached(
                    "INSERT OR IGNORE INTO instances_imported (kind, at) VALUES (?1, ?2)",
                )?
                .execute(params![kind.as_str(), now])?;
            if recorded == 0 {
                return Ok(None);
            }
            let mut stored = 0;
            for (name, plugin, settings, waits) in &rows {
                let Some(id) = adopt(conn, kind, name, plugin, settings, now)? else {
                    continue;
                };
                stored += 1;
                if *waits {
                    conn.prepare_cached(
                        "INSERT OR IGNORE INTO instances_awaiting_import (instance_id) \
                         VALUES (?1)",
                    )?
                    .execute([id])?;
                }
            }
            Ok(Some(stored))
        })
        .await
    }

    /// Makes the stored toolset `name` (the `toolsets` table before toolsets were instances) the
    /// global instance `name` of the toolset kind, of `plugin` with `settings`, stamped `now`, and
    /// deletes the stored one, in one transaction: a toolset is never both, and never neither. A
    /// row that only names an instance called `name` is adopted, so the instance keeps its id.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchToolset`] if no stored toolset has the name;
    /// [`Error::InstanceExists`] if a managed instance of the kind has it, ignoring ASCII case;
    /// [`Error::InvalidRequest`] if `settings` isn't an object or `plugin` is empty. Nothing
    /// changes in any case.
    pub async fn toolset_import(
        &self,
        name: &str,
        plugin: &str,
        settings: &Value,
        now: Timestamp,
    ) -> Result<Instance> {
        let (name, plugin, settings) =
            (name.to_owned(), plugin.to_owned(), settings_text(settings)?);
        self.write(move |conn| {
            let deleted = conn
                .prepare_cached("DELETE FROM toolsets WHERE name = ?1")?
                .execute([&name])?;
            if deleted == 0 {
                return Err(Error::NoSuchToolset);
            }
            let id = adopt(
                conn,
                Kind::Toolset,
                &name,
                &plugin,
                &settings,
                to_millis(now),
            )?
            .ok_or(Error::InstanceExists)?;
            require(conn, id)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::UsageRecord;
    use crate::sessions::tests::{at, store};

    async fn usage(store: &Store, provider: &str) {
        store
            .record_usage(UsageRecord {
                at: at(2),
                provider: provider.into(),
                provider_instance: None,
                model: "m".into(),
                agent: doozers_types::AgentId::new("jeeves").unwrap(),
                user: None,
                session: None,
                usage: Default::default(),
                fallback: false,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_instance_is_created_with_its_plugin_and_settings() {
        let (_dir, store) = store().await;
        let settings = json!({"base_url": "http://localhost:11434/v1"});
        let created = store
            .instance_create(Kind::Provider, "Ollama", "openai", &settings, at(1))
            .await
            .unwrap();
        assert_eq!(
            (created.name.as_str(), created.plugin.as_str()),
            ("Ollama", "openai")
        );
        assert_eq!(created.settings, settings);
        assert_eq!((created.created_at, created.updated_at), (at(1), at(1)));
        assert_eq!((&created.owner, created.deleted_at), (&None, None));
        assert_eq!(
            store.managed_instances(Kind::Provider).await.unwrap(),
            std::slice::from_ref(&created)
        );
        assert_eq!(
            store.instance_by_id(created.id).await.unwrap(),
            Some(created.clone())
        );
        // The other kinds have none, and `instance` finds it by name in any case.
        assert!(
            store
                .managed_instances(Kind::Channel)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.instance(Kind::Provider, "ollama").await.unwrap(),
            Some(created)
        );
    }

    #[tokio::test]
    async fn a_name_is_unique_among_the_instances_of_a_kind_ignoring_case() {
        let (_dir, store) = store().await;
        let first = store
            .instance_create(Kind::Provider, "ollama", "openai", &json!({}), at(0))
            .await
            .unwrap();
        let err = store
            .instance_create(Kind::Provider, "OLLAMA", "openai", &json!({}), at(1))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InstanceExists), "{err:?}");
        // A channel of that name is another instance, with its own row.
        let channel = store
            .instance_create(Kind::Channel, "ollama", "irc", &json!({}), at(1))
            .await
            .unwrap();
        assert_ne!(channel.id, first.id);
        // A removed instance frees its name; the new one is a new row, with no settings left over
        // in the tombstone.
        assert!(
            store
                .remove_instance(Kind::Provider, "ollama", at(2))
                .await
                .unwrap()
        );
        let tombstone = store
            .instances()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == first.id)
            .unwrap();
        assert_eq!(tombstone.deleted_at, Some(at(2)));
        assert_eq!(tombstone.plugin, "openai");
        assert_eq!(tombstone.settings, json!({}));
        let again = store
            .instance_create(Kind::Provider, "ollama", "anthropic", &json!({}), at(3))
            .await
            .unwrap();
        assert_ne!(again.id, first.id);
        assert_eq!(store.instance_by_id(first.id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn creating_an_instance_adopts_the_history_of_its_name() {
        let (_dir, store) = store().await;
        usage(&store, "Ollama").await;
        let named = store
            .instance(Kind::Provider, "ollama")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(named.plugin, "");
        assert!(
            store
                .managed_instances(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );
        let created = store
            .instance_create(Kind::Provider, "ollama", "openai", &json!({"a": 1}), at(5))
            .await
            .unwrap();
        // The same row, so the usage it has stays with it, under the name as given now.
        assert_eq!(created.id, named.id);
        assert_eq!(created.name, "ollama");
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["ollama"].usage,
            1
        );
    }

    #[tokio::test]
    async fn an_adopted_row_can_be_given_back_as_it_was() {
        let (_dir, store) = store().await;
        usage(&store, "Ollama").await;
        let before = store
            .instance(Kind::Provider, "ollama")
            .await
            .unwrap()
            .unwrap();
        store
            .instance_create(Kind::Provider, "ollama", "openai", &json!({"a": 1}), at(5))
            .await
            .unwrap();

        store.instance_unmanage(&before).await.unwrap();

        assert_eq!(
            store.instance(Kind::Provider, "ollama").await.unwrap(),
            Some(before)
        );
        assert!(
            store
                .managed_instances(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["Ollama"].usage,
            1
        );
    }

    #[tokio::test]
    async fn only_an_object_is_settings_and_a_plugin_is_needed() {
        let (_dir, store) = store().await;
        for (name, plugin, settings) in [
            ("", "openai", json!({})),
            ("x", "", json!({})),
            ("x", "openai", json!([])),
            ("x", "openai", json!("text")),
        ] {
            let err = store
                .instance_create(Kind::Provider, name, plugin, &settings, at(0))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        }
        assert!(store.instances().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_update_names_the_version_it_is_based_on() {
        let (_dir, store) = store().await;
        let first = store
            .instance_create(Kind::Provider, "a", "openai", &json!({"n": 1}), at(1))
            .await
            .unwrap();
        let second = store
            .instance_update(first.id, &json!({"n": 2}), Some(first.updated_at), at(2))
            .await
            .unwrap();
        assert_eq!(second.settings, json!({"n": 2}));
        assert_eq!((second.created_at, second.updated_at), (at(1), at(2)));
        // The form of the first version is stale now, and nothing changed.
        let err = store
            .instance_update(first.id, &json!({"n": 3}), Some(first.updated_at), at(3))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::StaleInstance), "{err:?}");
        assert_eq!(
            store.instance_by_id(first.id).await.unwrap(),
            Some(second.clone())
        );
        // Without a version it always applies, and the stamp moves on even if the clock stepped
        // back.
        let third = store
            .instance_update(first.id, &json!({"n": 4}), None, at(0))
            .await
            .unwrap();
        assert!(third.updated_at > second.updated_at);
        // No such instance.
        let err = store
            .instance_update(InstanceId::new(9999), &json!({}), None, at(4))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NoSuchInstance), "{err:?}");
        let err = store
            .instance_update(first.id, &json!(3), None, at(4))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_rename_keeps_the_settings_and_moves_the_stamp_on() {
        let (_dir, store) = store().await;
        let a = store
            .instance_create(Kind::Provider, "a", "openai", &json!({"n": 1}), at(1))
            .await
            .unwrap();
        store
            .rename_instance(Kind::Provider, "a", "b", at(5), |_| Ok(()))
            .await
            .unwrap();
        let renamed = store.instance_by_id(a.id).await.unwrap().unwrap();
        assert_eq!(renamed.name, "b");
        assert_eq!(renamed.settings, json!({"n": 1}));
        assert_eq!((renamed.created_at, renamed.updated_at), (at(1), at(5)));
        // A managed instance is never replaced by a rename, even one with no data.
        store
            .instance_create(Kind::Provider, "c", "openai", &json!({}), at(6))
            .await
            .unwrap();
        let err = store
            .rename_instance(Kind::Provider, "b", "c", at(7), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InstanceExists), "{err:?}");
        assert_eq!(store.instance_by_id(a.id).await.unwrap(), Some(renamed));
    }

    #[tokio::test]
    async fn a_row_is_restored_as_it_was() {
        let (_dir, store) = store().await;
        let before = store
            .instance_create(Kind::Provider, "a", "openai", &json!({"n": 1}), at(1))
            .await
            .unwrap();
        store
            .rename_instance(Kind::Provider, "a", "b", at(2), |_| Ok(()))
            .await
            .unwrap();
        store
            .instance_update(before.id, &json!({"n": 2}), None, at(3))
            .await
            .unwrap();
        store.instance_restore(&before).await.unwrap();
        assert_eq!(
            store.instance_by_id(before.id).await.unwrap(),
            Some(before.clone())
        );
        // Not onto the name of another instance, and not for one that is gone.
        let other = store
            .instance_create(Kind::Provider, "z", "openai", &json!({}), at(4))
            .await
            .unwrap();
        let mut taken = before.clone();
        taken.name = "Z".into();
        let err = store.instance_restore(&taken).await.unwrap_err();
        assert!(matches!(err, Error::InstanceExists), "{err:?}");
        store
            .remove_instance(Kind::Provider, "z", at(5))
            .await
            .unwrap();
        let err = store.instance_restore(&other).await.unwrap_err();
        assert!(matches!(err, Error::NoSuchInstance), "{err:?}");
    }

    #[tokio::test]
    async fn the_import_runs_once_per_kind() {
        let (_dir, store) = store().await;
        let row = |name: &str, plugin: &str, settings: Value| NewInstance {
            name: name.to_owned(),
            plugin: plugin.to_owned(),
            settings,
        };
        assert!(!store.instances_imported(Kind::Provider).await.unwrap());
        // A name only a row without a plugin has (here, with usage) is adopted; one a managed
        // instance has is left as it is.
        usage(&store, "ollama").await;
        store
            .instance_create(
                Kind::Provider,
                "keep",
                "openai",
                &json!({"mine": true}),
                at(0),
            )
            .await
            .unwrap();
        let stored = store
            .instances_import(
                Kind::Provider,
                vec![
                    row("ollama", "openai", json!({"base_url": "http://x/v1"})),
                    row("anthropic", "anthropic", json!({})),
                    row("KEEP", "openai", json!({"mine": false})),
                ],
                at(9),
            )
            .await
            .unwrap();
        assert_eq!(stored, Some(2));
        assert!(store.instances_imported(Kind::Provider).await.unwrap());
        assert!(!store.instances_imported(Kind::Channel).await.unwrap());
        let managed: Vec<_> = store
            .managed_instances(Kind::Provider)
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.name, row.plugin, row.settings, row.created_at))
            .collect();
        assert_eq!(
            managed,
            [
                ("anthropic".into(), "anthropic".into(), json!({}), at(9)),
                ("keep".into(), "openai".into(), json!({"mine": true}), at(0)),
                (
                    "ollama".into(),
                    "openai".into(),
                    json!({"base_url": "http://x/v1"}),
                    at(9)
                ),
            ]
        );
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["ollama"].usage,
            1
        );
        // Never again, whatever it is given.
        let again = store
            .instances_import(
                Kind::Provider,
                vec![row("late", "openai", json!({}))],
                at(10),
            )
            .await
            .unwrap();
        assert_eq!(again, None);
        assert_eq!(
            store.managed_instances(Kind::Provider).await.unwrap().len(),
            3
        );
    }

    #[tokio::test]
    async fn a_bad_row_records_nothing_of_the_import() {
        let (_dir, store) = store().await;
        let err = store
            .instances_import(
                Kind::Provider,
                vec![NewInstance {
                    name: "x".into(),
                    plugin: "openai".into(),
                    settings: json!(1),
                }],
                at(0),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert!(!store.instances_imported(Kind::Provider).await.unwrap());
    }

    #[tokio::test]
    async fn a_stored_toolset_becomes_an_instance_in_one_transaction() {
        let (_dir, store) = store().await;
        store
            .toolset_insert("Files", r#"{"url":"https://x"}"#, at(0))
            .await
            .unwrap();
        store
            .toolset_insert("taken", r#"{"url":"https://y"}"#, at(0))
            .await
            .unwrap();
        // History that names the instance is adopted, so the id stays.
        let named = store.ensure_instance(Kind::Toolset, "Files").await.unwrap();

        let imported = store
            .toolset_import("files", "mcp", &json!({"url": "https://x"}), at(5))
            .await
            .unwrap();
        assert_eq!(imported.id, named.id);
        assert_eq!(imported.plugin, "mcp");
        assert_eq!(imported.settings, json!({"url": "https://x"}));
        assert_eq!(imported.owner, None);
        let left: Vec<_> = store
            .toolsets()
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.name)
            .collect();
        assert_eq!(left, ["taken"]);

        // A name a managed instance has, or no stored toolset has, changes nothing.
        store
            .instance_create(Kind::Toolset, "Taken", "files", &json!({}), at(6))
            .await
            .unwrap();
        let err = store
            .toolset_import("taken", "mcp", &json!({}), at(7))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InstanceExists), "{err:?}");
        assert_eq!(store.toolsets().await.unwrap().len(), 1);
        let err = store
            .toolset_import("ghost", "mcp", &json!({}), at(7))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NoSuchToolset), "{err:?}");
        let err = store
            .toolset_import("taken", "mcp", &json!(1), at(7))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
        assert_eq!(store.toolsets().await.unwrap().len(), 1);
    }

    fn new_row(name: &str, plugin: &str, settings: Value) -> NewInstance {
        NewInstance {
            name: name.into(),
            plugin: plugin.into(),
            settings,
        }
    }

    #[tokio::test]

    async fn an_instance_awaiting_its_import_gets_its_settings_once() {
        let (_dir, store) = store().await;
        let ready = new_row("irc", "irc", json!({"server": "x"}));
        let waits = new_row("slack", "slack", json!({}));
        let stored = store
            .instances_import_awaiting(Kind::Channel, vec![ready], vec![waits], at(1))
            .await
            .unwrap();
        assert_eq!(stored, Some(2));
        let irc = store.instance(Kind::Channel, "irc").await.unwrap().unwrap();
        let slack = store
            .instance(Kind::Channel, "slack")
            .await
            .unwrap()
            .unwrap();
        assert!(!store.instance_awaiting_import(irc.id).await.unwrap());
        assert!(store.instance_awaiting_import(slack.id).await.unwrap());
        assert_eq!(slack.plugin, "slack");
        assert_eq!(slack.settings, json!({}));

        let done = store
            .instance_import_complete(slack.id, &json!({"team": "t"}), at(5))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.settings, json!({"team": "t"}));
        assert_eq!(done.updated_at, at(5));
        assert!(!store.instance_awaiting_import(slack.id).await.unwrap());
        // A second completion changes nothing, and neither does one for an instance that never
        // waited.
        assert_eq!(
            store
                .instance_import_complete(slack.id, &json!({"team": "other"}), at(6))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .instance_by_id(slack.id)
                .await
                .unwrap()
                .unwrap()
                .settings,
            json!({"team": "t"})
        );
        assert_eq!(
            store
                .instance_import_complete(irc.id, &json!({}), at(6))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_edit_ends_the_wait_for_the_import() {
        let (_dir, store) = store().await;
        store
            .instances_import_awaiting(
                Kind::Channel,
                Vec::new(),
                vec![new_row("slack", "slack", json!({}))],
                at(1),
            )
            .await
            .unwrap();
        let slack = store
            .instance(Kind::Channel, "slack")
            .await
            .unwrap()
            .unwrap();
        store
            .instance_update(slack.id, &json!({"team": "mine"}), None, at(2))
            .await
            .unwrap();
        assert!(!store.instance_awaiting_import(slack.id).await.unwrap());
        assert_eq!(
            store
                .instance_import_complete(slack.id, &json!({"team": "table"}), at(3))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .instance_by_id(slack.id)
                .await
                .unwrap()
                .unwrap()
                .settings,
            json!({"team": "mine"})
        );
    }

    fn user(name: &str) -> UserId {
        UserId::new(name).unwrap()
    }

    #[tokio::test]
    async fn a_name_is_unique_per_owner_and_never_checked_against_the_global_ones() {
        let (_dir, store) = store().await;
        let global = store
            .instance_create(Kind::Provider, "ollama", "openai", &json!({}), at(0))
            .await
            .unwrap();
        let alice = store
            .instance_create_owned(
                Kind::Provider,
                &user("alice"),
                "Ollama",
                "openai",
                &json!({"base_url": "http://a"}),
                at(1),
            )
            .await
            .unwrap();
        let bob = store
            .instance_create_owned(
                Kind::Provider,
                &user("bob"),
                "ollama",
                "openai",
                &json!({}),
                at(2),
            )
            .await
            .unwrap();
        assert_eq!(alice.owner, Some(user("alice")));
        assert_eq!((alice.created_at, alice.updated_at), (at(1), at(1)));
        assert_eq!(
            [global.id, alice.id, bob.id]
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
        // The same owner can't have it twice, ignoring case.
        let err = store
            .instance_create_owned(
                Kind::Provider,
                &user("alice"),
                "OLLAMA",
                "openai",
                &json!({}),
                at(3),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InstanceExists), "{err:?}");
        // By name, the store finds the global instance only; an owner's is found by the manager.
        assert_eq!(
            store
                .instance(Kind::Provider, "ollama")
                .await
                .unwrap()
                .unwrap()
                .id,
            global.id
        );
        // `managed_instances` has every one of them.
        assert_eq!(
            store.managed_instances(Kind::Provider).await.unwrap().len(),
            3
        );
        // Removing the global one leaves the users' alone, and the other way round.
        assert!(
            store
                .remove_instance(Kind::Provider, "ollama", at(4))
                .await
                .unwrap()
        );
        assert!(
            !store
                .remove_instance(Kind::Provider, "ollama", at(4))
                .await
                .unwrap()
        );
        assert!(
            store
                .remove_owned_instance(Kind::Provider, &user("alice"), "ollama", at(5))
                .await
                .unwrap()
        );
        let live: Vec<_> = store
            .managed_instances(Kind::Provider)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(live, [bob.id]);
        // A removed name is free again for its owner.
        store
            .instance_create_owned(
                Kind::Provider,
                &user("alice"),
                "ollama",
                "openai",
                &json!({}),
                at(6),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_owners_instance_is_renamed_by_its_id() {
        let (_dir, store) = store().await;
        let one = store
            .instance_create_owned(
                Kind::Provider,
                &user("alice"),
                "one",
                "openai",
                &json!({}),
                at(1),
            )
            .await
            .unwrap();
        store
            .instance_create_owned(
                Kind::Provider,
                &user("alice"),
                "two",
                "openai",
                &json!({}),
                at(1),
            )
            .await
            .unwrap();
        store
            .instance_create(Kind::Provider, "three", "openai", &json!({}), at(1))
            .await
            .unwrap();
        let err = store
            .instance_rename_owned(one.id, "TWO", at(2))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InstanceExists), "{err:?}");
        // A global instance's name is no obstacle.
        let renamed = store
            .instance_rename_owned(one.id, "three", at(2))
            .await
            .unwrap();
        assert_eq!(renamed.name, "three");
        assert!(renamed.updated_at > one.updated_at);
        let global = store.instance(Kind::Provider, "three").await.unwrap();
        assert_ne!(global.unwrap().id, one.id);
    }

    #[tokio::test]
    async fn usage_names_the_instance_it_went_to_and_labels_a_users_with_my() {
        let (_dir, store) = store().await;
        let alice = user("alice");
        let owned = store
            .instance_create_owned(
                Kind::Provider,
                &alice,
                "ollama",
                "openai",
                &json!({}),
                at(1),
            )
            .await
            .unwrap();
        usage(&store, "ollama").await;
        let mut mine = UsageRecord {
            at: at(2),
            provider: "ollama".into(),
            provider_instance: Some(owned.id),
            model: "m".into(),
            agent: doozers_types::AgentId::new("jeeves").unwrap(),
            user: None,
            session: None,
            usage: Default::default(),
            fallback: false,
        };
        store.record_usage(mine.clone()).await.unwrap();
        store.record_usage(mine.clone()).await.unwrap();
        let rows = store.usage_by_model(None, None).await.unwrap();
        let by_provider: Vec<_> = rows
            .iter()
            .map(|row| (row.provider.as_str(), row.requests))
            .collect();
        assert_eq!(by_provider, [("my:ollama", 2), ("ollama", 1)]);
        // The global instance the first call named is a row of its own.
        let globals = store.instances().await.unwrap();
        assert_eq!(
            globals
                .iter()
                .filter(|row| row.name == "ollama" && row.owner.is_none())
                .count(),
            1
        );
        // The row follows the instance when it is renamed.
        store
            .instance_rename_owned(owned.id, "llama", at(3))
            .await
            .unwrap();
        store.record_usage(mine.clone()).await.unwrap();
        let rows = store.usage_by_model(None, None).await.unwrap();
        let by_provider: Vec<_> = rows
            .iter()
            .map(|row| (row.provider.as_str(), row.requests))
            .collect();
        assert_eq!(by_provider, [("my:llama", 3), ("ollama", 1)]);
        // An id that isn't a provider instance has nothing to record against.
        let channel = store
            .instance_create(Kind::Channel, "chat", "irc", &json!({}), at(4))
            .await
            .unwrap();
        mine.provider_instance = Some(channel.id);
        assert!(matches!(
            store.record_usage(mine).await.unwrap_err(),
            Error::NoSuchInstance
        ));
    }

    #[tokio::test]
    async fn forgetting_a_user_leaves_their_history_with_no_owner() {
        let (_dir, store) = store().await;
        let alice = user("alice");
        let kept = store
            .instance_create_owned(Kind::Provider, &alice, "old", "openai", &json!({}), at(1))
            .await
            .unwrap();
        store
            .remove_owned_instance(Kind::Provider, &alice, "old", at(2))
            .await
            .unwrap();
        let live = store
            .instance_create_owned(
                Kind::Provider,
                &alice,
                "ollama",
                "openai",
                &json!({"base_url": "http://a"}),
                at(3),
            )
            .await
            .unwrap();
        let bob = store
            .instance_create_owned(
                Kind::Provider,
                &user("bob"),
                "ollama",
                "openai",
                &json!({}),
                at(3),
            )
            .await
            .unwrap();
        // An instance of another kind stays theirs, for that kind's own step to find.
        let channel = store
            .instance_create_owned(Kind::Channel, &alice, "chat", "irc", &json!({}), at(3))
            .await
            .unwrap();
        let forget = |kind| store.instances_forget_user(&alice, kind, at(4));
        assert_eq!(forget(Kind::Provider).await.unwrap(), 1);
        let rows = store.instances().await.unwrap();
        let theirs = rows.iter().find(|row| row.id == channel.id).unwrap();
        assert_eq!(theirs.owner, Some(alice.clone()));
        assert_eq!(theirs.deleted_at, None);
        assert_eq!(forget(Kind::Channel).await.unwrap(), 1);
        let rows = store.instances().await.unwrap();
        let row = |id| rows.iter().find(|row| row.id == id).unwrap();
        for id in [kept.id, live.id] {
            assert_eq!(row(id).owner, None);
            assert!(row(id).deleted_at.is_some());
            assert_eq!(row(id).settings, json!({}));
        }
        assert_eq!(row(live.id).name, "my:ollama");
        assert_eq!(row(kept.id).name, "my:old");
        // Bob's is untouched, and so is the name `ollama` for anyone else.
        assert_eq!(row(bob.id).owner, Some(user("bob")));
        assert_eq!(row(bob.id).deleted_at, None);
        assert!(
            store
                .instance_create(Kind::Provider, "ollama", "openai", &json!({}), at(5))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_restore_checks_the_owners_names() {
        let (_dir, store) = store().await;
        let alice = user("alice");
        let one = store
            .instance_create_owned(Kind::Provider, &alice, "one", "openai", &json!({}), at(1))
            .await
            .unwrap();
        let two = store
            .instance_create_owned(Kind::Provider, &alice, "two", "openai", &json!({}), at(1))
            .await
            .unwrap();
        let mut taken = one.clone();
        taken.name = "two".into();
        assert!(matches!(
            store.instance_restore(&taken).await.unwrap_err(),
            Error::InstanceExists
        ));
        let mut free = two.clone();
        free.name = "three".into();
        store.instance_restore(&free).await.unwrap();
    }
}

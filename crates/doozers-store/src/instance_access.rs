//! Who may use a global instance in their own agents (PLAN 6.10): [`Access`], kept with the
//! instance's row.
//!
//! A global provider is used by every global agent, whoever talks to it. Its access is only about
//! a user's own agents: [`Access::Everyone`], the default, or [`Access::Users`], a list. The store
//! only keeps it. The core enforces it where a user agent's model is resolved.
//!
//! Only a live global instance has an access. Removing one forgets it, and removing a user takes
//! them out of every list ([`Store::instance_access_forget_user`]).

use std::collections::{BTreeMap, BTreeSet};

use doozers_types::{Kind, Timestamp, UserId};
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::instance_settings::{adopt, require, settings_text};
use crate::instances::{Instance, InstanceId};
use crate::time::to_millis;
use crate::{Error, Result, Store, parse_id, query_all, query_opt};

/// Who may use a global instance in their own agents.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Access {
    /// Every user. What an instance has until an admin lists users.
    #[default]
    Everyone,
    /// Only these users. An empty list is no user at all.
    Users(BTreeSet<UserId>),
}

impl Access {
    /// Whether `user`'s own agents may use the instance.
    pub fn allows(&self, user: &UserId) -> bool {
        match self {
            Self::Everyone => true,
            Self::Users(users) => users.contains(user),
        }
    }

    /// Whether the instance is open to every user.
    pub fn is_everyone(&self) -> bool {
        matches!(self, Self::Everyone)
    }
}

/// The access of the live global instance `id`.
fn read_access(conn: &Connection, id: InstanceId) -> Result<Access> {
    let mut stmt = conn.prepare_cached(
        "SELECT access_listed FROM instances
         WHERE id = ?1 AND owner IS NULL AND deleted_at IS NULL",
    )?;
    let listed = query_opt(&mut stmt, [id], |row| Ok(row.get::<_, i64>(0)? == 1))?
        .ok_or(Error::NoSuchInstance)?;
    if !listed {
        return Ok(Access::Everyone);
    }
    let mut stmt =
        conn.prepare_cached("SELECT user_id FROM instance_access WHERE instance_id = ?1")?;
    let users = query_all(&mut stmt, [id], |row| parse_id(row.get(0)?, UserId::new))?;
    Ok(Access::Users(users.into_iter().collect()))
}

/// The live global instances whose list names `user`, by id.
fn lists_with(conn: &Connection, user: &str) -> Result<Vec<InstanceId>> {
    let mut stmt = conn.prepare_cached(
        "SELECT instances.id FROM instance_access
         JOIN instances ON instances.id = instance_access.instance_id
         WHERE instance_access.user_id = ?1 AND instances.deleted_at IS NULL
         ORDER BY instances.id",
    )?;
    query_all(&mut stmt, [user], |row| Ok(row.get(0)?))
}

/// Forgets the access of `id`: the next one is [`Access::Everyone`].
pub(crate) fn clear_access(conn: &Connection, id: InstanceId) -> Result<()> {
    conn.prepare_cached("DELETE FROM instance_access WHERE instance_id = ?1")?
        .execute([id])?;
    conn.prepare_cached("UPDATE instances SET access_listed = 0 WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

/// Sets the access of the live global instance `id`; the listed users replace the earlier list.
fn write_access(conn: &Connection, id: InstanceId, access: &Access) -> Result<()> {
    read_access(conn, id)?;
    clear_access(conn, id)?;
    if let Access::Users(users) = access {
        conn.prepare_cached("UPDATE instances SET access_listed = 1 WHERE id = ?1")?
            .execute([id])?;
        let mut insert = conn
            .prepare_cached("INSERT INTO instance_access (instance_id, user_id) VALUES (?1, ?2)")?;
        for user in users {
            insert.execute(params![id, user.as_str()])?;
        }
    }
    Ok(())
}

impl Store {
    /// The access of the live global instance `id`.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if no live global instance has the id.
    pub async fn instance_access(&self, id: InstanceId) -> Result<Access> {
        self.read(move |conn| read_access(conn, id)).await
    }

    /// The access of every live global instance of `kind` that isn't open to everyone, by id. An
    /// instance that isn't in the map is [`Access::Everyone`]. One snapshot.
    pub async fn instance_accesses(&self, kind: Kind) -> Result<BTreeMap<InstanceId, Access>> {
        self.read(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id FROM instances
                 WHERE kind = ?1 AND owner IS NULL AND deleted_at IS NULL AND access_listed = 1",
            )?;
            let ids: Vec<InstanceId> =
                query_all(&mut stmt, [kind.as_str()], |row| Ok(row.get(0)?))?;
            ids.into_iter()
                .map(|id| Ok((id, read_access(conn, id)?)))
                .collect()
        })
        .await
    }

    /// Sets who may use the live global instance `id` in their own agents. The listed users
    /// replace the earlier list.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if no live global instance has the id. Nothing changes.
    pub async fn instance_access_set(&self, id: InstanceId, access: &Access) -> Result<()> {
        let access = access.clone();
        self.write(move |conn| write_access(conn, id, &access))
            .await
    }

    /// [`instance_create`](Self::instance_create) for a global instance that starts out with
    /// `access`, written in the same transaction as the row: the instance is never seen with
    /// another.
    ///
    /// # Errors
    ///
    /// As [`instance_create`](Self::instance_create). Nothing changes.
    pub async fn instance_create_with_access(
        &self,
        kind: Kind,
        name: &str,
        plugin: &str,
        settings: &Value,
        access: &Access,
        now: Timestamp,
    ) -> Result<Instance> {
        let (name, plugin, settings, access) = (
            name.to_owned(),
            plugin.to_owned(),
            settings_text(settings)?,
            access.clone(),
        );
        self.write(move |conn| {
            let id = adopt(conn, kind, &name, &plugin, &settings, to_millis(now))?
                .ok_or(Error::InstanceExists)?;
            write_access(conn, id, &access)?;
            require(conn, id)
        })
        .await
    }

    /// The live global instances whose list names `user`, by id: what removing the user prunes.
    pub async fn instance_access_of(&self, user: &UserId) -> Result<Vec<InstanceId>> {
        let user = user.to_string();
        self.read(move |conn| lists_with(conn, &user)).await
    }

    /// Takes `user` out of every access list. An instance whose list this empties stays listed,
    /// so it is open to no user's agents, which is what its admin chose for everyone not on it.
    /// Returns the live instances whose list had the user. Doing it again returns none.
    pub async fn instance_access_forget_user(&self, user: &UserId) -> Result<Vec<InstanceId>> {
        let user = user.to_string();
        self.write(move |conn| {
            let lists = lists_with(conn, &user)?;
            conn.prepare_cached("DELETE FROM instance_access WHERE user_id = ?1")?
                .execute([&user])?;
            Ok(lists)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::sessions::tests::{at, store};

    fn user(id: &str) -> UserId {
        UserId::new(id).unwrap()
    }

    fn users(ids: &[&str]) -> Access {
        Access::Users(ids.iter().map(|id| user(id)).collect())
    }

    async fn provider(store: &Store, name: &str) -> InstanceId {
        store
            .instance_create(Kind::Provider, name, "openai", &json!({}), at(1))
            .await
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn an_instance_is_open_to_everyone_until_users_are_listed() {
        let (_dir, store) = store().await;
        let id = provider(&store, "cloud").await;
        assert_eq!(store.instance_access(id).await.unwrap(), Access::Everyone);
        assert!(
            store
                .instance_accesses(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );

        store
            .instance_access_set(id, &users(&["ann", "bob"]))
            .await
            .unwrap();
        let access = store.instance_access(id).await.unwrap();
        assert_eq!(access, users(&["ann", "bob"]));
        assert!(access.allows(&user("ann")) && !access.allows(&user("cy")));
        assert_eq!(
            store.instance_accesses(Kind::Provider).await.unwrap(),
            BTreeMap::from([(id, users(&["ann", "bob"]))])
        );
        assert!(
            store
                .instance_accesses(Kind::Channel)
                .await
                .unwrap()
                .is_empty()
        );

        // The list is replaced, and an empty list is no one, which isn't everyone.
        store
            .instance_access_set(id, &users(&["cy"]))
            .await
            .unwrap();
        assert_eq!(store.instance_access(id).await.unwrap(), users(&["cy"]));
        store.instance_access_set(id, &users(&[])).await.unwrap();
        let none = store.instance_access(id).await.unwrap();
        assert_eq!(none, users(&[]));
        assert!(!none.allows(&user("ann")));
        store
            .instance_access_set(id, &Access::Everyone)
            .await
            .unwrap();
        assert_eq!(store.instance_access(id).await.unwrap(), Access::Everyone);
        assert!(
            store
                .instance_accesses(Kind::Provider)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn only_a_live_global_instance_has_an_access() {
        let (_dir, store) = store().await;
        let global = provider(&store, "cloud").await;
        let owned = store
            .instance_create_owned(
                Kind::Provider,
                &user("ann"),
                "mine",
                "openai",
                &json!({}),
                at(1),
            )
            .await
            .unwrap()
            .id;
        for id in [owned, InstanceId::new(9999)] {
            assert!(matches!(
                store.instance_access(id).await,
                Err(Error::NoSuchInstance)
            ));
            assert!(matches!(
                store.instance_access_set(id, &Access::Everyone).await,
                Err(Error::NoSuchInstance)
            ));
        }

        // Removing the instance forgets its list: a new instance of the name starts open.
        store
            .instance_access_set(global, &users(&["ann"]))
            .await
            .unwrap();
        store
            .remove_instance(Kind::Provider, "cloud", at(2))
            .await
            .unwrap();
        assert!(matches!(
            store.instance_access(global).await,
            Err(Error::NoSuchInstance)
        ));
        assert!(
            store
                .instance_access_of(&user("ann"))
                .await
                .unwrap()
                .is_empty()
        );
        let again = provider(&store, "cloud").await;
        assert_eq!(
            store.instance_access(again).await.unwrap(),
            Access::Everyone
        );
    }

    #[tokio::test]
    async fn forgetting_a_user_takes_them_out_of_every_list_and_says_which() {
        let (_dir, store) = store().await;
        let (a, b, c) = (
            provider(&store, "a").await,
            provider(&store, "b").await,
            provider(&store, "c").await,
        );
        store
            .instance_access_set(a, &users(&["ann", "bob"]))
            .await
            .unwrap();
        store
            .instance_access_set(b, &users(&["ann"]))
            .await
            .unwrap();
        store
            .instance_access_set(c, &users(&["bob"]))
            .await
            .unwrap();

        assert_eq!(
            store.instance_access_of(&user("ann")).await.unwrap(),
            [a, b]
        );
        assert_eq!(
            store
                .instance_access_forget_user(&user("ann"))
                .await
                .unwrap(),
            [a, b]
        );
        assert_eq!(store.instance_access(a).await.unwrap(), users(&["bob"]));
        // A list the user was alone on is now empty, and still a list.
        assert_eq!(store.instance_access(b).await.unwrap(), users(&[]));
        assert_eq!(store.instance_access(c).await.unwrap(), users(&["bob"]));
        // Again, it finds nothing to do.
        assert!(
            store
                .instance_access_forget_user(&user("ann"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_instance_can_be_created_with_its_access() {
        let (_dir, store) = store().await;
        let made = store
            .instance_create_with_access(
                Kind::Provider,
                "cloud",
                "openai",
                &json!({"n": 1}),
                &users(&["ann"]),
                at(1),
            )
            .await
            .unwrap();
        assert_eq!(made.settings, json!({"n": 1}));
        assert_eq!(
            store.instance_access(made.id).await.unwrap(),
            users(&["ann"])
        );

        // A name a managed instance has is refused, and the instance it names keeps its list.
        let error = store
            .instance_create_with_access(
                Kind::Provider,
                "CLOUD",
                "openai",
                &json!({}),
                &Access::Everyone,
                at(2),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::InstanceExists), "{error:?}");
        assert_eq!(
            store.instance_access(made.id).await.unwrap(),
            users(&["ann"])
        );

        // The row that only names an instance is adopted with the list, and a list of no one is
        // not the list of everyone.
        store
            .record_usage(crate::UsageRecord {
                at: at(3),
                provider: "named".into(),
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
        let placeholder = store
            .instance(Kind::Provider, "named")
            .await
            .unwrap()
            .unwrap();
        let adopted = store
            .instance_create_with_access(
                Kind::Provider,
                "named",
                "openai",
                &json!({}),
                &users(&[]),
                at(4),
            )
            .await
            .unwrap();
        assert_eq!(store.instance_access(adopted.id).await.unwrap(), users(&[]));

        // Giving the row back as it was forgets the list, so the next instance of the name
        // starts open.
        store.instance_unmanage(&placeholder).await.unwrap();
        assert_eq!(
            store.instance_access(placeholder.id).await.unwrap(),
            Access::Everyone
        );
    }
}

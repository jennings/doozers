//! An admin's disable of an instance a user owns, kept with the instance's row (`admin_disabled`).
//!
//! The flag says the instance mustn't run until an admin enables it again. The store only keeps
//! it. The core's instance manager reads it when it starts the instance, so the instance's owner
//! can't start it by restarting or editing it.
//!
//! Only a live instance that a user owns has the flag. Removing the instance, or the user, clears
//! it.

use rusqlite::{Connection, params};

use crate::instance_settings::require;
use crate::instances::InstanceId;
use crate::{Error, Result, Store};

/// Whether the live instance `id` is disabled by an admin.
fn read_flag(conn: &Connection, id: InstanceId) -> Result<bool> {
    require(conn, id)?;
    Ok(conn
        .prepare_cached("SELECT admin_disabled FROM instances WHERE id = ?1")?
        .query_row([id], |row| row.get::<_, i64>(0))?
        == 1)
}

impl Store {
    /// Whether an admin disabled the live instance `id`.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if there is no live instance with the id.
    pub async fn instance_admin_disabled(&self, id: InstanceId) -> Result<bool> {
        self.read(move |conn| read_flag(conn, id)).await
    }

    /// Sets whether an admin disabled the live instance `id`, which a user owns. Doing the same
    /// again changes nothing.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchInstance`] if there is no live instance with the id;
    /// [`Error::InvalidRequest`] if it is a global instance, which an admin removes instead.
    /// Nothing changes in either case.
    pub async fn instance_admin_disabled_set(&self, id: InstanceId, disabled: bool) -> Result<()> {
        self.write(move |conn| {
            if require(conn, id)?.owner.is_none() {
                return Err(Error::invalid(
                    "only an instance a user owns is disabled by an admin",
                ));
            }
            conn.prepare_cached("UPDATE instances SET admin_disabled = ?2 WHERE id = ?1")?
                .execute(params![id, i64::from(disabled)])?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use doozers_types::{Kind, UserId};
    use serde_json::json;

    use super::*;
    use crate::sessions::tests::{at, store};

    fn user(id: &str) -> UserId {
        UserId::new(id).unwrap()
    }

    async fn owned(store: &Store, owner: &str, name: &str) -> InstanceId {
        store
            .instance_create_owned(
                Kind::Provider,
                &user(owner),
                name,
                "openai",
                &json!({}),
                at(1),
            )
            .await
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn an_instance_is_enabled_until_an_admin_disables_it() {
        let (_dir, store) = store().await;
        let id = owned(&store, "ann", "mine").await;
        let other = owned(&store, "bob", "mine").await;
        assert!(!store.instance_admin_disabled(id).await.unwrap());

        store.instance_admin_disabled_set(id, true).await.unwrap();
        store.instance_admin_disabled_set(id, true).await.unwrap();
        assert!(store.instance_admin_disabled(id).await.unwrap());
        assert!(!store.instance_admin_disabled(other).await.unwrap());

        store.instance_admin_disabled_set(id, false).await.unwrap();
        assert!(!store.instance_admin_disabled(id).await.unwrap());
    }

    #[tokio::test]
    async fn only_a_live_instance_a_user_owns_can_be_disabled() {
        let (_dir, store) = store().await;
        let global = store
            .instance_create(Kind::Provider, "cloud", "openai", &json!({}), at(1))
            .await
            .unwrap()
            .id;
        assert!(matches!(
            store.instance_admin_disabled_set(global, true).await,
            Err(Error::InvalidRequest(_))
        ));
        assert!(!store.instance_admin_disabled(global).await.unwrap());
        assert!(matches!(
            store
                .instance_admin_disabled_set(InstanceId::new(9999), true)
                .await,
            Err(Error::NoSuchInstance)
        ));
        assert!(matches!(
            store.instance_admin_disabled(InstanceId::new(9999)).await,
            Err(Error::NoSuchInstance)
        ));
    }

    #[tokio::test]
    async fn removing_an_instance_or_its_owner_clears_the_flag() {
        let (_dir, store) = store().await;
        let id = owned(&store, "ann", "mine").await;
        store.instance_admin_disabled_set(id, true).await.unwrap();
        store
            .remove_owned_instance(Kind::Provider, &user("ann"), "mine", at(2))
            .await
            .unwrap();
        assert!(matches!(
            store.instance_admin_disabled(id).await,
            Err(Error::NoSuchInstance)
        ));
        let flag = |id: InstanceId| {
            let store = store.clone();
            async move {
                store
                    .read(move |conn| {
                        Ok(conn.query_row(
                            "SELECT admin_disabled FROM instances WHERE id = ?1",
                            [id],
                            |row| row.get::<_, i64>(0),
                        )?)
                    })
                    .await
                    .unwrap()
            }
        };
        assert_eq!(flag(id).await, 0);

        let id = owned(&store, "bob", "mine").await;
        store.instance_admin_disabled_set(id, true).await.unwrap();
        store
            .instances_forget_user(&user("bob"), Kind::Provider, at(3))
            .await
            .unwrap();
        assert_eq!(flag(id).await, 0);
    }
}

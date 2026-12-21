//! The public operations on a manager's instances, for the two kinds of owner: the global
//! instances an admin manages ([`InstanceManager`]'s own methods) and the instances one user owns
//! ([`OwnedInstances`], from [`InstanceManager::owned_by`]). Both run the same code, under the
//! manager's one lock; a name is looked up among the instances of its owner only, so a user's
//! `ollama` and the global `ollama` are two instances.

use async_trait::async_trait;
use doozers_store::{Access, Instance};
use doozers_types::{Kind, Timestamp, UserId};
use tracing::info;

use super::{
    InstanceError, InstanceHost, InstanceManager, InstanceView, RenamePreview, Renamed, Settings,
};

/// The instances of one kind that users own, as forgetting a user needs them: which ones a user
/// has, and removing one. Every [`InstanceManager`] is one; the user's instances of each kind are
/// stopped and removed through the manager of the kind, whatever its host.
#[async_trait]
pub trait UserInstances: Send + Sync {
    /// The kind of instance.
    fn kind(&self) -> Kind;

    /// The names of the instances `owner` owns, whether or not they run, sorted.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] or [`InstanceError::Secrets`].
    async fn names_owned_by(&self, owner: &UserId) -> Result<Vec<String>, InstanceError>;

    /// Stops and removes the instance `name` of `owner`, as
    /// [`OwnedInstances::remove`] does.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::remove`].
    async fn remove_owned_by(&self, owner: &UserId, name: &str) -> Result<(), InstanceError>;
}

#[async_trait]
impl<H: InstanceHost> UserInstances for InstanceManager<H> {
    fn kind(&self) -> Kind {
        InstanceManager::kind(self)
    }

    async fn names_owned_by(&self, owner: &UserId) -> Result<Vec<String>, InstanceError> {
        let mut names: Vec<String> = self
            .owned_by(owner)
            .list()
            .await?
            .into_iter()
            .map(|view| view.name)
            .collect();
        names.sort();
        Ok(names)
    }

    async fn remove_owned_by(&self, owner: &UserId, name: &str) -> Result<(), InstanceError> {
        self.owned_by(owner).remove(name).await
    }
}

impl<H: InstanceHost> InstanceManager<H> {
    /// Every instance that users own, by owner and then name. What an admin's pages list.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] or [`InstanceError::Secrets`].
    pub async fn list_user_instances(&self) -> Result<Vec<InstanceView>, InstanceError> {
        let rows = self.store.managed_instances(self.kind()).await?;
        let mut views = Vec::new();
        for row in rows.iter().filter(|row| row.owner.is_some()) {
            views.push(self.view_of(row).await?);
        }
        views.sort_by_cached_key(|view| {
            (
                view.owner.as_ref().map(ToString::to_string),
                view.name.to_lowercase(),
            )
        });
        Ok(views)
    }

    /// Disables or enables the instance `name` of `owner`: see
    /// [`OwnedInstances::set_admin_disabled`].
    pub(super) async fn set_admin_disabled_in(
        &self,
        owner: &UserId,
        name: &str,
        disabled: bool,
    ) -> Result<InstanceView, InstanceError> {
        let _changing = self.changing.lock().await;
        let row = self.find(Some(owner), name).await?;
        self.store
            .instance_admin_disabled_set(row.id, disabled)
            .await?;
        // Starts the instance, or stops it and tells the host and the agents why.
        self.load(&row).await;
        info!(
            kind = %self.kind(), instance = %row.name, %owner, disabled,
            "an admin changed whether an instance runs"
        );
        self.view_of(&row).await
    }
}

/// The instances users own, as an admin's pages need them: every user's, and changing one on its
/// owner's behalf. Every [`InstanceManager`] is one, so a page of one kind of instance acts
/// through the manager of its kind, whatever its host.
#[async_trait]
pub trait AdminInstances: Send + Sync {
    /// The instance `name` of `owner`, as [`OwnedInstances::get`] finds it.
    ///
    /// # Errors
    ///
    /// As [`OwnedInstances::get`].
    async fn get_user_instance(
        &self,
        owner: &UserId,
        name: &str,
    ) -> Result<InstanceView, InstanceError>;

    /// Every instance of the kind that users own.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::list_user_instances`].
    async fn list_user_instances(&self) -> Result<Vec<InstanceView>, InstanceError>;

    /// Disables or enables the instance `name` of `owner`, as
    /// [`OwnedInstances::set_admin_disabled`] does.
    ///
    /// # Errors
    ///
    /// As [`OwnedInstances::set_admin_disabled`].
    async fn set_admin_disabled(
        &self,
        owner: &UserId,
        name: &str,
        disabled: bool,
    ) -> Result<InstanceView, InstanceError>;

    /// Stops and removes the instance `name` of `owner`, as the owner's own removal does.
    ///
    /// # Errors
    ///
    /// As [`OwnedInstances::remove`].
    async fn remove_user_instance(&self, owner: &UserId, name: &str) -> Result<(), InstanceError>;
}

#[async_trait]
impl<H: InstanceHost> AdminInstances for InstanceManager<H> {
    async fn get_user_instance(
        &self,
        owner: &UserId,
        name: &str,
    ) -> Result<InstanceView, InstanceError> {
        self.owned_by(owner).get(name).await
    }

    async fn list_user_instances(&self) -> Result<Vec<InstanceView>, InstanceError> {
        InstanceManager::list_user_instances(self).await
    }

    async fn set_admin_disabled(
        &self,
        owner: &UserId,
        name: &str,
        disabled: bool,
    ) -> Result<InstanceView, InstanceError> {
        self.owned_by(owner)
            .set_admin_disabled(name, disabled)
            .await
    }

    async fn remove_user_instance(&self, owner: &UserId, name: &str) -> Result<(), InstanceError> {
        self.owned_by(owner).remove(name).await
    }
}

impl<H: InstanceHost> InstanceManager<H> {
    /// Every global instance, by name.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] or [`InstanceError::Secrets`].
    pub async fn list(&self) -> Result<Vec<InstanceView>, InstanceError> {
        self.list_in(None).await
    }

    /// The global instance `name`, ignoring ASCII case.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`], [`InstanceError::Store`], or [`InstanceError::Secrets`].
    pub async fn get(&self, name: &str) -> Result<InstanceView, InstanceError> {
        self.get_in(None, name).await
    }

    /// Adds the global instance `name` of `plugin` with `input`, and starts it. An instance that
    /// is valid but doesn't start is stored and shown disabled with the reason.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Invalid`] if the name isn't valid or is reserved (`new`), the plugin isn't
    /// available, or the settings are refused (the key says which); [`InstanceError::Exists`] if
    /// the name is taken, ignoring ASCII case; [`InstanceError::Store`] and
    /// [`InstanceError::Secrets`]. Nothing is stored in the first three cases.
    pub async fn add(
        &self,
        plugin: &str,
        name: &str,
        input: Settings,
    ) -> Result<InstanceView, InstanceError> {
        self.add_in(None, plugin, name, input, None).await
    }

    /// [`add`](Self::add) for a kind of instance with an access, with who may use the new
    /// instance in their own agents. The access is stored in the same transaction as the row and
    /// registered with the host before the instance starts, so the instance is never open to
    /// users it wasn't opened to, whether or not the add succeeds.
    ///
    /// # Errors
    ///
    /// As [`add`](Self::add), and [`InstanceError::Refused`] for a kind of instance that has no
    /// access.
    pub async fn add_with_access(
        &self,
        plugin: &str,
        name: &str,
        input: Settings,
        access: Access,
    ) -> Result<InstanceView, InstanceError> {
        self.require_access()?;
        self.add_in(None, plugin, name, input, Some(&access)).await
    }

    /// Replaces the settings of the global instance `name` with `input`, and restarts it with
    /// them. A secret that `input` leaves blank keeps its value. `expected` is the `updated_at` of
    /// the instance as the form read it.
    ///
    /// # Errors
    ///
    /// As [`add`](Self::add), and [`InstanceError::NotFound`], and [`InstanceError::Stale`] if the
    /// instance changed since `expected`. The plugin of an instance can't change.
    pub async fn update(
        &self,
        name: &str,
        input: Settings,
        expected: Option<Timestamp>,
    ) -> Result<InstanceView, InstanceError> {
        self.update_in(None, name, input, expected).await
    }

    /// Stops and removes the global instance `name`: its row stays as a tombstone, so what refers
    /// to it keeps its key and its history, and its secrets are deleted.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`], [`InstanceError::Store`], or [`InstanceError::Secrets`] if a
    /// secret couldn't be deleted (the instance is gone, and the secret store has what is left).
    pub async fn remove(&self, name: &str) -> Result<(), InstanceError> {
        self.remove_in(None, name).await
    }

    /// Validates the stored global instance `name` again and starts it, replacing the running
    /// one: the way to try a disabled instance after its plugin came back. It is shown disabled
    /// again, with the reason, if it doesn't start.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`], [`InstanceError::Store`], or [`InstanceError::Secrets`].
    pub async fn restart(&self, name: &str) -> Result<InstanceView, InstanceError> {
        self.restart_in(None, name).await
    }

    /// What renaming the global instance `old` to `new` would change: runs every check of
    /// [`rename`](Self::rename) and changes nothing.
    ///
    /// # Errors
    ///
    /// What [`rename`](Self::rename) refuses before it changes anything.
    pub async fn rename_preview(
        &self,
        old: &str,
        new: &str,
    ) -> Result<RenamePreview, InstanceError> {
        self.rename_preview_in(None, old, new).await
    }

    /// Renames the global instance `old` (ignoring ASCII case) to `new`, and rewrites what refers
    /// to its name in the agents' files: see [`rename`](super::rename) for the steps and their
    /// undo.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`] if no instance has the name; [`InstanceError::Invalid`] (no key)
    /// if `new` is the same name, isn't valid, or is reserved; [`InstanceError::Exists`] if another
    /// instance has `new`; [`InstanceError::Refused`] if an agent's file can't be rewritten;
    /// [`InstanceError::Store`]. In all of these nothing changed. [`InstanceError::Failed`] if a
    /// step failed after the first change: the earlier steps were undone, except what the error
    /// lists.
    pub async fn rename(&self, old: &str, new: &str) -> Result<Renamed, InstanceError> {
        self.rename_in(None, old, new).await
    }

    /// Who may use the global instance `name` in their own agents.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`], [`InstanceError::Refused`] for a kind of instance that has no
    /// access, or [`InstanceError::Store`].
    pub async fn access(&self, name: &str) -> Result<Access, InstanceError> {
        self.require_access()?;
        let row = self.find(None, name).await?;
        Ok(self.store.instance_access(row.id).await?)
    }

    /// Sets who may use the global instance `name` in their own agents, and tells the host at
    /// once. It never restarts the instance: a global agent uses any global instance, so only a
    /// user's agent can start being refused, with the reason, on its next turn.
    ///
    /// # Errors
    ///
    /// As [`access`](Self::access).
    pub async fn set_access(&self, name: &str, access: Access) -> Result<(), InstanceError> {
        self.require_access()?;
        let _changing = self.changing.lock().await;
        let row = self.find(None, name).await?;
        self.store.instance_access_set(row.id, &access).await?;
        self.sync_access(&row).await;
        info!(kind = %self.kind(), instance = %row.name, "who may use the instance changed");
        Ok(())
    }

    /// The names of the global instances whose access list names `user`. Empty for a kind that
    /// has no access.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`].
    pub async fn access_lists_of(&self, user: &UserId) -> Result<Vec<String>, InstanceError> {
        if !self.host.supports_access() {
            return Ok(Vec::new());
        }
        let ids = self.store.instance_access_of(user).await?;
        self.names_of(ids).await
    }

    /// Takes `user` out of every access list, and tells the host. Returns the names of the
    /// instances whose list had them. A list that is left empty stays a list: the instance is
    /// open to no user's agents.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`].
    pub async fn forget_access(&self, user: &UserId) -> Result<Vec<String>, InstanceError> {
        if !self.host.supports_access() {
            return Ok(Vec::new());
        }
        let _changing = self.changing.lock().await;
        let ids = self.store.instance_access_forget_user(user).await?;
        for id in &ids {
            if let Some(row) = self.store.instance_by_id(*id).await? {
                self.sync_access(&row).await;
            }
        }
        self.names_of(ids).await
    }

    fn require_access(&self) -> Result<(), InstanceError> {
        if self.host.supports_access() {
            return Ok(());
        }
        Err(InstanceError::Refused {
            reason: format!("a {} has no setting for who may use it", self.kind()),
        })
    }

    /// The names of the live instances with `ids`, in the order of `ids`.
    async fn names_of(
        &self,
        ids: Vec<doozers_store::InstanceId>,
    ) -> Result<Vec<String>, InstanceError> {
        let mut names = Vec::new();
        for id in ids {
            if let Some(row) = self.store.instance_by_id(id).await? {
                names.push(row.name);
            }
        }
        Ok(names)
    }

    /// The instances `owner` owns: the same operations as the manager's own, over a user's
    /// instances. A user's instance is used by that user's agents only.
    pub fn owned_by<'a>(&'a self, owner: &'a UserId) -> OwnedInstances<'a, H> {
        OwnedInstances {
            manager: self,
            owner,
        }
    }

    /// Every instance of this kind that rows in the database say `owner` owns, whether or not
    /// it runs. What forgetting a user removes.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`].
    pub async fn owned_rows(&self, owner: &UserId) -> Result<Vec<Instance>, InstanceError> {
        Ok(self
            .store
            .managed_instances(self.kind())
            .await?
            .into_iter()
            .filter(|row| row.owner.as_ref() == Some(owner))
            .collect())
    }
}

/// The instances one user owns. See [`InstanceManager::owned_by`].
pub struct OwnedInstances<'a, H: InstanceHost> {
    manager: &'a InstanceManager<H>,
    owner: &'a UserId,
}

impl<H: InstanceHost> OwnedInstances<'_, H> {
    /// Every instance the user owns, by name.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] or [`InstanceError::Secrets`].
    pub async fn list(&self) -> Result<Vec<InstanceView>, InstanceError> {
        self.manager.list_in(Some(self.owner)).await
    }

    /// The user's instance `name`, ignoring ASCII case.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`], [`InstanceError::Store`], or [`InstanceError::Secrets`].
    pub async fn get(&self, name: &str) -> Result<InstanceView, InstanceError> {
        self.manager.get_in(Some(self.owner), name).await
    }

    /// Adds the instance `name` of `plugin` for the user, as
    /// [`InstanceManager::add`] does for a global one. The name only has to be free among the
    /// user's own instances.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::add`], and [`InstanceError::Refused`] if the kind of instance can't
    /// belong to a user.
    pub async fn add(
        &self,
        plugin: &str,
        name: &str,
        input: Settings,
    ) -> Result<InstanceView, InstanceError> {
        self.manager
            .add_in(Some(self.owner), plugin, name, input, None)
            .await
    }

    /// Replaces the settings of the user's instance `name`, as [`InstanceManager::update`] does.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::update`].
    pub async fn update(
        &self,
        name: &str,
        input: Settings,
        expected: Option<Timestamp>,
    ) -> Result<InstanceView, InstanceError> {
        self.manager
            .update_in(Some(self.owner), name, input, expected)
            .await
    }

    /// Stops and removes the user's instance `name`, as [`InstanceManager::remove`] does.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::remove`].
    pub async fn remove(&self, name: &str) -> Result<(), InstanceError> {
        self.manager.remove_in(Some(self.owner), name).await
    }

    /// Starts the user's instance `name` again, as [`InstanceManager::restart`] does.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::restart`].
    pub async fn restart(&self, name: &str) -> Result<InstanceView, InstanceError> {
        self.manager.restart_in(Some(self.owner), name).await
    }

    /// What renaming the user's instance `old` to `new` would change in the user's agents.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::rename_preview`].
    pub async fn rename_preview(
        &self,
        old: &str,
        new: &str,
    ) -> Result<RenamePreview, InstanceError> {
        self.manager
            .rename_preview_in(Some(self.owner), old, new)
            .await
    }

    /// Renames the user's instance `old` to `new`, and rewrites what the user's agents refer to
    /// it by, as [`InstanceManager::rename`] does.
    ///
    /// # Errors
    ///
    /// As [`InstanceManager::rename`].
    pub async fn rename(&self, old: &str, new: &str) -> Result<Renamed, InstanceError> {
        self.manager.rename_in(Some(self.owner), old, new).await
    }

    /// Disables (`true`) or enables (`false`) the user's instance `name` on an admin's behalf,
    /// and starts or stops it at once. A disabled instance keeps its settings and secrets, shows
    /// [`ADMIN_DISABLED`](super::ADMIN_DISABLED) as the reason it doesn't run, and isn't started
    /// by a restart, an edit, or the next start of Doozers: only enabling it starts it. It is
    /// the web pages' task to call this for an admin only.
    ///
    /// # Errors
    ///
    /// [`InstanceError::NotFound`], [`InstanceError::Store`], or [`InstanceError::Secrets`].
    pub async fn set_admin_disabled(
        &self,
        name: &str,
        disabled: bool,
    ) -> Result<InstanceView, InstanceError> {
        self.manager
            .set_admin_disabled_in(self.owner, name, disabled)
            .await
    }
}

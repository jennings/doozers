//! The public operations on a manager's instances, for the two kinds of owner: the global
//! instances an admin manages ([`InstanceManager`]'s own methods) and the instances one user owns
//! ([`OwnedInstances`], from [`InstanceManager::owned_by`]). Both run the same code, under the
//! manager's one lock; a name is looked up among the instances of its owner only, so a user's
//! `ollama` and the global `ollama` are two instances.

use doozers_store::Instance;
use doozers_types::{Timestamp, UserId};

use super::{
    InstanceError, InstanceHost, InstanceManager, InstanceView, RenamePreview, Renamed, Settings,
};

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
        self.add_in(None, plugin, name, input).await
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
            .add_in(Some(self.owner), plugin, name, input)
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
}

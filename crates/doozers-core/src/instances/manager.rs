//! [`InstanceManager`]: the stored instances of one kind, and the one place that changes them.
//! The module docs of [`super`] describe the rules.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use doozers_store::{Access, Instance, InstanceId, Store};
use doozers_types::{InstanceField, Kind, Timestamp, UserId, validate_settings, without_blank};
use serde_json::Value;
use tracing::{info, warn};

use super::settings::{
    assemble, secret_path, secret_text, secret_value, secrets_root, split, without_keys,
};
use super::{
    ADMIN_DISABLED, Candidate, InstanceError, InstanceHost, InstanceStatus, InstanceView,
    RESERVED_NAME, Settings,
};
use crate::config::{InstanceName, LiveConfig};
use crate::paths::DataRoot;
use crate::secrets::{SecretError, SecretProvider};

/// What [`InstanceManager::start`] needs.
pub struct InstanceManagerOptions<H> {
    /// The database that holds the instances.
    pub store: Store,
    /// The data root, for the agents' files that a rename rewrites.
    pub root: DataRoot,
    /// Where the instances' secrets are.
    pub secrets: Arc<dyn SecretProvider>,
    /// The running configuration, which a rename changes the agents of.
    pub config: LiveConfig,
    /// What runs the instances.
    pub host: Arc<H>,
    /// The lock the agent manager holds for a change to an agent: a rename rewrites the agents'
    /// files, so it takes the same lock.
    pub agent_lock: Arc<tokio::sync::Mutex<()>>,
}

/// The stored instances of the kind `H` runs. One per core and kind; see the module docs of
/// [`super`].
pub struct InstanceManager<H: InstanceHost> {
    pub(super) store: Store,
    pub(super) root: DataRoot,
    pub(super) secrets: Arc<dyn SecretProvider>,
    pub(super) config: LiveConfig,
    pub(super) host: Arc<H>,
    pub(super) agent_lock: Arc<tokio::sync::Mutex<()>>,
    /// Held for the whole of each change.
    pub(super) changing: tokio::sync::Mutex<()>,
    state: Mutex<BTreeMap<InstanceId, InstanceStatus>>,
    /// The user instances that aren't started because their owner can't be served
    /// ([`InstanceHost::owner_unavailable`]), so a change in the owner's state finds them.
    owner_stopped: Mutex<BTreeSet<InstanceId>>,
    /// The instances [`start`](Self::start) left to [`start_deferred`](Self::start_deferred).
    deferred: Mutex<Vec<InstanceId>>,
}

impl<H: InstanceHost> std::fmt::Debug for InstanceManager<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstanceManager")
            .field("kind", &self.host.kind())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<H: InstanceHost> InstanceManager<H> {
    /// Validates every stored instance as a change would, starts the ones that pass, and disables
    /// the rest with the reason. A stored instance never fails startup.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] if the rows can't be read.
    pub async fn start(options: InstanceManagerOptions<H>) -> Result<Arc<Self>, InstanceError> {
        let manager = Arc::new(Self {
            store: options.store,
            root: options.root,
            secrets: options.secrets,
            config: options.config,
            host: options.host,
            agent_lock: options.agent_lock,
            changing: tokio::sync::Mutex::new(()),
            state: Mutex::new(BTreeMap::new()),
            owner_stopped: Mutex::new(BTreeSet::new()),
            deferred: Mutex::new(Vec::new()),
        });
        let all = manager.store.managed_instances(manager.kind()).await?;
        // The instances whose host can't run them yet start in `start_deferred`, and show as
        // starting until then. One that is refused anyway (its owner is disabled, or an admin
        // disabled it) isn't left to wait: it is disabled now, with the reason.
        let (mut later, mut rows) = (Vec::new(), Vec::new());
        for row in all {
            if manager.host.starts_later(&row.plugin)
                && matches!(manager.refusal(&row).await, Ok(None))
            {
                later.push(row);
            } else {
                rows.push(row);
            }
        }
        {
            let (mut state, mut deferred) = (lock(&manager.state), lock(&manager.deferred));
            for row in &later {
                state.insert(row.id, InstanceStatus::Starting);
                deferred.push(row.id);
            }
        }
        for row in &later {
            if let Ok(name) = InstanceName::new(row.name.clone()) {
                manager
                    .host
                    .deferred(row.id, row.owner.as_ref(), &name)
                    .await;
            }
        }
        // Each plugin is asked what its settings are once, all at once: a plugin that doesn't
        // answer holds up only itself, not the plugins after it. An instance that awaits its
        // import doesn't need the answer to start.
        let mut asked = BTreeSet::new();
        for row in &rows {
            if !manager.store.instance_awaiting_import(row.id).await? {
                asked.insert(row.plugin.clone());
            }
        }
        futures::future::join_all(asked.iter().map(|plugin| manager.host.refresh(plugin))).await;
        for row in &rows {
            manager.load(row).await;
        }
        Ok(manager)
    }

    /// Starts the instances that [`InstanceHost::starts_later`] left out of
    /// [`start`](Self::start), now that the host can run them, and starts the ones of users who
    /// were disabled at `start` and aren't now. Like `start`, it never fails: an instance that
    /// can't start is disabled with the reason. Does nothing if none waited.
    pub async fn start_deferred(&self) {
        let _changing = self.changing.lock().await;
        let ids = std::mem::take(&mut *lock(&self.deferred));
        if !ids.is_empty() {
            self.load_deferred(&ids).await;
        }
        if let Err(error) = self.sync_owners_locked().await {
            warn!(kind = %self.kind(), %error, "cannot read the stored instances to follow their owners");
        }
    }

    /// Starts the stored instances `ids`, which waited for the host.
    async fn load_deferred(&self, ids: &[InstanceId]) {
        let rows = match self.store.managed_instances(self.kind()).await {
            Ok(rows) => rows,
            Err(error) => {
                warn!(kind = %self.kind(), %error, "cannot read the stored instances that waited to start");
                let mut state = lock(&self.state);
                for id in ids {
                    state.insert(
                        *id,
                        InstanceStatus::Disabled(format!("cannot read the instance: {error}")),
                    );
                }
                return;
            }
        };
        let rows: Vec<Instance> = rows
            .into_iter()
            .filter(|row| ids.contains(&row.id))
            .collect();
        let plugins: BTreeSet<&str> = rows.iter().map(|row| row.plugin.as_str()).collect();
        futures::future::join_all(plugins.into_iter().map(|plugin| self.host.refresh(plugin)))
            .await;
        for row in &rows {
            self.load(row).await;
        }
    }

    /// What runs the instances.
    pub fn host(&self) -> &Arc<H> {
        &self.host
    }

    /// The kind of instance this manager keeps.
    pub fn kind(&self) -> Kind {
        self.host.kind()
    }

    /// The names of the plugins an instance can be added of.
    pub fn plugins(&self) -> Vec<String> {
        self.host.plugins()
    }

    /// The settings an instance of `plugin` has, for the form that adds one.
    ///
    /// # Errors
    ///
    /// The reason the plugin isn't available.
    pub fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        self.host.fields(plugin)
    }

    /// The keys of the settings of `plugin` that aren't fields (see
    /// [`InstanceHost::extra_keys`]).
    pub fn extra_keys(&self, plugin: &str) -> &'static [&'static str] {
        self.host.extra_keys(plugin)
    }

    /// Brings what the host knows about `plugin` up to date, so [`fields`](Self::fields) is
    /// current: the form that adds an instance calls it first (see [`InstanceHost::refresh`]).
    pub async fn refresh(&self, plugin: &str) {
        self.host.refresh(plugin).await;
    }

    /// Why the instances of `plugin` can't be removed or renamed, if they can't (see
    /// [`InstanceHost::locked`]): a page hides the buttons and says why.
    pub fn locked(&self, plugin: &str) -> Option<String> {
        self.host.locked(plugin)
    }

    /// Every instance `owner` owns, or every global instance for `None`, by name.
    pub(super) async fn list_in(
        &self,
        owner: Option<&UserId>,
    ) -> Result<Vec<InstanceView>, InstanceError> {
        let rows = self.store.managed_instances(self.kind()).await?;
        let mut views = Vec::new();
        for row in rows.iter().filter(|row| row.owner.as_ref() == owner) {
            views.push(self.view_of(row).await?);
        }
        Ok(views)
    }

    /// The instance `name` of `owner` (`None`: the global one), ignoring ASCII case.
    pub(super) async fn get_in(
        &self,
        owner: Option<&UserId>,
        name: &str,
    ) -> Result<InstanceView, InstanceError> {
        let row = self.find(owner, name).await?;
        self.view_of(&row).await
    }

    /// Adds the instance `name` of `plugin` for `owner` (`None`: a global one) with `input`, and
    /// starts it. A global instance that has an `access` is stored with it and registered with it
    /// before it starts; the access of a user's instance is always `None`.
    pub(super) async fn add_in(
        &self,
        owner: Option<&UserId>,
        plugin: &str,
        name: &str,
        mut input: Settings,
        access: Option<&Access>,
    ) -> Result<InstanceView, InstanceError> {
        if let Some(reason) = self.owner_refusal(owner) {
            return Err(InstanceError::Refused { reason });
        }
        let instance_name = check_name(name)?;
        self.host.refresh(plugin).await;
        let fields = self.host.fields(plugin).map_err(InstanceError::whole)?;
        self.host.adjust(plugin, None, &mut input)?;
        let (settings, secrets) = split(&fields, &input.values);
        let candidate =
            self.prepare(owner, &instance_name, plugin, &fields, &settings, &secrets)?;
        // What waits on the network is checked before the lock, which no one waits behind.
        let refused = self.host.check_saved(&candidate).await.err();
        let _changing = self.changing.lock().await;
        // A row that only names a global instance, with history, is adopted by the add. A failed
        // add gives it back as it was. A user's instance has no such history under its name.
        let before = match owner {
            None => self
                .store
                .instance(self.kind(), name)
                .await?
                .filter(|row| row.plugin.is_empty()),
            Some(_) => None,
        };
        let row = match (owner, access) {
            (None, None) => {
                self.store
                    .instance_create(self.kind(), name, plugin, &settings, Timestamp::now())
                    .await?
            }
            (None, Some(access)) => {
                self.store
                    .instance_create_with_access(
                        self.kind(),
                        name,
                        plugin,
                        &settings,
                        access,
                        Timestamp::now(),
                    )
                    .await?
            }
            (Some(owner), _) => {
                self.store
                    .instance_create_owned(
                        self.kind(),
                        owner,
                        name,
                        plugin,
                        &settings,
                        Timestamp::now(),
                    )
                    .await?
            }
        };
        let changes = secrets
            .iter()
            .map(|(key, value)| (key.clone(), Some(value.clone())))
            .collect();
        if let Err(error) = self.write_secrets(&row, &fields, &changes).await {
            self.discard(&row, before.as_ref()).await;
            return Err(error);
        }
        // Before the start, so the instance never runs open to users it wasn't opened to.
        if let Some(access) = access {
            self.host.set_access(&instance_name, access);
        }
        self.run(&row, &candidate, refused).await;
        info!(kind = %self.kind(), instance = %row.name, plugin, "instance added");
        self.view_of(&row).await
    }

    /// Replaces the settings of the instance `name` of `owner` with `input`, and restarts it with
    /// them. A secret that `input` leaves blank keeps its value. `expected` is the `updated_at` of
    /// the instance as the form read it.
    pub(super) async fn update_in(
        &self,
        owner: Option<&UserId>,
        name: &str,
        input: Settings,
        expected: Option<Timestamp>,
    ) -> Result<InstanceView, InstanceError> {
        // Worked out without the lock, so what waits on the network doesn't hold it.
        let Edit {
            row,
            fields,
            settings,
            stored,
            changes,
            candidate,
        } = self.plan_edit(owner, name, input, expected).await?;
        let refused = self.host.check_saved(&candidate).await.err();
        let _changing = self.changing.lock().await;
        // An instance that changed meanwhile is as stale as one that changed since the form.
        let current = self.find(owner, name).await?;
        if current.id != row.id || current.updated_at != row.updated_at {
            return Err(InstanceError::Stale);
        }
        // An admin's disable holds: the edit is stored, and the instance stays disabled.
        let refused = if self.store.instance_admin_disabled(row.id).await? {
            Some(ADMIN_DISABLED.to_owned())
        } else {
            refused
        };
        if let Err(error) = self.write_secrets(&row, &fields, &changes).await {
            self.put_back(&row, &fields, &stored, &changes).await;
            return Err(error);
        }
        let updated = match self
            .store
            .instance_update(row.id, &settings, expected, Timestamp::now())
            .await
        {
            Ok(updated) => updated,
            Err(error) => {
                self.put_back(&row, &fields, &stored, &changes).await;
                return Err(error.into());
            }
        };
        self.host
            .changed(row.id, &row.plugin, &row.settings, &updated.settings)
            .await;
        self.run(&updated, &candidate, refused).await;
        info!(kind = %self.kind(), instance = %updated.name, "instance changed");
        self.view_of(&updated).await
    }

    /// What `input` makes of the instance `name` of `owner`: the settings and secrets to store
    /// and what to start, checked as an add is.
    async fn plan_edit(
        &self,
        owner: Option<&UserId>,
        name: &str,
        mut input: Settings,
        expected: Option<Timestamp>,
    ) -> Result<Edit, InstanceError> {
        let row = self.find(owner, name).await?;
        if expected.is_some_and(|at| at != row.updated_at) {
            return Err(InstanceError::Stale);
        }
        let fields = self
            .host
            .fields(&row.plugin)
            .map_err(InstanceError::whole)?;
        let instance_name = InstanceName::new(row.name.clone()).map_err(InstanceError::whole)?;
        self.host
            .adjust(&row.plugin, Some(&row.settings), &mut input)?;
        let (settings, typed) = split(&fields, &input.values);
        let stored = self.stored_secrets(&row, &fields).await?;
        // What each changed secret becomes: the typed value, or nothing for a cleared one.
        let mut changes: BTreeMap<String, Option<Value>> = fields
            .iter()
            .filter(|field| field.secret && input.clear.contains(&field.key))
            .map(|field| (field.key.clone(), None))
            .collect();
        changes.extend(typed.into_iter().map(|(key, value)| (key, Some(value))));
        let mut effective = stored.clone();
        for (key, value) in &changes {
            match value {
                Some(value) => effective.insert(key.clone(), value.clone()),
                None => effective.remove(key),
            };
        }
        let candidate = self.prepare(
            owner,
            &instance_name,
            &row.plugin,
            &fields,
            &settings,
            &effective,
        )?;
        Ok(Edit {
            row,
            fields,
            settings,
            stored,
            changes,
            candidate,
        })
    }

    /// Stops and removes the instance `name` of `owner`: its row stays as a tombstone, so what
    /// refers to it keeps its key and its history, and its secrets are deleted.
    pub(super) async fn remove_in(
        &self,
        owner: Option<&UserId>,
        name: &str,
    ) -> Result<(), InstanceError> {
        let _changing = self.changing.lock().await;
        let row = self.find(owner, name).await?;
        if let Some(reason) = self.host.locked(&row.plugin) {
            return Err(InstanceError::Refused { reason });
        }
        // An instance that doesn't run (its owner is disabled, or it failed to start) can't be told
        // to forget by stopping it, so the host is given what it needs to do that, while the
        // settings the removal clears are still there.
        let running = matches!(
            lock(&self.state).get(&row.id),
            Some(InstanceStatus::Running)
        );
        let stopped = if running || !self.host.forgets_stopped() {
            None
        } else {
            self.forgettable(&row).await
        };
        match owner {
            None => {
                self.store
                    .remove_instance(self.kind(), &row.name, Timestamp::now())
                    .await?;
            }
            Some(owner) => {
                self.store
                    .remove_owned_instance(self.kind(), owner, &row.name, Timestamp::now())
                    .await?;
            }
        }
        if let Ok(instance_name) = InstanceName::new(row.name.clone()) {
            self.host
                .stop_removed(row.id, row.owner.as_ref(), &instance_name)
                .await;
        }
        if let Some(candidate) = stopped {
            self.host.forget_stopped(&row, &candidate).await;
        }
        lock(&self.state).remove(&row.id);
        lock(&self.owner_stopped).remove(&row.id);
        self.host.removed(row.id).await;
        if let Some(root) = secrets_root(row.owner.as_ref(), row.id) {
            for secret in self.secrets.list(Some(&root)).await? {
                self.secrets.delete(&secret.path).await?;
            }
        }
        info!(kind = %self.kind(), instance = %row.name, "instance removed");
        Ok(())
    }

    /// Validates the stored instance `name` of `owner` again and starts it, replacing the running
    /// one: the way to try a disabled instance after its plugin came back. It is shown disabled
    /// again, with the reason, if it doesn't start.
    pub(super) async fn restart_in(
        &self,
        owner: Option<&UserId>,
        name: &str,
    ) -> Result<InstanceView, InstanceError> {
        let _changing = self.changing.lock().await;
        let row = self.find(owner, name).await?;
        self.host.retry(&row.plugin);
        self.load(&row).await;
        self.view_of(&row).await
    }

    /// [`restart_in`](Self::restart_in) for every instance of `plugin` (ignoring ASCII case),
    /// whoever owns it, in name order, under one lock: what changing a plugin's connection
    /// credentials does, and the page's button that restarts them all. Returns the global
    /// instances, which an admin's page lists; a user's are restarted without being named.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] or [`InstanceError::Secrets`].
    pub async fn restart_plugin(&self, plugin: &str) -> Result<Vec<InstanceView>, InstanceError> {
        let _changing = self.changing.lock().await;
        self.host.retry(plugin);
        let rows = self.store.managed_instances(self.kind()).await?;
        let mut views = Vec::new();
        for row in rows
            .iter()
            .filter(|row| row.plugin.eq_ignore_ascii_case(plugin))
        {
            self.load(row).await;
            if row.owner.is_none() {
                views.push(self.view_of(row).await?);
            }
        }
        Ok(views)
    }

    /// Brings the instances users own in line with their owners, after the users changed: an
    /// instance whose owner can't be served now ([`InstanceHost::owner_unavailable`], a disabled
    /// user's) is stopped and shown disabled with the reason, and one that was stopped for that
    /// reason is started again when the reason is gone. Nothing else is touched: an instance that
    /// failed for another reason isn't tried again, and one that is running stays so. One that
    /// waits for the host ([`start_deferred`](Self::start_deferred)) waits on, and
    /// `start_deferred` catches up with its owner then.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Store`] if the rows can't be read.
    pub async fn sync_owners(&self) -> Result<(), InstanceError> {
        let _changing = self.changing.lock().await;
        self.sync_owners_locked().await
    }

    /// [`sync_owners`](Self::sync_owners) with the lock held.
    async fn sync_owners_locked(&self) -> Result<(), InstanceError> {
        let rows = self.store.managed_instances(self.kind()).await?;
        for row in rows {
            let Some(owner) = &row.owner else { continue };
            if lock(&self.deferred).contains(&row.id) || self.host.starts_later(&row.plugin) {
                continue;
            }
            let stopped = lock(&self.owner_stopped).contains(&row.id);
            let unavailable = self.host.owner_unavailable(owner).is_some();
            if unavailable != stopped {
                self.load(&row).await;
            }
        }
        Ok(())
    }

    /// The managed instance `name` of `owner` (`None`: the global one).
    pub(super) async fn find(
        &self,
        owner: Option<&UserId>,
        name: &str,
    ) -> Result<Instance, InstanceError> {
        let found = match owner {
            None => self.store.instance(self.kind(), name).await?,
            Some(owner) => self.store.instance_owned(self.kind(), owner, name).await?,
        };
        found
            .filter(|row| !row.plugin.is_empty())
            .ok_or(InstanceError::NotFound)
    }

    /// Validates and starts a stored instance, and records the outcome. Never fails: an instance
    /// that can't run is disabled.
    pub(super) async fn load(&self, row: &Instance) {
        // Before the start, so the instance is never running with the access of one before it.
        self.sync_access(row).await;
        let outcome = self.try_load(row).await;
        let status = match outcome {
            Ok(()) => InstanceStatus::Running,
            Err(reason) => {
                warn!(kind = %self.kind(), instance = %row.name, %reason, "instance disabled");
                // A host that can't have a user's instances keeps its own by name: telling it
                // about this one would reach the global instance that has the name.
                if self.owner_refusal(row.owner.as_ref()).is_none()
                    && let Ok(name) = InstanceName::new(row.name.clone())
                {
                    self.host
                        .disabled(row.id, row.owner.as_ref(), &name, &reason)
                        .await;
                }
                InstanceStatus::Disabled(reason)
            }
        };
        lock(&self.state).insert(row.id, status);
    }

    /// Why an instance of `owner` can't be kept, if this kind of instance can't belong to a user.
    fn owner_refusal(&self, owner: Option<&UserId>) -> Option<String> {
        (owner.is_some() && !self.host.allows_user_instances())
            .then(|| format!("a user can't have their own {} instances", self.kind()))
    }

    /// Why a stored instance isn't started whatever its plugin does, and whether that is its
    /// owner's state ([`InstanceHost::owner_unavailable`]): a kind of instance a user can't have,
    /// an owner who can't be served, or an admin who disabled it ([`ADMIN_DISABLED`]).
    async fn refusal(&self, row: &Instance) -> Result<Option<(String, bool)>, String> {
        if let Some(reason) = self.owner_refusal(row.owner.as_ref()) {
            // Nothing adds such a row, but starting one would run it as a global instance.
            return Ok(Some((reason, false)));
        }
        let Some(owner) = &row.owner else {
            return Ok(None);
        };
        if let Some(reason) = self.host.owner_unavailable(owner) {
            return Ok(Some((reason, true)));
        }
        // After the owner checks, which keep their own record of the instance.
        let disabled = self
            .store
            .instance_admin_disabled(row.id)
            .await
            .map_err(|error| format!("cannot read the instance: {error}"))?;
        Ok(disabled.then(|| (ADMIN_DISABLED.to_owned(), false)))
    }

    pub(super) async fn try_load(&self, row: &Instance) -> Result<(), String> {
        let refusal = self.refusal(row).await?;
        if matches!(refusal, Some((_, true))) {
            lock(&self.owner_stopped).insert(row.id);
        } else {
            lock(&self.owner_stopped).remove(&row.id);
        }
        if let Some((reason, _)) = refusal {
            return Err(reason);
        }
        let name = InstanceName::new(row.name.clone())?;
        // An instance whose settings aren't imported yet runs on the ones the host has outside the
        // database, whether or not its plugin can be asked now: the host imports them once the
        // plugin answers.
        let awaiting = self
            .store
            .instance_awaiting_import(row.id)
            .await
            .map_err(|error| format!("cannot read the instance: {error}"))?;
        if awaiting {
            return self.host.start_awaiting(row).await;
        }
        let candidate = self.candidate_of(row, &name).await?;
        self.host.start(row.id, &candidate).await
    }

    /// What the stored instance `row`, called `name`, is built from: its settings with its secrets
    /// in place, checked against what its plugin declares.
    async fn candidate_of(&self, row: &Instance, name: &InstanceName) -> Result<Candidate, String> {
        self.host.refresh(&row.plugin).await;
        let fields = self.host.fields(&row.plugin)?;
        let stored = self
            .stored_secrets(row, &fields)
            .await
            .map_err(|error| format!("cannot read its secrets: {error}"))?;
        self.prepare(
            row.owner.as_ref(),
            name,
            &row.plugin,
            &fields,
            &row.settings,
            &stored,
        )
        .map_err(|error| error.to_string())
    }

    /// What the host needs to tell the place that keeps state for the stopped instance `row` to
    /// forget it ([`InstanceHost::forget_stopped`]). `None` if the instance waits for an import,
    /// whose settings aren't in its row, or if it can't be built now (its plugin is gone): the
    /// state is then left for the plugin's own sweep.
    async fn forgettable(&self, row: &Instance) -> Option<Candidate> {
        let name = InstanceName::new(row.name.clone()).ok()?;
        if self.store.instance_awaiting_import(row.id).await.ok()? {
            return None;
        }
        match self.candidate_of(row, &name).await {
            Ok(candidate) => Some(candidate),
            Err(reason) => {
                warn!(kind = %self.kind(), instance = %row.name, %reason, "cannot tell the plugin of a removed instance to forget it");
                None
            }
        }
    }

    /// Starts `candidate` and records the outcome, as [`load`](Self::load) does. `refused` is the
    /// reason the host's [`check_saved`](InstanceHost::check_saved) gave, which disables the
    /// instance without starting it.
    async fn run(&self, row: &Instance, candidate: &Candidate, refused: Option<String>) {
        let started = match refused {
            Some(reason) => Err(reason),
            None => self.host.start(row.id, candidate).await,
        };
        let status = match started {
            Ok(()) => InstanceStatus::Running,
            Err(reason) => {
                warn!(kind = %self.kind(), instance = %row.name, %reason, "instance disabled");
                self.host
                    .disabled(row.id, row.owner.as_ref(), &candidate.name, &reason)
                    .await;
                InstanceStatus::Disabled(reason)
            }
        };
        lock(&self.state).insert(row.id, status);
    }

    /// Tells the host who may use the global instance `row` in their own agents, as the database
    /// has it. A failure to read it is logged, and the instance is closed to every user's agents
    /// until the next start: no one gets access they weren't given. A new instance is open to
    /// everyone, which is what the host has until it is told.
    pub(super) async fn sync_access(&self, row: &Instance) {
        if row.owner.is_some() || !self.host.supports_access() {
            return;
        }
        let Ok(name) = InstanceName::new(row.name.clone()) else {
            return;
        };
        let access = match self.store.instance_access(row.id).await {
            Ok(access) => access,
            Err(error) => {
                warn!(kind = %self.kind(), instance = %row.name, %error, "cannot read who may use the instance");
                Access::Users(BTreeSet::new())
            }
        };
        self.host.set_access(&name, &access);
    }

    /// Checks `settings` and `secrets` as the plugin's: the fields' types and requirements, then
    /// the host's own check. Returns what the instance is built from.
    fn prepare(
        &self,
        owner: Option<&UserId>,
        name: &InstanceName,
        plugin: &str,
        fields: &[InstanceField],
        settings: &Value,
        secrets: &BTreeMap<String, Value>,
    ) -> Result<Candidate, InstanceError> {
        let (whole, secret_paths) = assemble(settings, secrets);
        let declared = without_keys(&whole, self.host.extra_keys(plugin));
        if let Err(errors) = validate_settings(fields, &declared) {
            let key = errors.first().map(|e| e.key.clone()).unwrap_or_default();
            let reason = errors
                .iter()
                .map(|error| match (error.key.as_str(), errors.len()) {
                    (_, 1) => error.problem.to_string(),
                    _ => error.to_string(),
                })
                .collect::<Vec<_>>()
                .join("; ");
            return Err(InstanceError::Invalid { key, reason });
        }
        let candidate = Candidate {
            name: name.clone(),
            owner: owner.cloned(),
            plugin: plugin.to_owned(),
            settings: without_blank(&whole),
            secret_paths,
        };
        self.host.check(&candidate).map_err(|reason| {
            let key = self.host.refused_key(plugin, &reason);
            // A reason that starts with the setting it is about gives it as the key instead.
            let reason = match reason.strip_prefix(&format!("{key}: ")) {
                Some(rest) if !key.is_empty() => rest.to_owned(),
                _ => reason,
            };
            InstanceError::Invalid { key, reason }
        })?;
        Ok(candidate)
    }

    /// The secrets stored for the instance `row`, by field key.
    async fn stored_secrets(
        &self,
        row: &Instance,
        fields: &[InstanceField],
    ) -> Result<BTreeMap<String, Value>, SecretError> {
        let mut stored = BTreeMap::new();
        for field in fields.iter().filter(|field| field.secret) {
            let Ok(path) = secret_path(row.owner.as_ref(), row.id, &field.key) else {
                continue;
            };
            if let Some(secret) = self.secrets.get(&path).await? {
                stored.insert(field.key.clone(), secret_value(field, secret.expose()));
            }
        }
        Ok(stored)
    }

    /// Stores (`Some`) or deletes (`None`) the secrets of `changes`, by field key.
    async fn write_secrets(
        &self,
        row: &Instance,
        fields: &[InstanceField],
        changes: &BTreeMap<String, Option<Value>>,
    ) -> Result<(), InstanceError> {
        for (key, value) in changes {
            if !fields.iter().any(|field| field.secret && &field.key == key) {
                continue;
            }
            let path =
                secret_path(row.owner.as_ref(), row.id, key).map_err(InstanceError::whole)?;
            match value {
                Some(value) => {
                    self.secrets.put(&path, &secret_text(value), None).await?;
                }
                None => {
                    self.secrets.delete(&path).await?;
                }
            }
        }
        Ok(())
    }

    /// Puts the secrets of `changes` back to what `stored` had. What can't be put back is logged:
    /// the change that failed is the error the caller returns.
    async fn put_back(
        &self,
        row: &Instance,
        fields: &[InstanceField],
        stored: &BTreeMap<String, Value>,
        changes: &BTreeMap<String, Option<Value>>,
    ) {
        let back = changes
            .keys()
            .map(|key| (key.clone(), stored.get(key).cloned()))
            .collect();
        if let Err(error) = self.write_secrets(row, fields, &back).await {
            warn!(instance = %row.id, %error, "cannot put an instance's secrets back");
        }
    }

    /// Takes back an add that failed: removes the row and its secrets, or, if the add adopted a
    /// row that only named the instance (`before`), gives that row back as it was, so its history
    /// stays with the name.
    async fn discard(&self, row: &Instance, before: Option<&Instance>) {
        let undone = match (before, &row.owner) {
            (Some(before), _) => self.store.instance_unmanage(before).await,
            (None, None) => self
                .store
                .remove_instance(self.kind(), &row.name, Timestamp::now())
                .await
                .map(drop),
            (None, Some(owner)) => self
                .store
                .remove_owned_instance(self.kind(), owner, &row.name, Timestamp::now())
                .await
                .map(drop),
        };
        if let Err(error) = undone {
            warn!(instance = %row.name, %error, "cannot take back an instance that failed to be added");
        }
        if let Some(root) = secrets_root(row.owner.as_ref(), row.id)
            && let Ok(secrets) = self.secrets.list(Some(&root)).await
        {
            for secret in secrets {
                if let Err(error) = self.secrets.delete(&secret.path).await {
                    warn!(path = %secret.path, %error, "cannot delete the secret of an instance that failed to be added");
                }
            }
        }
    }

    /// `row` as a page shows it.
    pub(super) async fn view_of(&self, row: &Instance) -> Result<InstanceView, InstanceError> {
        let fields = self.host.fields(&row.plugin).unwrap_or_default();
        let mut secrets_set = BTreeSet::new();
        for field in fields.iter().filter(|field| field.secret) {
            let Ok(path) = secret_path(row.owner.as_ref(), row.id, &field.key) else {
                continue;
            };
            if self.secrets.metadata(&path).await?.is_some() {
                secrets_set.insert(field.key.clone());
            }
        }
        let status = self
            .host
            .status(row.id)
            .or_else(|| lock(&self.state).get(&row.id).cloned())
            .unwrap_or_else(|| InstanceStatus::Disabled("not started".to_owned()));
        Ok(InstanceView {
            id: row.id,
            owner: row.owner.clone(),
            name: row.name.clone(),
            plugin: row.plugin.clone(),
            settings: row.settings.clone(),
            secrets_set,
            fields,
            created_at: row.created_at,
            updated_at: row.updated_at,
            status,
            awaiting_import: self.store.instance_awaiting_import(row.id).await?,
            admin_disabled: self.store.instance_admin_disabled(row.id).await?,
        })
    }
}

/// What an edit of an instance stores and starts: see [`InstanceManager::plan_edit`].
struct Edit {
    /// The instance as the edit read it.
    row: Instance,
    fields: Vec<InstanceField>,
    /// The settings to store, without the secrets.
    settings: Value,
    /// The secrets the instance has now.
    stored: BTreeMap<String, Value>,
    /// What each changed secret becomes: its new value, or nothing for one that is cleared.
    changes: BTreeMap<String, Option<Value>>,
    candidate: Candidate,
}

/// The valid, unreserved name `name`.
pub(super) fn check_name(name: &str) -> Result<InstanceName, InstanceError> {
    let instance_name = InstanceName::new(name).map_err(InstanceError::whole)?;
    if name.eq_ignore_ascii_case(RESERVED_NAME) {
        return Err(InstanceError::whole(format!(
            "`{RESERVED_NAME}` is reserved: it is the address of the form that adds an instance"
        )));
    }
    Ok(instance_name)
}

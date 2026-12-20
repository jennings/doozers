//! Instances stored in the database and the one object that changes them (PLAN sections 7.2 and
//! 11.2): [`InstanceManager`], generic over the kind of instance by its [`InstanceHost`]. The web
//! pages go through it. Providers are its first kind ([`ProviderHost`](crate::providers::ProviderHost));
//! channels and toolsets are the next. See `Docs/technical/instances.md`.
//!
//! An instance is a row of `instances` with the plugin it is of and its settings, and its secrets
//! at `instances/<id>/<field>` in the secret store ([`settings`]). The plugin says what the
//! settings are (`InstanceField`s, PLAN section 8.2) and, through the host, what running an
//! instance means: for a provider, being registered in the registry.
//!
//! # Changes
//!
//! One async lock spans each change, as it does for the toolset manager: validate the settings
//! (the fields' types and requirements, then the plugin's own parser), store the secrets, write the
//! row, and then start, replace, or stop the instance in the host, so the running core never
//! differs from what is stored for more than the change in progress. Nothing is written when the
//! settings are refused. A stale form is refused when the row's `updated_at` has moved.
//!
//! The name `new` is reserved, because it is the address of the form for a new instance.
//!
//! # Secrets
//!
//! The values are write-only. A form never shows one; an edit that leaves a secret field blank
//! keeps the stored value, and a field can be cleared. A secret is kept at the instance's own
//! path, so removing the instance deletes them all, and a rename (which keeps the id) moves
//! nothing.
//!
//! # Startup and disabled instances
//!
//! [`InstanceManager::start`] validates every stored instance as a change would, and starts the
//! ones that pass. One that doesn't is *disabled* with the reason: its plugin isn't in
//! `doozers.toml` or isn't in this build, or its settings no longer validate. Its row and secrets
//! are kept, its page says why, and the host tells whatever refers to it (a model on a disabled
//! provider fails with the reason). Restoring the plugin and restarting the instance brings it
//! back; an admin can also delete it. Startup never fails on a stored instance.
//!
//! An instance can also be stored *awaiting its import*: the import of `doozers.toml`'s tables
//! ([`channels::import_tables`](crate::channels::import_tables)) stores each channel table as an
//! instance with no settings, and the store marks it, because only its plugin can say which of the
//! table's settings are secrets. The manager doesn't validate such an instance: it starts it
//! through [`InstanceHost::start_awaiting`], which runs it on the settings the host has outside
//! the database and supervises it like any instance, so it isn't disabled when its plugin can't
//! answer, shows its backoff or failure, and has its settings imported as soon as the plugin
//! answers.
//!
//! # Concurrency
//!
//! One async lock per manager, so per kind, spans each change, `host.start` included. That keeps
//! what runs the same as what is stored: no change begins while another's start is unfinished, and
//! two starts of one instance never overlap. A provider starts in the time it takes to build an
//! HTTP client, so the lock is never held long. What can wait on the network, the host's
//! [`check_saved`](InstanceHost::check_saved), runs before the lock is taken, on an add or an
//! edit, and never on a start. A kind whose instances take a while to start (a
//! channel launching a program) has the host return from `start` as soon as the instance is
//! launched, and report what happens after that through [`InstanceHost::status`]
//! ([`InstanceStatus::Starting`], [`BackingOff`](InstanceStatus::BackingOff),
//! [`Failed`](InstanceStatus::Failed)). A change to an instance that is still launching is queued
//! behind the launch by the host, not by the manager's lock.
//!
//! # Owners
//!
//! An instance is global (an admin's) or owned by a user. The manager's own methods change the
//! global ones, and [`InstanceManager::owned_by`] gives the same operations over one user's, which
//! only a host that [allows them](InstanceHost::allows_user_instances) accepts. A name is unique
//! among the instances of its owner, so a user's `ollama` and the global `ollama` are two
//! instances, and every host call says whose instance it is about. A user's secrets are kept in
//! the user's own space of the secret store ([`settings`]), which removing the user empties. A host
//! can stop a user's instances while their owner can't be served
//! ([`InstanceHost::owner_unavailable`], a channel's owner being disabled): the manager shows them
//! disabled, and [`InstanceManager::sync_owners`] stops and starts them as the users change.
//!
//! # Admin oversight
//!
//! An admin can list every user's instances ([`InstanceManager::list_user_instances`]), and
//! disable, enable, and remove any of them through the owner's own operations
//! ([`OwnedInstances::set_admin_disabled`], [`OwnedInstances::remove`]). The admin's pages show
//! who owns an instance, its plugin, and its state, and no settings or secrets. A disabled
//! instance is kept as the store's `admin_disabled` flag says, so it stays so across a restart:
//! starting it (at startup, on a restart, after an edit, when the plugin's instances restart) is
//! refused with [`ADMIN_DISABLED`], the host is told it is disabled like any other, and what
//! refers to it (a `my:` model, a `my_` tool) says so. Only an admin's enable clears the flag.
//!
//! # Renaming
//!
//! [`InstanceManager::rename`] changes the name, and rewrites what refers to it in the agents'
//! `agent.toml` files, the way the host's [`rewrite_references`](InstanceHost::rewrite_references)
//! says (for a provider, the `<name>/<model>` of `models`, `compaction_model`, and a job's
//! `model`; a user's provider is `my:<name>/<model>`, in the user's agents only). The steps and
//! their undo are in [`rename`].

#[cfg(test)]
pub(crate) mod fake;
mod manager;
mod rename;
mod scope;
pub(crate) mod settings;

#[cfg(all(test, feature = "provider-anthropic", feature = "provider-openai"))]
mod tests;

use std::collections::BTreeSet;

use async_trait::async_trait;
use doozers_store::{Access, Instance, InstanceId};
use doozers_types::{InstanceField, Kind, Timestamp, UserId};
use serde_json::Value;

use crate::config::{InstanceName, KeyPath};
use crate::secrets::SecretError;

pub use manager::{InstanceManager, InstanceManagerOptions};
pub use rename::{AgentRewritten, RenamePreview, Renamed};
pub use scope::{AdminInstances, OwnedInstances, UserInstances};

/// The name the web form for a new instance has in its address, so no instance can use it.
pub const RESERVED_NAME: &str = "new";

/// Why an instance that an admin disabled isn't running, as its owner's page and the agents that
/// refer to it say it.
pub const ADMIN_DISABLED: &str = "An admin disabled it";

/// What an instance is built from: its plugin, and its settings with the secrets in place and the
/// blank values left out (what the plugin gets).
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// The instance's name.
    pub name: InstanceName,
    /// The user who owns the instance, or `None` for a global one.
    pub owner: Option<UserId>,
    /// The plugin it is of.
    pub plugin: String,
    /// The settings, a JSON object.
    pub settings: Value,
    /// The paths in `settings` whose values are secrets, to keep out of anything shown or logged.
    pub secret_paths: BTreeSet<KeyPath>,
}

/// What a host did with the references to a renamed instance in an `agent.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rewrite {
    /// The file refers to nothing that the name changes.
    Unchanged,
    /// The file with its references rewritten, and how many.
    Rewritten {
        /// The new text.
        text: String,
        /// How many references changed.
        changes: usize,
        /// Each reference that changed, in file order, for a page that asks the admin to confirm.
        /// Empty for a host that only counts.
        details: Vec<ReferenceChange>,
    },
}

/// One reference to an instance in an `agent.toml` that a rename rewrites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceChange {
    /// The key the reference is in, such as `tools` or `ask`.
    pub key: String,
    /// The reference as written.
    pub from: String,
    /// The reference after the rename.
    pub to: String,
}

/// What a kind of instance needs from the core around the manager: which plugins exist, what
/// their settings are, and how an instance is run, stopped, and referred to. One per kind.
#[async_trait]
pub trait InstanceHost: Send + Sync + 'static {
    /// The kind of instance this host runs.
    fn kind(&self) -> Kind;

    /// The names of the plugins an instance can be of now, sorted.
    fn plugins(&self) -> Vec<String>;

    /// Whether the instances of `plugin` can't be started yet, because what runs them doesn't
    /// exist while [`InstanceManager::start`] runs (a provider plugin's instances run in the
    /// plugin host, which is made after the runtime). The manager leaves them out, shows them as
    /// [starting](InstanceStatus::Starting), and starts them in
    /// [`InstanceManager::start_deferred`], which the caller calls once the host is ready.
    fn starts_later(&self, _plugin: &str) -> bool {
        false
    }

    /// Tells the host that the instance `id` called `name` that `owner` owns, which
    /// [`starts_later`](Self::starts_later), waits for [`InstanceManager::start_deferred`], so
    /// what refers to it says so until then.
    async fn deferred(&self, _id: InstanceId, _owner: Option<&UserId>, _name: &InstanceName) {}

    /// Why the instances of `plugin` can't be removed or renamed, if they can't: a kind has an
    /// instance that is part of the core (the web channel). Such an instance can still be
    /// restarted.
    fn locked(&self, _plugin: &str) -> Option<String> {
        None
    }

    /// Brings what the host knows about `plugin` up to date, before the manager reads its
    /// [`fields`](Self::fields): a kind whose plugins say what their settings are by being asked
    /// (a launched channel plugin's `Describe`) asks here. Called before each start of an
    /// instance and when a form for a new one is built; it should be cheap when nothing changed.
    async fn refresh(&self, _plugin: &str) {}

    /// Forgets that asking about `plugin` failed, so the next [`refresh`](Self::refresh) asks
    /// again: a host that remembers a failure for a moment (so the instances of one broken plugin
    /// that start together don't each wait for it) is told when an admin restarts an instance or
    /// a plugin's instances.
    fn retry(&self, _plugin: &str) {}

    /// The settings an instance of `plugin` has.
    ///
    /// # Errors
    ///
    /// The reason the plugin isn't available (it isn't in `doozers.toml` or isn't in this build):
    /// its instances are disabled with it.
    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String>;

    /// The top-level keys of an instance's settings that aren't declared fields. The plugin keeps
    /// them as given and checks them itself (a provider's `models`).
    fn extra_keys(&self, _plugin: &str) -> &'static [&'static str] {
        &[]
    }

    /// Checks `candidate` the way the plugin will when it starts, without starting it, beyond the
    /// fields' types and requirements, which the manager has checked.
    ///
    /// # Errors
    ///
    /// The reason it can't run. Never contains a secret value.
    fn check(&self, candidate: &Candidate) -> Result<(), String>;

    /// The check of `candidate` that waits on the network (a provider looks up the host name of
    /// its `base_url`), made when an instance is added or edited, so the person who saves it
    /// hears the reason. The manager makes it before taking its lock, and an instance that fails
    /// it is stored and shown disabled with the reason. Starting an instance doesn't repeat it.
    /// The default has nothing to check.
    ///
    /// # Errors
    ///
    /// The reason it can't run. Never contains a secret value.
    async fn check_saved(&self, _candidate: &Candidate) -> Result<(), String> {
        Ok(())
    }

    /// The key of the setting a refusal from [`check`](Self::check) is about, so a form can show
    /// the reason next to it. Empty for a refusal of the instance as a whole. A reason may start
    /// with `<key>: `, which the manager then drops from the reason it shows, since it shows the
    /// key with it.
    fn refused_key(&self, _plugin: &str, _reason: &str) -> String {
        String::new()
    }

    /// Adjusts what an add or an edit gives before it is checked or stored, for a plugin whose
    /// settings depend on each other: it can drop the settings that another one leaves unused, and
    /// put their secrets in [`Settings::clear`] so they are deleted. `previous` is the stored
    /// settings of the instance being edited, `None` for an add, so a change that needs the
    /// secret typed again can be refused.
    ///
    /// # Errors
    ///
    /// [`InstanceError::Invalid`], which names the setting the form shows the reason next to.
    fn adjust(
        &self,
        _plugin: &str,
        _previous: Option<&Value>,
        _input: &mut Settings,
    ) -> Result<(), InstanceError> {
        Ok(())
    }

    /// Called when an edit of the instance `id` of `plugin` was stored, before it is restarted
    /// with the new settings, with the settings it had and has. For what the host kept for the old
    /// settings and the new ones don't need (users' tokens for another server).
    async fn changed(&self, _id: InstanceId, _plugin: &str, _previous: &Value, _current: &Value) {}

    /// Starts the instance `id`, or replaces it if one of that name runs.
    ///
    /// A kind whose instances are slow to start returns once the instance is launched, and says
    /// what follows through [`status`](Self::status): the manager holds its lock across this call.
    /// An error here is for what is wrong before anything launches.
    ///
    /// # Errors
    ///
    /// The reason it didn't start, which disables the instance.
    async fn start(&self, id: InstanceId, candidate: &Candidate) -> Result<(), String>;

    /// Starts `row`, which is awaiting the import of its settings, instead of validating it: the
    /// host runs it on the settings it has outside the database, supervises it like any instance
    /// even while its plugin can't be asked, and imports the settings when the plugin answers
    /// (the store's [`instance_import_complete`](doozers_store::Store::instance_import_complete)).
    /// Like [`start`](Self::start), it returns once the instance is launched.
    ///
    /// # Errors
    ///
    /// The reason it didn't start, which disables the instance. The default refuses: a host that
    /// never imports has no instances that wait.
    async fn start_awaiting(&self, _row: &Instance) -> Result<(), String> {
        Err("the instance is awaiting an import this host doesn't do".to_owned())
    }

    /// Stops the instance `id` called `name` that `owner` owns (`None`: a global instance), if it
    /// runs, and forgets why it was disabled.
    async fn stop(&self, id: InstanceId, owner: Option<&UserId>, name: &InstanceName);

    /// Stops the instance `id` called `name` because it was removed for good. A host that keeps
    /// state for an instance somewhere it can't delete itself (a remote plugin's) tells that place
    /// to forget it. Otherwise the same as [`stop`](Self::stop).
    async fn stop_removed(&self, id: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.stop(id, owner, name).await;
    }

    /// Whether the host keeps state for an instance somewhere it can't delete itself, so that
    /// removing an instance that isn't running needs [`forget_stopped`](Self::forget_stopped).
    fn forgets_stopped(&self) -> bool {
        false
    }

    /// Tells the place that keeps state for the removed instance `row` to forget it, when the
    /// instance wasn't running to be told by [`stop_removed`](Self::stop_removed): its owner was
    /// disabled, or it had failed. `row` is the instance as it was stored, and `candidate` is what
    /// it was built from, both taken before the removal cleared its settings. Called after
    /// `stop_removed`, only if [`forgets_stopped`](Self::forgets_stopped). Best effort: a failure
    /// is the host's to log.
    async fn forget_stopped(&self, _row: &Instance, _candidate: &Candidate) {}

    /// Cleans up after the instance `id`, which was removed and stopped: what the host kept for it
    /// outside the secrets at `instances/<id>` (a data directory, a cache, users' own secrets).
    /// Called once, after [`stop`](Self::stop), under the manager's lock. A failure is the host's
    /// to log: the instance is gone.
    async fn removed(&self, _id: InstanceId) {}

    /// Stops the instance `id` called `name`, if it runs, and tells the core why it doesn't run,
    /// so what refers to it can say so.
    async fn disabled(
        &self,
        id: InstanceId,
        owner: Option<&UserId>,
        name: &InstanceName,
        reason: &str,
    );

    /// What the host says the instance `id` is doing now, if it knows more than the manager
    /// does: the manager only knows whether the last start succeeded. A kind that runs something
    /// that keeps changing (a channel's connection, a program's backoff) reports it here, and
    /// pages show it. `None` leaves the manager's own record of the last start.
    fn status(&self, _id: InstanceId) -> Option<InstanceStatus> {
        None
    }

    /// Whether an instance of this kind can belong to a user. Only a host whose instances a user's
    /// own agents can use says so; the others refuse an add for an owner.
    fn allows_user_instances(&self) -> bool {
        false
    }

    /// Why the instances `owner` owns can't run now, if they can't: a kind whose instances act
    /// for their owner (a channel, which only the owner's messages reach) stops them while the
    /// owner is disabled. The manager doesn't start such an instance, shows it disabled with this
    /// reason, and starts it again when [`InstanceManager::sync_owners`] finds the reason gone.
    fn owner_unavailable(&self, _owner: &UserId) -> Option<String> {
        None
    }

    /// Whether the global instances of this kind have an [`Access`]: who may use one in their own
    /// agents. Only a kind that a user's agent can use says so.
    fn supports_access(&self) -> bool {
        false
    }

    /// Tells the host who may use the global instance `name` in their own agents. Called before
    /// each start of an instance, including the first start of one added with an access, and
    /// when an admin changes it, only for a host that [supports access](Self::supports_access).
    fn set_access(&self, _name: &InstanceName, _access: &Access) {}

    /// What an `agent.toml` calls the instance `name` that `owner` owns (`None`: a global
    /// instance), in the references [`rewrite_references`](Self::rewrite_references) rewrites. For
    /// a global instance, its name.
    fn reference_name(&self, _owner: Option<&UserId>, name: &str) -> String {
        name.to_owned()
    }

    /// Rewrites what the text of an `agent.toml` refers to by the name `old`
    /// ([`reference_name`](Self::reference_name)), for the new name.
    ///
    /// # Errors
    ///
    /// Why the references can't be rewritten safely, which refuses the rename.
    fn rewrite_references(&self, agent_toml: &str, old: &str, new: &str)
    -> Result<Rewrite, String>;
}

/// Whether an instance runs. A kind whose instances change state while they run reports it through
/// [`InstanceHost::status`], so more variants can be added without breaking a match outside the
/// core.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InstanceStatus {
    /// It was started and hasn't been stopped. For a kind that reports its own status, it is up.
    Running,
    /// It was started and isn't up yet: a launched program is starting.
    Starting,
    /// It went down, or didn't come up, and will be started again at `until`.
    BackingOff {
        /// When the next attempt starts.
        until: Timestamp,
        /// Why it went down.
        error: String,
    },
    /// It went down, or didn't come up, for a reason starting again won't fix (the plugin refused
    /// the settings, say). It starts again when it is restarted, or its binary changes.
    Failed(String),
    /// It isn't started, and why: its plugin is missing, or its settings no longer validate.
    Disabled(String),
}

impl InstanceStatus {
    /// Whether it is up, or on its way to it: not disabled, not down.
    pub fn is_started(&self) -> bool {
        matches!(self, Self::Running | Self::Starting)
    }
}

/// One instance, as a page shows it. Holds no secret value.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct InstanceView {
    /// The row id.
    pub id: InstanceId,
    /// The user who owns it, or `None` for a global instance.
    pub owner: Option<UserId>,
    /// The name.
    pub name: String,
    /// The plugin.
    pub plugin: String,
    /// The settings that aren't secrets, as stored.
    pub settings: Value,
    /// The keys of the secret fields that have a value stored.
    pub secrets_set: BTreeSet<String>,
    /// The fields of the plugin, empty if the plugin isn't available.
    pub fields: Vec<InstanceField>,
    /// When it was added.
    pub created_at: Timestamp,
    /// When it was last changed: the token an edit names to refuse a change of a stale form.
    pub updated_at: Timestamp,
    /// Whether it runs.
    pub status: InstanceStatus,
    /// Whether it still runs on the settings the host has outside the database, because its
    /// import is waiting for its plugin to answer (`InstanceHost::start_awaiting`): `settings`
    /// is empty until then.
    pub awaiting_import: bool,
    /// Whether an admin disabled it ([`ADMIN_DISABLED`]). Only a user's instance can be.
    pub admin_disabled: bool,
}

/// What an add or an edit gives: the settings as the form has them, with a new secret in place,
/// and the secrets to delete.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settings {
    /// All the settings, as a JSON object: the fields' values, and the keys the plugin keeps
    /// itself. A secret field has a value only to set it; an edit that omits it (or leaves it
    /// blank) keeps the stored one.
    pub values: Value,
    /// The keys of secret fields whose stored value to delete.
    pub clear: BTreeSet<String>,
}

/// Why an instance wasn't added, changed, or removed. Nothing changed, except for
/// [`Store`](Self::Store) and [`Secrets`](Self::Secrets), which can leave a change half done.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InstanceError {
    /// The settings or the name are wrong.
    #[error("{}{reason}", key_prefix(.key))]
    Invalid {
        /// The key of the setting with the problem, so a form can show the reason next to the
        /// field. Empty if the problem is with the instance as a whole: its name, its plugin, or
        /// what the plugin refuses.
        key: String,
        /// What is wrong. Never contains a secret value.
        reason: String,
    },
    /// An instance with that name exists already, ignoring ASCII case.
    #[error("there is already an instance with that name")]
    Exists,
    /// There is no instance with that name, e.g. it was removed in another tab.
    #[error("there is no such instance")]
    NotFound,
    /// The instance was changed since the caller read it.
    #[error("the instance was changed since it was loaded")]
    Stale,
    /// A rename was refused although the new name is fine: something stands in its way, and the
    /// reason says what. Nothing changed.
    #[error("{reason}")]
    Refused {
        /// What stands in the way.
        reason: String,
    },
    /// A step of a rename failed. The steps before it were undone, except what `undo_errors`
    /// lists.
    #[error("{}", failed_message(.step, .error, .undo_errors))]
    Failed {
        /// The step that failed.
        step: String,
        /// Why.
        error: String,
        /// Changes that couldn't be undone, which the admin puts right by hand.
        undo_errors: Vec<String>,
    },
    /// The database failed.
    #[error("cannot store the instances: {0}")]
    Store(doozers_store::Error),
    /// The secret store failed. The change may be half done.
    #[error("cannot keep the instance's secrets: {0}")]
    Secrets(SecretError),
}

fn failed_message(step: &str, error: &str, undo_errors: &[String]) -> String {
    if undo_errors.is_empty() {
        format!("{step}: {error}. Nothing was changed.")
    } else {
        format!(
            "{step}: {error}. Undoing the earlier steps failed too, so the rename is partly \
             done; put these right by hand: {}",
            undo_errors.join("; ")
        )
    }
}

fn key_prefix(key: &str) -> String {
    if key.is_empty() {
        String::new()
    } else {
        format!("{key}: ")
    }
}

impl InstanceError {
    /// Whether the admin can fix it in the form (else it is a missing instance or the server's
    /// problem).
    pub fn is_invalid_input(&self) -> bool {
        matches!(self, Self::Invalid { .. } | Self::Exists | Self::Stale)
    }

    /// A problem with the instance as a whole.
    pub(crate) fn whole(reason: impl Into<String>) -> Self {
        Self::Invalid {
            key: String::new(),
            reason: reason.into(),
        }
    }
}

impl From<SecretError> for InstanceError {
    fn from(error: SecretError) -> Self {
        Self::Secrets(error)
    }
}

impl From<doozers_store::Error> for InstanceError {
    fn from(error: doozers_store::Error) -> Self {
        match error {
            doozers_store::Error::InstanceExists => Self::Exists,
            doozers_store::Error::NoSuchInstance => Self::NotFound,
            doozers_store::Error::StaleInstance => Self::Stale,
            error => Self::Store(error),
        }
    }
}

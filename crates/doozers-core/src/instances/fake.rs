//! An [`InstanceHost`] for tests that records what the manager asks of it, so a test can check the
//! hooks a host has ([`refresh`](InstanceHost::refresh), [`retry`](InstanceHost::retry)) without a
//! real kind of instance behind them, and that reports the status and the refusals a test sets.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use doozers_store::InstanceId;
use doozers_types::{InstanceField, Kind, UserId};
use tokio::sync::Notify;

use super::{Candidate, InstanceHost, InstanceStatus, Rewrite};
use crate::config::InstanceName;

#[derive(Default)]
struct State {
    calls: Vec<String>,
    statuses: BTreeMap<InstanceId, InstanceStatus>,
    refusing: BTreeSet<String>,
    /// Instances whose `check_saved` fails.
    unreachable: BTreeSet<String>,
    /// The plugins whose instances wait for `start_deferred`, until they are released.
    later: BTreeSet<String>,
    /// The instance whose next `check_saved` waits to be let go.
    held: BTreeMap<String, Arc<Notify>>,
    /// How many times `check_saved` was called.
    saved_checks: usize,
    /// The users whose instances can't run.
    unavailable_owners: BTreeSet<UserId>,
}

/// `name` as the recorded calls spell it: `<owner>/<name>` for a user's instance.
fn label(owner: Option<&UserId>, name: &InstanceName) -> String {
    match owner {
        None => name.to_string(),
        Some(owner) => format!("{owner}/{name}"),
    }
}

/// A host of channel instances (or of another kind: [`of_kind`](Self::of_kind)) whose plugins are
/// named by the test, which all declare the same fields.
pub(crate) struct FakeHost {
    kind: Kind,
    plugins: Vec<String>,
    fields: Vec<InstanceField>,
    /// Plugins that are part of the core: no fields, instances that can't be removed or renamed,
    /// and not offered for a new instance.
    builtin: BTreeSet<String>,
    /// Whether a user may have instances of this kind.
    user_instances: bool,
    state: Mutex<State>,
}

impl FakeHost {
    /// A host of `plugins` (by name), each with `fields`.
    pub(crate) fn new(plugins: &[&str], fields: Vec<InstanceField>) -> Self {
        Self {
            kind: Kind::Channel,
            plugins: plugins.iter().map(|plugin| (*plugin).to_owned()).collect(),
            fields,
            builtin: BTreeSet::new(),
            user_instances: true,
            state: Mutex::new(State::default()),
        }
    }

    /// Adds the built-in plugin `plugin`, whose one instance is locked.
    pub(crate) fn with_builtin(mut self, plugin: &str) -> Self {
        self.builtin.insert(plugin.to_owned());
        self
    }

    /// Makes the host refuse instances that belong to a user.
    pub(crate) fn without_user_instances(mut self) -> Self {
        self.user_instances = false;
        self
    }

    /// Makes the host one of `kind` instead of channels.
    pub(crate) fn of_kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, call: String) {
        self.state().calls.push(call);
    }

    /// What the manager asked, in order, as `hook:argument`: `refresh:<plugin>`,
    /// `retry:<plugin>`, `start:<name>`, `stop:<name>`, `disabled:<name>`. A user's instance is
    /// named `<user>/<name>`.
    pub(crate) fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }

    /// Forgets the calls so far.
    pub(crate) fn clear_calls(&self) {
        self.state().calls.clear();
    }

    /// Makes [`status`](InstanceHost::status) report `status` for the instance `id`.
    pub(crate) fn set_status(&self, id: InstanceId, status: InstanceStatus) {
        self.state().statuses.insert(id, status);
    }

    /// Makes every start of the instance `name` fail.
    pub(crate) fn refuse_to_start(&self, name: &str) {
        self.state().refusing.insert(name.to_owned());
    }

    /// Makes every `check_saved` of the instance `name` fail.
    pub(crate) fn refuse_check_saved(&self, name: &str) {
        self.state().unreachable.insert(name.to_owned());
    }

    /// Makes the next `check_saved` of the instance `name` wait until the returned `Notify` is
    /// notified, as a lookup that takes a while does.
    pub(crate) fn hold_check_saved(&self, name: &str) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.state().held.insert(name.to_owned(), gate.clone());
        gate
    }

    /// How many times the manager called `check_saved`.
    pub(crate) fn saved_checks(&self) -> usize {
        self.state().saved_checks
    }

    /// Makes the host say the instances of `owner` can't run (`unavailable`), or that they can.
    pub(crate) fn set_owner_unavailable(&self, owner: &UserId, unavailable: bool) {
        let mut state = self.state();
        if unavailable {
            state.unavailable_owners.insert(owner.clone());
        } else {
            state.unavailable_owners.remove(owner);
        }
    }

    /// Makes the instances of `plugin` wait for `start_deferred`, until [`release`](Self::release).
    pub(crate) fn start_later(&self, plugin: &str) {
        self.state().later.insert(plugin.to_owned());
    }

    /// Lets the instances that wait be started.
    pub(crate) fn release(&self) {
        self.state().later.clear();
    }
}

#[async_trait]
impl InstanceHost for FakeHost {
    fn kind(&self) -> Kind {
        self.kind
    }

    fn plugins(&self) -> Vec<String> {
        self.plugins.clone()
    }

    fn starts_later(&self, plugin: &str) -> bool {
        self.state().later.contains(plugin)
    }

    async fn deferred(&self, _: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.record(format!("deferred:{}", label(owner, name)));
    }

    fn locked(&self, plugin: &str) -> Option<String> {
        self.builtin.contains(plugin).then(|| {
            format!("the {plugin} channel is part of Doozers: it can't be removed or renamed")
        })
    }

    async fn refresh(&self, plugin: &str) {
        self.record(format!("refresh:{plugin}"));
    }

    fn retry(&self, plugin: &str) {
        self.record(format!("retry:{plugin}"));
    }

    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        if self.builtin.contains(plugin) {
            Ok(Vec::new())
        } else if self.plugins.iter().any(|known| known == plugin) {
            Ok(self.fields.clone())
        } else {
            Err(format!("there is no plugin `{plugin}`"))
        }
    }

    fn check(&self, _: &Candidate) -> Result<(), String> {
        Ok(())
    }

    async fn check_saved(&self, candidate: &Candidate) -> Result<(), String> {
        let gate = {
            let mut state = self.state();
            state.saved_checks += 1;
            state.held.remove(candidate.name.as_str())
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        if self.state().unreachable.contains(candidate.name.as_str()) {
            Err("it cannot be reached".to_owned())
        } else {
            Ok(())
        }
    }

    async fn start(&self, _: InstanceId, candidate: &Candidate) -> Result<(), String> {
        self.record(format!(
            "start:{}",
            label(candidate.owner.as_ref(), &candidate.name)
        ));
        if self.state().refusing.contains(candidate.name.as_str()) {
            Err("it cannot start".to_owned())
        } else {
            Ok(())
        }
    }

    async fn stop(&self, _: InstanceId, owner: Option<&UserId>, name: &InstanceName) {
        self.record(format!("stop:{}", label(owner, name)));
    }

    async fn disabled(&self, _: InstanceId, owner: Option<&UserId>, name: &InstanceName, _: &str) {
        self.record(format!("disabled:{}", label(owner, name)));
    }

    fn allows_user_instances(&self) -> bool {
        self.user_instances
    }

    fn owner_unavailable(&self, owner: &UserId) -> Option<String> {
        self.state()
            .unavailable_owners
            .contains(owner)
            .then(|| "its owner is disabled".to_owned())
    }

    fn reference_name(&self, owner: Option<&UserId>, name: &str) -> String {
        match owner {
            None => name.to_owned(),
            Some(_) => format!("my:{name}"),
        }
    }

    fn status(&self, id: InstanceId) -> Option<InstanceStatus> {
        self.state().statuses.get(&id).cloned()
    }

    fn rewrite_references(&self, _: &str, _: &str, _: &str) -> Result<Rewrite, String> {
        Ok(Rewrite::Unchanged)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use doozers_store::Store;

    use super::*;
    use crate::config::{Config, LiveConfig, LoadOptions};
    use crate::instances::{
        ADMIN_DISABLED, InstanceError, InstanceManager, InstanceManagerOptions, Settings,
    };
    use crate::paths::DataRoot;
    use crate::secrets::{KeyFile, LocalSecrets};
    use crate::sessions::SystemClock;

    async fn start(host: &Arc<FakeHost>) -> (tempfile::TempDir, Arc<InstanceManager<FakeHost>>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = start_in(dir.path(), host).await;
        (dir, manager)
    }

    /// A manager of `host` over the data in `dir`, as after a restart.
    async fn start_in(dir: &Path, host: &Arc<FakeHost>) -> Arc<InstanceManager<FakeHost>> {
        let root = DataRoot::new(dir, Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        std::fs::write(
            root.config_file(),
            "[owner]\nidentities = [\"web:owner\"]\n",
        )
        .unwrap();
        let config = Config::load_with(
            &root,
            &LoadOptions {
                env: &|_| None,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let store = Store::open(root.database_file()).await.unwrap();
        let secrets = Arc::new(
            LocalSecrets::open(
                store.clone(),
                &KeyFile::new(&root, &root.secret_key_file()),
                Arc::new(SystemClock),
            )
            .await
            .unwrap(),
        );
        InstanceManager::start(InstanceManagerOptions {
            store,
            root,
            secrets,
            config: LiveConfig::new(Arc::new(config)),
            host: host.clone(),
            agent_lock: Arc::default(),
        })
        .await
        .unwrap()
    }

    async fn add(manager: &InstanceManager<FakeHost>, plugin: &str, name: &str) {
        manager
            .add(
                plugin,
                name,
                Settings {
                    values: serde_json::json!({}),
                    ..Settings::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }

    /// A host that remembers a failure (a plugin that can't be asked) is told to forget it when an
    /// admin restarts an instance, before the instance is started again, so the restart asks the
    /// plugin again and doesn't wait for the host's own memory to run out.
    #[tokio::test]
    async fn restarting_an_instance_makes_its_host_forget_a_failure_before_it_starts_again() {
        let host = Arc::new(FakeHost::new(&["p", "q"], Vec::new()));
        let (_dir, manager) = start(&host).await;
        add(&manager, "p", "one").await;
        add(&manager, "q", "two").await;
        // Adding is not a retry: nothing failed.
        assert_eq!(
            host.calls(),
            ["refresh:p", "start:one", "refresh:q", "start:two"]
        );

        host.clear_calls();
        manager.restart("one").await.unwrap();
        assert_eq!(host.calls(), ["retry:p", "refresh:p", "start:one"]);

        // An instance that doesn't exist retries nothing.
        host.clear_calls();
        let error = manager.restart("nope").await.unwrap_err();
        assert!(matches!(error, InstanceError::NotFound), "{error}");
        assert_eq!(host.calls(), Vec::<String>::new());
    }

    /// Restarting a plugin's instances forgets its failure once, ahead of all of them, and not
    /// that of another plugin.
    #[tokio::test]
    async fn restarting_a_plugin_makes_its_host_forget_a_failure_once_before_every_instance() {
        let host = Arc::new(FakeHost::new(&["p", "q"], Vec::new()));
        let (_dir, manager) = start(&host).await;
        add(&manager, "p", "a").await;
        add(&manager, "p", "b").await;
        add(&manager, "q", "c").await;

        host.clear_calls();
        let views = manager.restart_plugin("p").await.unwrap();
        assert_eq!(views.len(), 2);
        assert_eq!(
            host.calls(),
            ["retry:p", "refresh:p", "start:a", "refresh:p", "start:b"]
        );
    }

    /// The instances of a plugin whose host can't run them yet are left out of the start, show as
    /// starting, and start when the host says it is ready, once.
    #[tokio::test]
    async fn instances_that_start_later_wait_for_start_deferred_and_start_once() {
        let before = Arc::new(FakeHost::new(&["p", "q"], Vec::new()));
        let (dir, manager) = start(&before).await;
        add(&manager, "p", "a").await;
        add(&manager, "q", "b").await;
        manager
            .owned_by(&user("alice"))
            .add(
                "p",
                "mine",
                Settings {
                    values: serde_json::json!({}),
                    ..Settings::default()
                },
            )
            .await
            .unwrap();
        drop(manager);

        let host = Arc::new(FakeHost::new(&["p", "q"], Vec::new()));
        host.start_later("p");
        let manager = start_in(dir.path(), &host).await;
        // `q` starts at once, and `p` waits, with the host told so.
        let calls = host.calls();
        assert!(calls.contains(&"start:b".to_owned()), "{calls:?}");
        assert!(
            !calls.iter().any(|call| call.starts_with("start:a")),
            "{calls:?}"
        );
        assert!(!calls.contains(&"start:alice/mine".to_owned()), "{calls:?}");
        assert!(calls.contains(&"deferred:a".to_owned()), "{calls:?}");
        assert!(
            calls.contains(&"deferred:alice/mine".to_owned()),
            "{calls:?}"
        );
        assert!(!calls.contains(&"deferred:b".to_owned()), "{calls:?}");
        assert_eq!(
            manager.get("a").await.unwrap().status,
            InstanceStatus::Starting
        );
        assert_eq!(
            manager.get("b").await.unwrap().status,
            InstanceStatus::Running
        );

        host.release();
        host.clear_calls();
        manager.start_deferred().await;
        let calls = host.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("start:"))
                .count(),
            2,
            "{calls:?}"
        );
        assert!(calls.contains(&"start:a".to_owned()), "{calls:?}");
        assert!(calls.contains(&"start:alice/mine".to_owned()), "{calls:?}");
        assert!(!calls.contains(&"start:b".to_owned()), "{calls:?}");
        assert_eq!(
            manager.get("a").await.unwrap().status,
            InstanceStatus::Running
        );

        // Nothing waits any more.
        host.clear_calls();
        manager.start_deferred().await;
        assert_eq!(host.calls(), Vec::<String>::new());
    }

    /// A user's instance whose owner is disabled when the host isn't ready is disabled at once,
    /// not shown as starting. One that waits for the host isn't started or stopped by a change of
    /// its owner, but when the host is ready, and then only if the owner can be served. A
    /// disabled owner who is enabled before the host is ready gets the instance when it is.
    #[tokio::test]
    async fn a_users_instance_that_waits_for_the_host_follows_its_owner_once_the_host_is_ready() {
        let empty = || Settings {
            values: serde_json::json!({}),
            ..Settings::default()
        };
        let before = Arc::new(FakeHost::new(&["p"], Vec::new()));
        let (dir, manager) = start(&before).await;
        let (alice, bob) = (user("alice"), user("bob"));
        for owner in [&alice, &bob] {
            manager
                .owned_by(owner)
                .add("p", "mine", empty())
                .await
                .unwrap();
        }
        drop(manager);

        let host = Arc::new(FakeHost::new(&["p"], Vec::new()));
        host.start_later("p");
        host.set_owner_unavailable(&alice, true);
        let manager = start_in(dir.path(), &host).await;
        let calls = host.calls();
        assert!(
            calls.contains(&"disabled:alice/mine".to_owned()),
            "{calls:?}"
        );
        assert!(
            !calls.contains(&"deferred:alice/mine".to_owned()),
            "{calls:?}"
        );
        assert!(calls.contains(&"deferred:bob/mine".to_owned()), "{calls:?}");
        let status = |owner: &doozers_types::UserId| {
            let manager = manager.clone();
            let owner = owner.clone();
            async move { manager.owned_by(&owner).get("mine").await.unwrap().status }
        };
        assert_eq!(
            status(&alice).await,
            InstanceStatus::Disabled("its owner is disabled".to_owned())
        );
        assert_eq!(status(&bob).await, InstanceStatus::Starting);

        // Alice is served now and Bob isn't, and nothing changes before the host is ready.
        host.set_owner_unavailable(&alice, false);
        host.set_owner_unavailable(&bob, true);
        host.clear_calls();
        manager.sync_owners().await.unwrap();
        assert_eq!(host.calls(), Vec::<String>::new());
        assert_eq!(status(&bob).await, InstanceStatus::Starting);

        host.release();
        host.clear_calls();
        manager.start_deferred().await;
        let calls = host.calls();
        assert!(calls.contains(&"start:alice/mine".to_owned()), "{calls:?}");
        assert!(!calls.contains(&"start:bob/mine".to_owned()), "{calls:?}");
        assert_eq!(status(&alice).await, InstanceStatus::Running);
        assert_eq!(
            status(&bob).await,
            InstanceStatus::Disabled("its owner is disabled".to_owned())
        );
    }

    /// A user's instance that an admin disabled isn't left to wait for the host: it is disabled at
    /// once, with the reason, and the host doesn't start it when it is ready.
    #[tokio::test]
    async fn an_instance_an_admin_disabled_is_not_shown_as_starting_while_the_host_waits() {
        let empty = || Settings {
            values: serde_json::json!({}),
            ..Settings::default()
        };
        let before = Arc::new(FakeHost::new(&["p"], Vec::new()));
        let (dir, manager) = start(&before).await;
        let alice = user("alice");
        let owned = manager.owned_by(&alice);
        owned.add("p", "off", empty()).await.unwrap();
        owned.add("p", "on", empty()).await.unwrap();
        owned.set_admin_disabled("off", true).await.unwrap();
        drop(manager);

        let host = Arc::new(FakeHost::new(&["p"], Vec::new()));
        host.start_later("p");
        let manager = start_in(dir.path(), &host).await;
        let calls = host.calls();
        assert!(
            calls.contains(&"disabled:alice/off".to_owned()),
            "{calls:?}"
        );
        assert!(
            !calls.contains(&"deferred:alice/off".to_owned()),
            "{calls:?}"
        );
        assert!(calls.contains(&"deferred:alice/on".to_owned()), "{calls:?}");
        let owned = manager.owned_by(&alice);
        assert_eq!(
            owned.get("off").await.unwrap().status,
            InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
        );
        assert_eq!(
            owned.get("on").await.unwrap().status,
            InstanceStatus::Starting
        );

        host.release();
        host.clear_calls();
        manager.start_deferred().await;
        let calls = host.calls();
        assert!(calls.contains(&"start:alice/on".to_owned()), "{calls:?}");
        assert!(!calls.contains(&"start:alice/off".to_owned()), "{calls:?}");
    }

    /// An instance that can't start when its turn comes is disabled with the reason, as at
    /// start, and one that was removed while it waited isn't started.
    #[tokio::test]
    async fn a_deferred_instance_that_cannot_start_is_disabled_and_a_removed_one_is_skipped() {
        let before = Arc::new(FakeHost::new(&["p"], Vec::new()));
        let (dir, manager) = start(&before).await;
        add(&manager, "p", "bad").await;
        add(&manager, "p", "gone").await;
        add(&manager, "p", "fine").await;
        drop(manager);

        let host = Arc::new(FakeHost::new(&["p"], Vec::new()));
        host.start_later("p");
        host.refuse_to_start("bad");
        let manager = start_in(dir.path(), &host).await;
        manager.remove("gone").await.unwrap();

        host.release();
        host.clear_calls();
        manager.start_deferred().await;
        let calls = host.calls();
        assert!(calls.contains(&"start:bad".to_owned()), "{calls:?}");
        assert!(calls.contains(&"start:fine".to_owned()), "{calls:?}");
        assert!(!calls.contains(&"start:gone".to_owned()), "{calls:?}");
        assert!(calls.contains(&"disabled:bad".to_owned()), "{calls:?}");
        assert_eq!(
            manager.get("bad").await.unwrap().status,
            InstanceStatus::Disabled("it cannot start".to_owned())
        );
        assert_eq!(
            manager.get("fine").await.unwrap().status,
            InstanceStatus::Running
        );
    }

    fn user(name: &str) -> doozers_types::UserId {
        doozers_types::UserId::new(name).unwrap()
    }

    fn token(value: &str) -> Settings {
        Settings {
            values: serde_json::json!({ "token": value }),
            ..Settings::default()
        }
    }

    fn with_token() -> Arc<FakeHost> {
        Arc::new(FakeHost::new(
            &["p"],
            vec![InstanceField::string("token").secret()],
        ))
    }

    /// A user's instance and the global one of the same name are two instances: each list shows
    /// its own, each is changed by its own name, and the host is told whose it starts.
    #[tokio::test]
    async fn a_users_instance_and_a_global_one_can_share_a_name() {
        let host = with_token();
        let (_dir, manager) = start(&host).await;
        let (alice, bob) = (user("alice"), user("bob"));
        manager.add("p", "ollama", token("g")).await.unwrap();
        let mine = manager
            .owned_by(&alice)
            .add("p", "Ollama", token("a"))
            .await
            .unwrap();
        manager
            .owned_by(&bob)
            .add("p", "ollama", token("b"))
            .await
            .unwrap();
        assert_eq!(mine.owner, Some(alice.clone()));

        let names = |views: Vec<crate::instances::InstanceView>| {
            views
                .into_iter()
                .map(|v| (v.name, v.owner))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(manager.list().await.unwrap()),
            [("ollama".to_owned(), None)]
        );
        assert_eq!(
            names(manager.owned_by(&alice).list().await.unwrap()),
            [("Ollama".to_owned(), Some(alice.clone()))]
        );
        assert_eq!(
            host.calls(),
            [
                "refresh:p",
                "start:ollama",
                "refresh:p",
                "start:alice/Ollama",
                "refresh:p",
                "start:bob/ollama"
            ]
        );

        // Names are found among the owner's own, ignoring case, and nobody else's.
        assert_eq!(
            manager.owned_by(&alice).get("OLLAMA").await.unwrap().id,
            mine.id
        );
        assert_ne!(manager.get("ollama").await.unwrap().id, mine.id);
        let carol = user("carol");
        let error = manager.owned_by(&carol).get("ollama").await.unwrap_err();
        assert!(matches!(error, InstanceError::NotFound), "{error}");
        // Two of one owner's can't share a name.
        let error = manager
            .owned_by(&alice)
            .add("p", "ollama", token("x"))
            .await
            .unwrap_err();
        assert!(matches!(error, InstanceError::Exists), "{error}");

        // A change reaches the one it names.
        host.clear_calls();
        manager.owned_by(&bob).restart("ollama").await.unwrap();
        assert_eq!(host.calls(), ["retry:p", "refresh:p", "start:bob/ollama"]);
        manager.owned_by(&bob).remove("ollama").await.unwrap();
        assert_eq!(manager.list().await.unwrap().len(), 1);
        assert_eq!(manager.owned_by(&alice).list().await.unwrap().len(), 1);
    }

    /// A user's secrets are in the user's own space, and removing the instance deletes them
    /// there and leaves the global instance's.
    #[tokio::test]
    async fn a_users_secrets_are_kept_in_their_space_and_deleted_with_the_instance() {
        let host = with_token();
        let (_dir, manager) = start(&host).await;
        let alice = user("alice");
        let global = manager.add("p", "ollama", token("g")).await.unwrap();
        let mine = manager
            .owned_by(&alice)
            .add("p", "ollama", token("a"))
            .await
            .unwrap();
        let path = |text: &str| crate::secrets::SecretPath::new(text).unwrap();
        let secrets = &manager.secrets;
        let own = path(&format!("users/alice/instances/{}/token", mine.id));
        let shared = path(&format!("instances/{}/token", global.id));
        assert_eq!(secrets.get(&own).await.unwrap().unwrap().expose(), "a");
        assert_eq!(secrets.get(&shared).await.unwrap().unwrap().expose(), "g");
        assert!(mine.secrets_set.contains("token"));

        // An edit that leaves the box blank keeps it; a typed value replaces it.
        manager
            .owned_by(&alice)
            .update("ollama", token(""), None)
            .await
            .unwrap();
        assert_eq!(secrets.get(&own).await.unwrap().unwrap().expose(), "a");
        manager
            .owned_by(&alice)
            .update("ollama", token("a2"), None)
            .await
            .unwrap();
        assert_eq!(secrets.get(&own).await.unwrap().unwrap().expose(), "a2");

        manager.owned_by(&alice).remove("ollama").await.unwrap();
        assert!(secrets.get(&own).await.unwrap().is_none());
        assert_eq!(secrets.get(&shared).await.unwrap().unwrap().expose(), "g");
    }

    /// A user's instance is renamed among the names of its owner only.
    #[tokio::test]
    async fn a_users_instance_is_renamed_among_the_names_of_its_owner() {
        let host = with_token();
        let (_dir, manager) = start(&host).await;
        let alice = user("alice");
        let mine = manager.owned_by(&alice);
        manager.add("p", "taken", token("g")).await.unwrap();
        mine.add("p", "one", token("a")).await.unwrap();
        mine.add("p", "two", token("a")).await.unwrap();

        let error = mine.rename("one", "TWO").await.unwrap_err();
        assert!(matches!(error, InstanceError::Exists), "{error}");
        // The global instance's name is no obstacle.
        host.clear_calls();
        let renamed = mine.rename("one", "taken").await.unwrap();
        assert_eq!(renamed.view.name, "taken");
        assert_eq!(renamed.from, "one");
        assert_eq!(
            host.calls(),
            ["stop:alice/one", "refresh:p", "start:alice/taken"]
        );
        assert_eq!(mine.get("taken").await.unwrap().id, renamed.view.id);
        assert_ne!(manager.get("taken").await.unwrap().id, renamed.view.id);
        assert!(matches!(
            mine.get("one").await.unwrap_err(),
            InstanceError::NotFound
        ));
    }

    /// Restarting a plugin restarts every instance of it, a user's included, and names only the
    /// global ones.
    #[tokio::test]
    async fn restarting_a_plugin_restarts_users_instances_without_naming_them() {
        let host = with_token();
        let (_dir, manager) = start(&host).await;
        manager.add("p", "g", token("g")).await.unwrap();
        manager
            .owned_by(&user("alice"))
            .add("p", "mine", token("a"))
            .await
            .unwrap();
        host.clear_calls();
        let views = manager.restart_plugin("p").await.unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].name, "g");
        assert!(host.calls().contains(&"start:alice/mine".to_owned()));
    }

    /// A kind whose instances a user's agents can't use refuses one for a user.
    #[tokio::test]
    async fn a_kind_that_cannot_belong_to_a_user_refuses_an_owner() {
        let host = Arc::new(FakeHost::new(&["p"], Vec::new()).without_user_instances());
        let (_dir, manager) = start(&host).await;
        let error = manager
            .owned_by(&user("alice"))
            .add("p", "x", Settings::default())
            .await
            .unwrap_err();
        assert!(matches!(error, InstanceError::Refused { .. }), "{error}");
        assert!(manager.list().await.unwrap().is_empty());
        assert!(manager.owned_rows(&user("alice")).await.unwrap().is_empty());
    }

    /// A stored row with an owner, for a kind that can't have them, is disabled without being
    /// started, and its host isn't told about it: the host would take it for the global instance
    /// of that name.
    #[tokio::test]
    async fn a_stored_row_with_an_owner_is_disabled_for_a_kind_without_user_instances() {
        let host = Arc::new(FakeHost::new(&["p"], Vec::new()).without_user_instances());
        let (_dir, manager) = start(&host).await;
        let alice = user("alice");
        manager
            .store
            .instance_create_owned(
                Kind::Channel,
                &alice,
                "x",
                "p",
                &serde_json::json!({}),
                doozers_types::Timestamp::now(),
            )
            .await
            .unwrap();
        host.clear_calls();
        manager.restart_plugin("p").await.unwrap();
        assert_eq!(host.calls(), ["retry:p"]);
        let view = manager.owned_by(&alice).get("x").await.unwrap();
        assert!(
            matches!(view.status, InstanceStatus::Disabled(_)),
            "{:?}",
            view.status
        );
    }

    /// An instance whose owner can't be served doesn't start, is shown disabled with the reason,
    /// and starts when the reason is gone; an instance of another owner or a global one is
    /// left alone.
    #[tokio::test]
    async fn a_users_instances_stop_and_start_with_their_owner() {
        let host = with_token();
        let (_dir, manager) = start(&host).await;
        let (alice, bob) = (user("alice"), user("bob"));
        manager.add("p", "g", token("g")).await.unwrap();
        manager
            .owned_by(&alice)
            .add("p", "mine", token("a"))
            .await
            .unwrap();
        manager
            .owned_by(&bob)
            .add("p", "mine", token("b"))
            .await
            .unwrap();

        // Nothing changed: nothing is touched.
        host.clear_calls();
        manager.sync_owners().await.unwrap();
        assert_eq!(host.calls(), Vec::<String>::new());

        // The owner is disabled: only their instance stops, and says why.
        host.set_owner_unavailable(&alice, true);
        manager.sync_owners().await.unwrap();
        assert_eq!(host.calls(), ["disabled:alice/mine"]);
        let view = manager.owned_by(&alice).get("mine").await.unwrap();
        assert_eq!(
            view.status,
            InstanceStatus::Disabled("its owner is disabled".to_owned())
        );
        // Asking again changes nothing, and an admin's restart of the plugin doesn't start it.
        host.clear_calls();
        manager.sync_owners().await.unwrap();
        assert_eq!(host.calls(), Vec::<String>::new());
        manager.restart_plugin("p").await.unwrap();
        assert!(!host.calls().contains(&"start:alice/mine".to_owned()));

        // The owner is enabled: it starts again.
        host.set_owner_unavailable(&alice, false);
        host.clear_calls();
        manager.sync_owners().await.unwrap();
        assert_eq!(host.calls(), ["refresh:p", "start:alice/mine"]);
        let view = manager.owned_by(&alice).get("mine").await.unwrap();
        assert_eq!(view.status, InstanceStatus::Running);
    }

    /// Waits until the host has been asked `count` times for what waits on the network.
    async fn until_checked(host: &FakeHost, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while host.saved_checks() < count {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the manager never asked");
    }

    /// What waits on the network is checked before the lock, so an add that waits for it doesn't
    /// hold up another change.
    #[tokio::test]
    async fn an_add_that_waits_on_the_network_does_not_hold_the_lock() {
        let host = with_token();
        let gate = host.hold_check_saved("slow");
        let (_dir, manager) = start(&host).await;
        let slow = tokio::spawn({
            let manager = manager.clone();
            async move { manager.add("p", "slow", token("a")).await }
        });
        until_checked(&host, 1).await;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            manager.add("p", "quick", token("b")),
        )
        .await
        .expect("the add waited behind the other's lookup")
        .unwrap();
        assert!(!slow.is_finished());
        gate.notify_one();
        slow.await.unwrap().unwrap();
        assert_eq!(manager.list().await.unwrap().len(), 2);
    }

    /// An edit that waits on the network doesn't hold the lock either. If the instance changed
    /// meanwhile, the edit is stale.
    #[tokio::test]
    async fn an_edit_that_waits_on_the_network_is_stale_if_the_instance_changed_meanwhile() {
        let host = with_token();
        let (_dir, manager) = start(&host).await;
        manager.add("p", "one", token("a")).await.unwrap();
        let gate = host.hold_check_saved("one");
        let slow = tokio::spawn({
            let manager = manager.clone();
            async move { manager.update("one", token("b"), None).await }
        });
        until_checked(&host, 2).await;
        manager.update("one", token("c"), None).await.unwrap();
        gate.notify_one();
        let error = slow.await.unwrap().unwrap_err();
        assert!(matches!(error, InstanceError::Stale), "{error}");
    }

    /// An instance the host's check refuses is stored and shown disabled with the reason, without
    /// being started. Starting it again makes no such check.
    #[tokio::test]
    async fn an_instance_that_fails_the_check_on_the_network_is_stored_disabled() {
        let host = with_token();
        host.refuse_check_saved("far");
        let (_dir, manager) = start(&host).await;
        let view = manager.add("p", "far", token("a")).await.unwrap();
        assert_eq!(
            view.status,
            InstanceStatus::Disabled("it cannot be reached".to_owned())
        );
        assert_eq!(host.calls(), ["refresh:p", "disabled:far"]);
        assert_eq!(host.saved_checks(), 1);

        // A start doesn't look again.
        host.clear_calls();
        manager.restart("far").await.unwrap();
        assert_eq!(host.calls(), ["retry:p", "refresh:p", "start:far"]);
        manager.restart_plugin("p").await.unwrap();
        assert_eq!(host.saved_checks(), 1);
    }
}

//! An [`InstanceHost`] for tests that records what the manager asks of it, so a test can check the
//! hooks a host has ([`refresh`](InstanceHost::refresh), [`retry`](InstanceHost::retry)) without a
//! real kind of instance behind them.

use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use doozers_store::InstanceId;
use doozers_types::{InstanceField, Kind};

use super::{Candidate, InstanceHost, Rewrite};
use crate::config::InstanceName;

/// A host of channel instances whose plugins are named by the test, which all declare the same
/// fields.
pub(crate) struct FakeHost {
    plugins: Vec<String>,
    fields: Vec<InstanceField>,
    calls: Mutex<Vec<String>>,
}

impl FakeHost {
    /// A host of `plugins` (by name), each with `fields`.
    pub(crate) fn new(plugins: &[&str], fields: Vec<InstanceField>) -> Self {
        Self {
            plugins: plugins.iter().map(|plugin| (*plugin).to_owned()).collect(),
            fields,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls_mut(&self) -> MutexGuard<'_, Vec<String>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, call: String) {
        self.calls_mut().push(call);
    }

    /// What the manager asked, in order, as `hook:argument`: `refresh:<plugin>`,
    /// `retry:<plugin>`, `start:<name>`, `stop:<name>`, `disabled:<name>`.
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls_mut().clone()
    }

    /// Forgets the calls so far.
    pub(crate) fn clear_calls(&self) {
        self.calls_mut().clear();
    }
}

#[async_trait]
impl InstanceHost for FakeHost {
    fn kind(&self) -> Kind {
        Kind::Channel
    }

    fn plugins(&self) -> Vec<String> {
        self.plugins.clone()
    }

    async fn refresh(&self, plugin: &str) {
        self.record(format!("refresh:{plugin}"));
    }

    fn retry(&self, plugin: &str) {
        self.record(format!("retry:{plugin}"));
    }

    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        if self.plugins.iter().any(|known| known == plugin) {
            Ok(self.fields.clone())
        } else {
            Err(format!("there is no plugin `{plugin}`"))
        }
    }

    fn check(&self, _: &Candidate) -> Result<(), String> {
        Ok(())
    }

    async fn start(&self, _: InstanceId, candidate: &Candidate) -> Result<(), String> {
        self.record(format!("start:{}", candidate.name));
        Ok(())
    }

    async fn stop(&self, _: InstanceId, name: &InstanceName) {
        self.record(format!("stop:{name}"));
    }

    async fn disabled(&self, _: InstanceId, name: &InstanceName, _: &str) {
        self.record(format!("disabled:{name}"));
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
    use crate::instances::{InstanceError, InstanceManager, InstanceManagerOptions, Settings};
    use crate::paths::DataRoot;
    use crate::secrets::{KeyFile, LocalSecrets};
    use crate::sessions::SystemClock;

    async fn start(host: &Arc<FakeHost>) -> (tempfile::TempDir, Arc<InstanceManager<FakeHost>>) {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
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
        let manager = InstanceManager::start(InstanceManagerOptions {
            store,
            root,
            secrets,
            config: LiveConfig::new(Arc::new(config)),
            host: host.clone(),
            agent_lock: Arc::default(),
        })
        .await
        .unwrap();
        (dir, manager)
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
}

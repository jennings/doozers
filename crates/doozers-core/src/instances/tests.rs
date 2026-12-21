//! The instance manager with the provider host: instances reach the store, the secret store, and
//! the registry together, a refused change leaves all three as they were, and an instance whose
//! plugin is gone or whose settings stopped validating is disabled with the reason.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use doozers_store::{Access, Store};
use doozers_types::{Kind, MediaRef, Timestamp};
use serde_json::{Value, json};

use super::{
    ADMIN_DISABLED, AdminInstances, AgentRewritten, InstanceError, InstanceManager,
    InstanceManagerOptions, InstanceStatus, Settings,
};
use crate::config::{Config, LoadOptions};
use crate::paths::DataRoot;
use crate::providers::{MediaSource, ProviderHost};
use crate::registry::{Registry, RegistryError};
use crate::secrets::{KeyFile, LocalSecrets, SecretPath, SecretProvider};
use crate::sessions::SystemClock;

type Manager = InstanceManager<ProviderHost>;

struct NoMedia;

#[async_trait]
impl MediaSource for NoMedia {
    async fn read(&self, media: &MediaRef) -> doozers_types::Result<Bytes> {
        Err(doozers_types::Error::NotFound(media.id.to_string()))
    }
}

/// A data root, a database, and a secret store, with registries and managers started over them
/// for the `doozers.toml` each is given.
struct Fixture {
    _dir: tempfile::TempDir,
    root: DataRoot,
    store: Store,
    secrets: Arc<dyn SecretProvider>,
    registry: Arc<Registry>,
    manager: Arc<Manager>,
}

const OLLAMA_PLUGIN: &str = "[provider.ollama]\ncomponent = \"openai\"\n";

impl Fixture {
    async fn start(extra: &str) -> Self {
        Self::start_with_agents(extra, &[]).await
    }

    /// [`start`](Self::start) with the agents `(id, agent.toml)`, loaded with the configuration.
    async fn start_with_agents(extra: &str, agents: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        let store = Store::open(root.database_file()).await.unwrap();
        let secrets: Arc<dyn SecretProvider> = Arc::new(
            LocalSecrets::open(
                store.clone(),
                &KeyFile::new(&root, &root.secret_key_file()),
                Arc::new(SystemClock),
            )
            .await
            .unwrap(),
        );
        for (id, toml) in agents {
            let agent = root.agents_dir().join(id);
            std::fs::create_dir_all(&agent).unwrap();
            std::fs::write(agent.join("agent.toml"), toml).unwrap();
        }
        let (registry, manager) = over(&root, &store, &secrets, extra).await;
        Self {
            _dir: dir,
            root,
            store,
            secrets,
            registry,
            manager,
        }
    }

    /// A new registry and manager over the same data, as after a restart with another
    /// `doozers.toml`.
    async fn restart(&mut self, extra: &str) {
        let (registry, manager) = over(&self.root, &self.store, &self.secrets, extra).await;
        self.registry = registry;
        self.manager = manager;
    }

    async fn secret(&self, path: &str) -> Option<String> {
        self.secrets
            .get(&SecretPath::new(path).unwrap())
            .await
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    fn resolve(&self, model: &str) -> Result<crate::registry::ResolvedModel, RegistryError> {
        self.registry.resolve_model(None, &model.parse().unwrap())
    }
}

async fn over(
    root: &DataRoot,
    store: &Store,
    secrets: &Arc<dyn SecretProvider>,
    extra: &str,
) -> (Arc<Registry>, Arc<Manager>) {
    std::fs::write(
        root.config_file(),
        format!("[owner]\nidentities = [\"web:owner\"]\n{extra}"),
    )
    .unwrap();
    let config = Config::load_with(
        root,
        &LoadOptions {
            env: &|_| None,
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let registry = Arc::new(Registry::new(root.clone(), Arc::new(config)));
    // The users whose instances the tests keep: an instance of a user who doesn't exist isn't
    // started.
    registry.users().set(
        ["ann", "bob"]
            .map(|id| crate::users::User::member(id, &[]))
            .into(),
    );
    let manager = InstanceManager::start(InstanceManagerOptions {
        store: store.clone(),
        root: root.clone(),
        secrets: secrets.clone(),
        config: registry.live_config().clone(),
        host: Arc::new(ProviderHost::new(registry.clone(), Arc::new(NoMedia))),
        agent_lock: Arc::new(tokio::sync::Mutex::new(())),
    })
    .await
    .unwrap();
    (registry, manager)
}

fn settings(values: Value) -> Settings {
    Settings {
        values,
        clear: BTreeSet::new(),
    }
}

fn clearing(values: Value, keys: &[&str]) -> Settings {
    Settings {
        values,
        clear: keys.iter().map(|key| (*key).to_owned()).collect(),
    }
}

fn invalid(error: InstanceError) -> (String, String) {
    match error {
        InstanceError::Invalid { key, reason } => (key, reason),
        other => panic!("not a refusal of the settings: {other}"),
    }
}

#[tokio::test]
async fn adding_a_provider_stores_it_keeps_its_secret_apart_and_registers_it() {
    let fixture = Fixture::start("").await;
    let view = fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-ant-1", "max_tokens": 2048 })),
        )
        .await
        .unwrap();
    assert_eq!(
        (view.name.as_str(), view.plugin.as_str()),
        ("claude", "anthropic")
    );
    assert_eq!(view.status, InstanceStatus::Running);
    // The row has the settings, but not the secret, which is in the secret store under its id.
    assert_eq!(view.settings, json!({ "max_tokens": 2048 }));
    assert_eq!(view.secrets_set, BTreeSet::from(["api_key".to_owned()]));
    assert_eq!(
        fixture
            .secret(&format!("instances/{}/api_key", view.id))
            .await,
        Some("sk-ant-1".to_owned())
    );
    let row = fixture
        .store
        .instance_by_id(view.id)
        .await
        .unwrap()
        .unwrap();
    assert!(!row.settings.to_string().contains("sk-ant-1"));

    // Running: models on it resolve, with the settings (and secret) it was built from.
    let model = fixture.resolve("claude/claude-haiku-5-5").unwrap();
    let built = model
        .settings
        .clone()
        .expect("registered with its settings");
    assert_eq!(built.component, "anthropic");
    assert_eq!(built.config.to_json()["api_key"], "sk-ant-1");
    assert_eq!(model.scrub("bad key sk-ant-1"), "bad key <redacted>");
    assert_eq!(fixture.manager.list().await.unwrap(), [view]);
}

#[tokio::test]
async fn a_change_is_refused_with_its_key_and_nothing_is_stored() {
    let fixture = Fixture::start(OLLAMA_PLUGIN).await;
    let add = |plugin: &'static str, name: &'static str, values: Value| {
        let manager = fixture.manager.clone();
        async move {
            manager
                .add(plugin, name, settings(values))
                .await
                .unwrap_err()
        }
    };
    // A required setting, a value of the wrong type, and a key the plugin doesn't have.
    assert_eq!(
        invalid(add("anthropic", "a", json!({})).await),
        ("api_key".to_owned(), "is required".to_owned())
    );
    let (key, reason) = invalid(
        add(
            "anthropic",
            "a",
            json!({ "api_key": "k", "max_tokens": "x" }),
        )
        .await,
    );
    assert_eq!(key, "max_tokens");
    assert!(reason.contains("whole number"), "{reason}");
    let (key, _) = invalid(add("openai", "o", json!({ "nope": 1 })).await);
    assert_eq!(key, "nope");
    // The plugin's own check, which is not a field's type: a model setting out of range. The key
    // is the setting the plugin keeps itself, so a form can place the reason.
    let (key, reason) = invalid(
        add(
            "openai",
            "o",
            json!({ "models": { "m": { "max_tokens": 0 } } }),
        )
        .await,
    );
    assert_eq!(key, "models");
    assert!(reason.contains("models.m.max_tokens"), "{reason}");
    // The name and the plugin.
    for name in ["bad name", "new", "NEW", "a/b", ""] {
        let (key, _) = invalid(add("openai", name, json!({})).await);
        assert_eq!(key, "", "{name:?}");
    }
    let (_, reason) = invalid(add("nonesuch", "x", json!({})).await);
    assert!(reason.contains("no provider plugin `nonesuch`"), "{reason}");

    assert!(fixture.manager.list().await.unwrap().is_empty());
    assert!(
        fixture
            .store
            .managed_instances(Kind::Provider)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(fixture.registry.providers().is_empty());
    assert!(fixture.secrets.list(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn names_are_unique_among_providers_ignoring_case_and_a_plugin_table_names_an_instance_of_nothing()
 {
    let fixture = Fixture::start(OLLAMA_PLUGIN).await;
    // `[provider.ollama]` defines a plugin; it isn't an instance.
    assert!(fixture.manager.list().await.unwrap().is_empty());
    assert_eq!(fixture.manager.plugins(), ["anthropic", "ollama", "openai"]);
    fixture
        .manager
        .add(
            "ollama",
            "Local",
            settings(json!({ "base_url": "http://localhost:11434/v1" })),
        )
        .await
        .unwrap();
    let err = fixture
        .manager
        .add("openai", "LOCAL", settings(json!({})))
        .await
        .unwrap_err();
    assert!(matches!(err, InstanceError::Exists), "{err}");
    // Found by any case.
    assert_eq!(fixture.manager.get("local").await.unwrap().name, "Local");
    assert!(matches!(
        fixture.manager.get("other").await.unwrap_err(),
        InstanceError::NotFound
    ));
}

#[tokio::test]
async fn an_edit_replaces_the_running_provider_and_keeps_a_secret_it_leaves_blank() {
    let fixture = Fixture::start("").await;
    let added = fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap();
    let before = fixture.resolve("claude/m").unwrap();
    let path = format!("instances/{}/api_key", added.id);

    let edited = fixture
        .manager
        .update(
            "claude",
            settings(json!({ "api_key": "", "max_tokens": 99 })),
            Some(added.updated_at),
        )
        .await
        .unwrap();
    assert_eq!(edited.settings, json!({ "max_tokens": 99 }));
    assert!(edited.updated_at > added.updated_at);
    assert_eq!(fixture.secret(&path).await, Some("sk-1".to_owned()));
    // A new registration, with the new settings.
    let after = fixture.resolve("claude/m").unwrap();
    assert!(after.generation > before.generation);
    assert_eq!(after.settings.unwrap().config.to_json()["max_tokens"], 99);

    // A typed secret replaces the stored one.
    fixture
        .manager
        .update("claude", settings(json!({ "api_key": "sk-2" })), None)
        .await
        .unwrap();
    assert_eq!(fixture.secret(&path).await, Some("sk-2".to_owned()));
    assert_eq!(
        fixture
            .resolve("claude/m")
            .unwrap()
            .settings
            .unwrap()
            .config
            .to_json()["api_key"],
        "sk-2"
    );
}

#[tokio::test]
async fn a_secret_can_be_cleared_unless_the_field_is_required() {
    let fixture = Fixture::start("").await;
    let view = fixture
        .manager
        .add(
            "openai",
            "gateway",
            settings(json!({ "api_key": "k", "headers": { "X-Title": "Doozers" } })),
        )
        .await
        .unwrap();
    assert_eq!(
        view.secrets_set,
        BTreeSet::from(["api_key".to_owned(), "headers".to_owned()])
    );
    let headers = format!("instances/{}/headers", view.id);
    assert_eq!(
        fixture.secret(&headers).await,
        Some(r#"{"X-Title":"Doozers"}"#.to_owned())
    );

    let cleared = fixture
        .manager
        .update("gateway", clearing(json!({}), &["headers"]), None)
        .await
        .unwrap();
    assert_eq!(cleared.secrets_set, BTreeSet::from(["api_key".to_owned()]));
    assert_eq!(fixture.secret(&headers).await, None);

    // A required secret can't be cleared: nothing changes.
    let claude = fixture
        .manager
        .add("anthropic", "claude", settings(json!({ "api_key": "sk" })))
        .await
        .unwrap();
    let (key, _) = invalid(
        fixture
            .manager
            .update("claude", clearing(json!({}), &["api_key"]), None)
            .await
            .unwrap_err(),
    );
    assert_eq!(key, "api_key");
    assert_eq!(
        fixture
            .secret(&format!("instances/{}/api_key", claude.id))
            .await,
        Some("sk".to_owned())
    );
}

#[tokio::test]
async fn a_refused_or_stale_edit_changes_nothing() {
    let fixture = Fixture::start("").await;
    let added = fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap();
    let path = format!("instances/{}/api_key", added.id);
    let generation = fixture.resolve("claude/m").unwrap().generation;

    // The settings are refused: the new secret isn't stored either.
    let err = fixture
        .manager
        .update(
            "claude",
            settings(json!({ "api_key": "sk-2", "max_tokens": "many" })),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(invalid(err).0, "max_tokens");
    // The form was loaded before another change.
    let stale = fixture
        .manager
        .update(
            "claude",
            settings(json!({ "api_key": "sk-3" })),
            Some(Timestamp::from_second(1).unwrap()),
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, InstanceError::Stale), "{stale}");
    assert!(matches!(
        fixture
            .manager
            .update("other", settings(json!({})), None)
            .await
            .unwrap_err(),
        InstanceError::NotFound
    ));

    assert_eq!(fixture.secret(&path).await, Some("sk-1".to_owned()));
    let view = fixture.manager.get("claude").await.unwrap();
    assert_eq!(
        (view.settings, view.updated_at),
        (json!({}), added.updated_at)
    );
    assert_eq!(fixture.resolve("claude/m").unwrap().generation, generation);
}

#[tokio::test]
async fn removing_a_provider_deletes_its_secrets_keeps_a_tombstone_and_frees_the_name() {
    let fixture = Fixture::start("").await;
    let added = fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap();
    fixture.manager.remove("CLAUDE").await.unwrap();

    assert!(fixture.manager.list().await.unwrap().is_empty());
    assert!(matches!(
        fixture.manager.remove("claude").await.unwrap_err(),
        InstanceError::NotFound
    ));
    assert!(fixture.secrets.list(None).await.unwrap().is_empty());
    assert!(matches!(
        fixture.resolve("claude/m").unwrap_err(),
        RegistryError::UnknownProvider(_)
    ));
    // The row is a tombstone: it keeps its id and the name can be used again, by a new id.
    assert!(
        fixture
            .store
            .instance_by_id(added.id)
            .await
            .unwrap()
            .is_none()
    );
    let again = fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-9" })),
        )
        .await
        .unwrap();
    assert_ne!(again.id, added.id);
}

#[tokio::test]
async fn an_instance_whose_plugin_is_gone_is_disabled_and_comes_back_with_it() {
    let mut fixture = Fixture::start(OLLAMA_PLUGIN).await;
    let view = fixture
        .manager
        .add(
            "ollama",
            "local",
            settings(json!({ "base_url": "http://localhost:11434/v1", "api_key": "k" })),
        )
        .await
        .unwrap();

    // Restarted without the table: the plugin `ollama` doesn't exist.
    fixture.restart("").await;
    let disabled = fixture.manager.get("local").await.unwrap();
    let InstanceStatus::Disabled(reason) = &disabled.status else {
        panic!("{:?}", disabled.status);
    };
    assert!(reason.contains("no provider plugin `ollama`"), "{reason}");
    // Its values are kept, and what refers to it says why it doesn't run.
    assert_eq!(disabled.settings, view.settings);
    assert!(disabled.fields.is_empty());
    let err = fixture.resolve("local/qwen").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!("the provider `local` is disabled: {reason}")
    );
    assert_eq!(
        fixture
            .registry
            .model_problem(None, &"local/m".parse().unwrap()),
        Some(err.to_string())
    );
    // It can't be edited until its plugin is back, but an admin can delete it.
    let edit = fixture
        .manager
        .update("local", settings(json!({})), None)
        .await
        .unwrap_err();
    assert!(edit.to_string().contains("no provider plugin"), "{edit}");

    // Restored: running again, with its secret.
    fixture.restart(OLLAMA_PLUGIN).await;
    let back = fixture.manager.get("local").await.unwrap();
    assert_eq!(back.status, InstanceStatus::Running);
    let model = fixture.resolve("local/qwen").unwrap();
    assert_eq!(model.settings.unwrap().config.to_json()["api_key"], "k");

    fixture.restart("").await;
    fixture.manager.remove("local").await.unwrap();
    assert!(fixture.secrets.list(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_instance_whose_settings_stopped_validating_is_disabled_and_restart_tries_again() {
    let mut fixture = Fixture::start("").await;
    // A row the way an older version might have stored it: the setting is the wrong type now.
    let row = fixture
        .store
        .instance_create(
            Kind::Provider,
            "gateway",
            "openai",
            &json!({ "max_tokens": "lots" }),
            Timestamp::now(),
        )
        .await
        .unwrap();
    fixture.restart("").await;
    let view = fixture.manager.get("gateway").await.unwrap();
    let InstanceStatus::Disabled(reason) = &view.status else {
        panic!("{:?}", view.status);
    };
    assert!(
        reason.starts_with("max_tokens: must be a whole number"),
        "{reason}"
    );
    assert!(fixture.registry.providers().is_empty());

    // Fixed in the database (what an edit does), and restarted.
    fixture
        .store
        .instance_update(row.id, &json!({ "max_tokens": 10 }), None, Timestamp::now())
        .await
        .unwrap();
    let view = fixture.manager.restart("gateway").await.unwrap();
    assert_eq!(view.status, InstanceStatus::Running);
    assert!(fixture.resolve("gateway/m").is_ok());
}

#[tokio::test]
async fn the_models_of_a_provider_are_kept_in_its_settings_and_checked_by_its_parser() {
    let mut fixture = Fixture::start("").await;
    let models = json!({
        "qwen3:8b": { "context_window": 40960, "reasoning": true },
        "llava": { "media_types": ["image/png"] },
    });
    let view = fixture
        .manager
        .add(
            "openai",
            "ollama",
            settings(json!({ "base_url": "http://localhost:11434/v1", "models": models })),
        )
        .await
        .unwrap();
    // `models` isn't a declared field, and it doesn't disable the instance at startup.
    assert_eq!(view.settings["models"], models);
    assert_eq!(view.status, InstanceStatus::Running);
    fixture.restart("").await;
    assert_eq!(
        fixture.manager.get("ollama").await.unwrap().status,
        InstanceStatus::Running
    );
    let window = crate::providers::configured_context_window(
        &fixture
            .resolve("ollama/qwen3:8b")
            .unwrap()
            .settings
            .unwrap(),
        "qwen3:8b",
    );
    assert_eq!(window, Some(40960));
}

#[tokio::test]
async fn restarting_replaces_the_running_provider() {
    let fixture = Fixture::start("").await;
    fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap();
    let first = fixture.resolve("claude/m").unwrap();
    let view = fixture.manager.restart("claude").await.unwrap();
    assert_eq!(view.status, InstanceStatus::Running);
    assert!(fixture.resolve("claude/m").unwrap().generation > first.generation);
    assert!(matches!(
        fixture.manager.restart("other").await.unwrap_err(),
        InstanceError::NotFound
    ));
}

use doozers_store::UsageRecord;
use doozers_types::{AgentId, UserId};

use crate::config::Secret;
use crate::secrets::{SecretError, SecretMetadata};

/// A secret store that is up for everything but writing.
#[derive(Debug)]
struct PutsFail(Arc<dyn SecretProvider>);

#[async_trait]
impl SecretProvider for PutsFail {
    async fn get(&self, path: &SecretPath) -> Result<Option<Secret>, SecretError> {
        self.0.get(path).await
    }

    async fn metadata(&self, path: &SecretPath) -> Result<Option<SecretMetadata>, SecretError> {
        self.0.metadata(path).await
    }

    async fn list(&self, under: Option<&SecretPath>) -> Result<Vec<SecretMetadata>, SecretError> {
        self.0.list(under).await
    }

    async fn put(
        &self,
        _path: &SecretPath,
        _value: &Secret,
        _by: Option<&UserId>,
    ) -> Result<SecretMetadata, SecretError> {
        Err(SecretError::Unavailable("down".into()))
    }

    async fn describe(
        &self,
        path: &SecretPath,
        description: &str,
        by: Option<&UserId>,
    ) -> Result<SecretMetadata, SecretError> {
        self.0.describe(path, description, by).await
    }

    async fn delete(&self, path: &SecretPath) -> Result<bool, SecretError> {
        self.0.delete(path).await
    }
}

#[tokio::test]
async fn a_failed_add_gives_back_the_history_of_the_name_it_adopted() {
    let fixture = Fixture::start("").await;
    fixture
        .store
        .record_usage(UsageRecord {
            at: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
            provider: "Claude".into(),
            provider_instance: None,
            model: "m".into(),
            agent: AgentId::new("jeeves").unwrap(),
            user: None,
            session: None,
            usage: Default::default(),
            fallback: false,
        })
        .await
        .unwrap();
    let before = fixture
        .store
        .instance(Kind::Provider, "claude")
        .await
        .unwrap()
        .unwrap();
    let failing: Arc<dyn SecretProvider> = Arc::new(PutsFail(fixture.secrets.clone()));
    let (_registry, manager) = over(&fixture.root, &fixture.store, &failing, "").await;

    let error = manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, InstanceError::Secrets(_)), "{error}");

    // The row is as it was, still live, with its usage: not a tombstone.
    assert_eq!(
        fixture
            .store
            .instance(Kind::Provider, "claude")
            .await
            .unwrap(),
        Some(before.clone())
    );
    assert_eq!(
        fixture.store.instance_rows(Kind::Provider).await.unwrap()["Claude"].usage,
        1
    );
    let added = fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap();
    assert_eq!(added.id, before.id);
}

const AGENTS: [(&str, &str); 3] = [
    (
        "jeeves",
        "models = [\"claude/claude-opus-5-5\", \"local/qwen3:8b\"]\n\
         compaction_model = \"claude/claude-haiku-5-5\"\n\
         # Tea at four.\n\
         [[jobs]]\nid = \"tea\"\ncron = \"0 16 * * *\"\nprompt = \"tea\"\nmodel = \"claude/m\"\n",
    ),
    ("bunter", "models = [\"local/qwen3:8b\"]\n"),
    ("wooster", "models = [\"claude/m\"]\n"),
];

async fn with_claude(extra: &str) -> Fixture {
    let fixture = Fixture::start_with_agents(extra, &AGENTS).await;
    fixture
        .manager
        .add(
            "anthropic",
            "claude",
            settings(json!({ "api_key": "sk-1" })),
        )
        .await
        .unwrap();
    fixture
}

fn agent_toml(fixture: &Fixture, id: &str) -> String {
    std::fs::read_to_string(fixture.root.agents_dir().join(id).join("agent.toml")).unwrap()
}

fn rewritten(fixture: &Fixture, id: &str) -> Vec<String> {
    let config = fixture.registry.config();
    let agent = &config.agents[&doozers_types::AgentId::new(id).unwrap()];
    agent
        .models
        .iter()
        .chain(agent.compaction_model.iter())
        .chain(agent.jobs.iter().filter_map(|job| job.model.as_ref()))
        .map(ToString::to_string)
        .collect()
}

#[tokio::test]
async fn a_rename_rewrites_the_models_of_the_agents_and_moves_the_running_provider() {
    let fixture = with_claude("").await;
    let before = fixture.manager.get("claude").await.unwrap();
    fixture.store.record_usage(usage("claude")).await.unwrap();

    let preview = fixture
        .manager
        .rename_preview("claude", "haiku")
        .await
        .unwrap();
    assert_eq!(
        preview.agents,
        [
            AgentRewritten {
                agent: "jeeves".parse().unwrap(),
                changes: 3,
                details: Vec::new(),
            },
            AgentRewritten {
                agent: "wooster".parse().unwrap(),
                changes: 1,
                details: Vec::new(),
            },
        ]
    );
    // The preview changed nothing.
    assert_eq!(fixture.manager.get("claude").await.unwrap(), before);

    let renamed = fixture.manager.rename("claude", "haiku").await.unwrap();
    assert_eq!(renamed.from, "claude");
    assert_eq!(renamed.agents, preview.agents);
    assert_eq!(renamed.view.name, "haiku");
    assert_eq!(renamed.view.id, before.id);
    assert_eq!(renamed.view.status, InstanceStatus::Running);
    assert!(renamed.view.updated_at > before.updated_at);

    // The files say the new name and nothing else changed (the comment stays).
    let jeeves = agent_toml(&fixture, "jeeves");
    assert!(
        jeeves.contains("models = [\"haiku/claude-opus-5-5\", \"local/qwen3:8b\"]"),
        "{jeeves}"
    );
    assert!(
        jeeves.contains("compaction_model = \"haiku/claude-haiku-5-5\""),
        "{jeeves}"
    );
    assert!(
        jeeves.contains("model = \"haiku/m\"") && jeeves.contains("# Tea at four."),
        "{jeeves}"
    );
    assert_eq!(agent_toml(&fixture, "bunter"), AGENTS[1].1);
    // The running configuration has them too, and the provider runs under the new name only.
    assert_eq!(
        rewritten(&fixture, "jeeves"),
        [
            "haiku/claude-opus-5-5",
            "local/qwen3:8b",
            "haiku/claude-haiku-5-5",
            "haiku/m"
        ]
    );
    assert!(matches!(
        fixture.resolve("claude/m").unwrap_err(),
        RegistryError::UnknownProvider(_)
    ));
    let model = fixture.resolve("haiku/m").unwrap();
    assert_eq!(model.settings.unwrap().name.as_str(), "haiku");
    // Its secret and its usage history are the instance's, under its id.
    assert_eq!(
        fixture
            .secret(&format!("instances/{}/api_key", before.id))
            .await,
        Some("sk-1".to_owned())
    );
    let rows = fixture.store.instance_rows(Kind::Provider).await.unwrap();
    assert_eq!(rows["haiku"].usage, 1);
    assert!(!rows.contains_key("claude"));
}

fn usage(provider: &str) -> doozers_store::UsageRecord {
    doozers_store::UsageRecord {
        at: Timestamp::from_second(1_800_000_000).unwrap(),
        provider: provider.into(),
        provider_instance: None,
        model: "m".into(),
        agent: doozers_types::AgentId::new("jeeves").unwrap(),
        user: None,
        session: None,
        usage: Default::default(),
        fallback: false,
    }
}

#[tokio::test]
async fn a_rename_that_is_not_allowed_changes_nothing() {
    let fixture = with_claude("").await;
    fixture
        .manager
        .add("openai", "local", settings(json!({})))
        .await
        .unwrap();
    let err = |result: Result<_, InstanceError>| result.map(|_: super::Renamed| ()).unwrap_err();
    for (old, new) in [
        ("claude", "claude"),
        ("claude", "bad name"),
        ("claude", "new"),
    ] {
        let error = err(fixture.manager.rename(old, new).await);
        assert_eq!(invalid(error).0, "", "{old} -> {new}");
    }
    assert!(matches!(
        err(fixture.manager.rename("claude", "LOCAL").await),
        InstanceError::Exists
    ));
    assert!(matches!(
        err(fixture.manager.rename("nonesuch", "other").await),
        InstanceError::NotFound
    ));
    assert_eq!(agent_toml(&fixture, "wooster"), AGENTS[2].1);
    assert!(fixture.resolve("claude/m").is_ok());
}

/// A name that has history of its own can't be taken, and the plan says so before anything
/// changes: a refusal, not a failed step.
#[tokio::test]
async fn a_rename_to_a_name_with_history_is_refused_before_anything_changes() {
    let fixture = with_claude("").await;
    fixture.store.record_usage(usage("taken")).await.unwrap();
    let before = fixture.manager.get("claude").await.unwrap();

    for error in [
        fixture.manager.rename("claude", "taken").await.unwrap_err(),
        fixture
            .manager
            .rename_preview("claude", "Taken")
            .await
            .unwrap_err(),
    ] {
        assert!(matches!(error, InstanceError::Refused { .. }), "{error}");
    }
    for (id, toml) in AGENTS {
        assert_eq!(agent_toml(&fixture, id), toml);
    }
    assert_eq!(fixture.manager.get("claude").await.unwrap(), before);
    assert!(fixture.resolve("claude/m").is_ok());
}

#[tokio::test]
async fn a_rename_that_fails_part_way_is_undone() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = with_claude("").await;
    // `jeeves` is rewritten, and then `wooster`, in a directory that can't be written to, fails.
    let wooster = fixture.root.agents_dir().join("wooster");
    std::fs::set_permissions(&wooster, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::File::create(wooster.join("probe")).is_ok() {
        // Running as root: permissions don't stop us, so this failure can't be provoked.
        std::fs::set_permissions(&wooster, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let before = fixture.manager.get("claude").await.unwrap();

    let error = fixture.manager.rename("claude", "haiku").await.unwrap_err();
    std::fs::set_permissions(&wooster, std::fs::Permissions::from_mode(0o700)).unwrap();
    let InstanceError::Failed {
        step, undo_errors, ..
    } = &error
    else {
        panic!("{error}");
    };
    assert!(step.contains("wooster"), "{step}");
    assert!(undo_errors.is_empty(), "{undo_errors:?}");

    for (id, toml) in AGENTS {
        assert_eq!(agent_toml(&fixture, id), toml);
    }
    assert_eq!(fixture.manager.get("claude").await.unwrap(), before);
    assert!(
        fixture.resolve("claude/m").is_ok(),
        "runs under its old name again"
    );
    assert!(fixture.resolve("haiku/m").is_err());
}

#[tokio::test]
async fn a_disabled_instance_is_renamed_and_stays_disabled_under_the_new_name() {
    let mut fixture = Fixture::start_with_agents(OLLAMA_PLUGIN, &AGENTS).await;
    fixture
        .manager
        .add("ollama", "local", settings(json!({})))
        .await
        .unwrap();
    fixture.restart("").await;
    let renamed = fixture.manager.rename("local", "Gateway").await.unwrap();
    let InstanceStatus::Disabled(reason) = &renamed.view.status else {
        panic!("{:?}", renamed.view.status);
    };
    assert!(agent_toml(&fixture, "bunter").contains("Gateway/qwen3:8b"));
    assert_eq!(
        fixture.resolve("Gateway/m").unwrap_err().to_string(),
        format!("the provider `Gateway` is disabled: {reason}")
    );
    // The old name has no reason left over.
    assert!(matches!(
        fixture.resolve("local/m").unwrap_err(),
        RegistryError::UnknownProvider(_)
    ));
}

#[tokio::test]
async fn a_name_can_change_case_only() {
    let fixture = with_claude("").await;
    let renamed = fixture.manager.rename("claude", "Claude").await.unwrap();
    assert_eq!(renamed.view.name, "Claude");
    assert!(agent_toml(&fixture, "wooster").contains("Claude/m"));
    assert!(fixture.resolve("Claude/m").is_ok());
}

#[tokio::test]
async fn restarting_a_plugin_restarts_each_of_its_instances_and_no_others() {
    let fixture = Fixture::start(OLLAMA_PLUGIN).await;
    for (plugin, name) in [
        ("ollama", "local"),
        ("ollama", "Gateway"),
        ("anthropic", "claude"),
    ] {
        let values = if plugin == "anthropic" {
            json!({ "api_key": "sk-1" })
        } else {
            json!({})
        };
        fixture
            .manager
            .add(plugin, name, settings(values))
            .await
            .unwrap();
    }
    let before = |name: &str| fixture.resolve(&format!("{name}/m")).unwrap().generation;
    let (local, gateway, claude) = (before("local"), before("Gateway"), before("claude"));
    let views = fixture.manager.restart_plugin("OLLAMA").await.unwrap();
    let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, ["Gateway", "local"]);
    assert!(views.iter().all(|view| view.status.is_started()));
    assert!(before("local") > local);
    assert!(before("Gateway") > gateway);
    assert_eq!(before("claude"), claude);
    assert!(
        fixture
            .manager
            .restart_plugin("nothing")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_running_provider_knows_the_instance_it_runs_as() {
    let fixture = Fixture::start("").await;
    let alice = doozers_types::UserId::new("alice").unwrap();
    let key = || settings(json!({ "api_key": "sk" }));
    let global = fixture
        .manager
        .add("anthropic", "claude", key())
        .await
        .unwrap();
    let mine = fixture
        .manager
        .owned_by(&alice)
        .add("anthropic", "claude", key())
        .await
        .unwrap();
    let id_of = |model: crate::registry::ResolvedModel| model.settings.unwrap().id;
    assert_eq!(id_of(fixture.resolve("claude/m").unwrap()), Some(global.id));
    let user_model = "my:claude/m".parse().unwrap();
    let resolved = fixture
        .registry
        .resolve_model(Some(&alice), &user_model)
        .unwrap();
    assert_eq!(id_of(resolved), Some(mine.id));
}

fn user(id: &str) -> UserId {
    UserId::new(id).unwrap()
}

fn only(ids: &[&str]) -> Access {
    Access::Users(ids.iter().map(|id| user(id)).collect())
}

/// Whether `who`'s own agent may use `model`, and whether a global agent may.
fn may_use(fixture: &Fixture, who: &str, model: &str) -> Result<(), RegistryError> {
    fixture
        .registry
        .resolve_model(Some(&user(who)), &model.parse().unwrap())
        .map(drop)
}

#[tokio::test]
async fn who_may_use_a_global_provider_limits_a_user_agent_and_follows_the_provider() {
    let mut fixture = Fixture::start(OLLAMA_PLUGIN).await;
    let added = fixture
        .manager
        .add(
            "ollama",
            "local",
            settings(json!({ "base_url": "http://localhost:11434/v1" })),
        )
        .await
        .unwrap();
    // Everyone, until an admin says otherwise.
    assert_eq!(
        fixture.manager.access("local").await.unwrap(),
        Access::Everyone
    );
    may_use(&fixture, "ann", "local/m").unwrap();
    may_use(&fixture, "bob", "local/m").unwrap();

    fixture
        .manager
        .set_access("local", only(&["ann"]))
        .await
        .unwrap();
    may_use(&fixture, "ann", "local/m").unwrap();
    let refused = may_use(&fixture, "bob", "local/m").unwrap_err();
    assert!(
        matches!(&refused, RegistryError::ProviderNotAllowed(name) if name.as_str() == "local"),
        "{refused}"
    );
    assert_eq!(
        fixture
            .registry
            .model_problem(Some(&user("bob")), &"local/m".parse().unwrap()),
        Some(refused.to_string())
    );
    // A global agent uses any global provider, whoever it is talking to.
    fixture.resolve("local/m").unwrap();
    let offered = |who: Option<&str>| -> Vec<String> {
        fixture
            .registry
            .providers_for(who.map(user).as_ref())
            .into_iter()
            .map(|listed| listed.reference)
            .collect()
    };
    assert_eq!(offered(Some("ann")), ["local"]);
    assert!(offered(Some("bob")).is_empty());
    assert_eq!(offered(None), ["local"]);
    // Only a provider that exists is limited: another name is still unknown to bob.
    assert!(matches!(
        may_use(&fixture, "bob", "other/m"),
        Err(RegistryError::UnknownProvider(_))
    ));

    // The limit holds through an edit that restarts the provider, a rename, and a restart.
    fixture
        .manager
        .update(
            "local",
            settings(json!({ "base_url": "http://localhost:11435/v1" })),
            None,
        )
        .await
        .unwrap();
    assert!(may_use(&fixture, "bob", "local/m").is_err());
    fixture.manager.rename("local", "home").await.unwrap();
    assert!(may_use(&fixture, "bob", "home/m").is_err());
    may_use(&fixture, "ann", "home/m").unwrap();
    assert!(matches!(
        may_use(&fixture, "bob", "local/m"),
        Err(RegistryError::UnknownProvider(_))
    ));
    fixture.restart(OLLAMA_PLUGIN).await;
    assert_eq!(
        fixture.manager.access("home").await.unwrap(),
        only(&["ann"])
    );
    assert!(may_use(&fixture, "bob", "home/m").is_err());
    may_use(&fixture, "ann", "home/m").unwrap();
    // An instance that is disabled is limited too, and says why it isn't running.
    fixture.restart("").await;
    assert!(matches!(
        may_use(&fixture, "bob", "home/m"),
        Err(RegistryError::ProviderNotAllowed(_))
    ));
    fixture.restart(OLLAMA_PLUGIN).await;

    // Everyone again.
    fixture
        .manager
        .set_access("home", Access::Everyone)
        .await
        .unwrap();
    may_use(&fixture, "bob", "home/m").unwrap();

    // Removing it forgets its list, so a provider added with the name is open to everyone.
    fixture.manager.set_access("home", only(&[])).await.unwrap();
    assert!(may_use(&fixture, "ann", "home/m").is_err());
    fixture.manager.remove("home").await.unwrap();
    assert!(fixture.store.instance_access(added.id).await.is_err());
    fixture
        .manager
        .add("ollama", "home", settings(json!({})))
        .await
        .unwrap();
    may_use(&fixture, "ann", "home/m").unwrap();
    may_use(&fixture, "bob", "home/m").unwrap();
}

#[tokio::test]
async fn forgetting_a_user_takes_them_out_of_the_lists_and_tells_the_registry() {
    let fixture = Fixture::start(OLLAMA_PLUGIN).await;
    for name in ["a", "b", "c"] {
        fixture
            .manager
            .add("ollama", name, settings(json!({})))
            .await
            .unwrap();
    }
    fixture
        .manager
        .set_access("a", only(&["ann", "bob"]))
        .await
        .unwrap();
    fixture
        .manager
        .set_access("b", only(&["ann"]))
        .await
        .unwrap();
    assert_eq!(
        fixture.manager.access_lists_of(&user("ann")).await.unwrap(),
        ["a", "b"]
    );

    assert_eq!(
        fixture.manager.forget_access(&user("ann")).await.unwrap(),
        ["a", "b"]
    );
    assert_eq!(fixture.manager.access("a").await.unwrap(), only(&["bob"]));
    // A list the user was alone on stays a list: no user's agent may use `b` now.
    assert_eq!(fixture.manager.access("b").await.unwrap(), only(&[]));
    assert!(fixture.manager.access("c").await.unwrap().is_everyone());
    may_use(&fixture, "bob", "a/m").unwrap();
    assert!(may_use(&fixture, "ann", "a/m").is_err());
    assert!(may_use(&fixture, "bob", "b/m").is_err());
    may_use(&fixture, "ann", "c/m").unwrap();
    assert!(
        fixture
            .manager
            .forget_access(&user("ann"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_provider_added_with_a_list_is_never_open_to_everyone() {
    let fixture = Fixture::start(OLLAMA_PLUGIN).await;
    let local = || settings(json!({ "base_url": "http://localhost:11434/v1" }));
    let manager = &fixture.manager;
    manager
        .add_with_access("ollama", "local", local(), only(&["ann"]))
        .await
        .unwrap();
    manager
        .add_with_access("ollama", "nobody", local(), only(&[]))
        .await
        .unwrap();
    manager
        .add_with_access("ollama", "all", local(), Access::Everyone)
        .await
        .unwrap();
    // The list is what the database has, and the registry applied it with the first start.
    assert_eq!(manager.access("local").await.unwrap(), only(&["ann"]));
    assert_eq!(manager.access("nobody").await.unwrap(), only(&[]));
    assert_eq!(manager.access("all").await.unwrap(), Access::Everyone);
    may_use(&fixture, "ann", "local/m").unwrap();
    assert!(may_use(&fixture, "bob", "local/m").is_err());
    assert!(may_use(&fixture, "ann", "nobody/m").is_err());
    may_use(&fixture, "bob", "all/m").unwrap();
    fixture.resolve("local/m").unwrap();

    // An add that is refused leaves no list behind for the next instance of the name.
    let error = manager
        .add_with_access("missing", "later", local(), only(&[]))
        .await
        .unwrap_err();
    assert!(matches!(error, InstanceError::Invalid { .. }), "{error}");
    manager.add("ollama", "later", local()).await.unwrap();
    assert_eq!(manager.access("later").await.unwrap(), Access::Everyone);
    may_use(&fixture, "bob", "later/m").unwrap();
}

#[tokio::test]
async fn an_admin_disables_a_users_provider_and_only_an_admin_enables_it() {
    let mut fixture = Fixture::start(OLLAMA_PLUGIN).await;
    let (ann, bob) = (user("ann"), user("bob"));
    let local = |key: &str| settings(json!({ "api_key": key }));
    fixture
        .manager
        .add("anthropic", "shared", local("g"))
        .await
        .unwrap();
    let mine = fixture
        .manager
        .owned_by(&ann)
        .add("anthropic", "mine", local("a"))
        .await
        .unwrap();
    fixture
        .manager
        .owned_by(&bob)
        .add("anthropic", "mine", local("b"))
        .await
        .unwrap();
    let resolves = |fixture: &Fixture, who: &UserId| {
        fixture
            .registry
            .resolve_model(Some(who), &"my:mine/m".parse().unwrap())
            .map(drop)
    };

    // The list has every user's instances and no global one, by owner.
    let listed = fixture.manager.list_user_instances().await.unwrap();
    let names: Vec<_> = listed
        .iter()
        .map(|view| (view.owner.clone().unwrap(), view.name.as_str()))
        .collect();
    assert_eq!(names, [(ann.clone(), "mine"), (bob.clone(), "mine")]);
    assert!(listed.iter().all(|view| !view.admin_disabled));
    assert!(
        listed
            .iter()
            .all(|view| view.secrets_set.contains("api_key"))
    );
    resolves(&fixture, &ann).unwrap();
    // One owner's instance is found by its owner and name, and a global one isn't found.
    let found = AdminInstances::get_user_instance(&*fixture.manager, &ann, "mine").await;
    assert_eq!(found.unwrap().owner, Some(ann.clone()));
    let global = AdminInstances::get_user_instance(&*fixture.manager, &ann, "shared").await;
    assert!(matches!(global, Err(InstanceError::NotFound)));

    // Disabled: the owner sees it, and its `my:` models say why. No one else's is touched.
    let view = fixture
        .manager
        .owned_by(&ann)
        .set_admin_disabled("mine", true)
        .await
        .unwrap();
    assert!(view.admin_disabled);
    assert_eq!(
        view.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    let seen = fixture.manager.owned_by(&ann).get("mine").await.unwrap();
    assert_eq!(
        seen.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    let err = resolves(&fixture, &ann).unwrap_err();
    assert!(err.to_string().contains(ADMIN_DISABLED), "{err}");
    let problem = fixture
        .registry
        .model_problem(Some(&ann), &"my:mine/m".parse().unwrap());
    assert!(problem.unwrap().contains(ADMIN_DISABLED));
    resolves(&fixture, &bob).unwrap();
    fixture.resolve("shared/m").unwrap();
    assert!(!fixture.manager.get("shared").await.unwrap().admin_disabled);

    // The owner can neither restart it nor edit it back to life, and the edit is kept.
    let owned = fixture.manager.owned_by(&ann);
    let restarted = owned.restart("mine").await.unwrap();
    assert_eq!(
        restarted.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    let edited = owned
        .update(
            "mine",
            local(""),
            Some(owned.get("mine").await.unwrap().updated_at),
        )
        .await
        .unwrap();
    assert_eq!(
        edited.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    assert!(resolves(&fixture, &ann).is_err());
    fixture.manager.restart_plugin("anthropic").await.unwrap();
    assert!(resolves(&fixture, &ann).is_err());
    resolves(&fixture, &bob).unwrap();

    // It stays disabled across a restart, with the secret kept.
    fixture.restart(OLLAMA_PLUGIN).await;
    let after = fixture.manager.owned_by(&ann).get("mine").await.unwrap();
    assert!(after.admin_disabled);
    assert_eq!(
        after.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    assert!(after.secrets_set.contains("api_key"));
    assert!(resolves(&fixture, &ann).is_err());
    resolves(&fixture, &bob).unwrap();

    // Enabled: it runs again on what the owner last saved.
    let enabled = fixture
        .manager
        .owned_by(&ann)
        .set_admin_disabled("mine", false)
        .await
        .unwrap();
    assert!(!enabled.admin_disabled);
    assert_eq!(enabled.status, InstanceStatus::Running);
    resolves(&fixture, &ann).unwrap();

    // Another owner's name, and a global instance, are not found through an owner.
    let missing = fixture
        .manager
        .owned_by(&ann)
        .set_admin_disabled("shared", true)
        .await
        .unwrap_err();
    assert!(matches!(missing, InstanceError::NotFound), "{missing}");
    assert!(!fixture.manager.get("shared").await.unwrap().admin_disabled);

    // Deleting goes the owner's way: the secrets and the flag go, and the name is free.
    fixture
        .manager
        .owned_by(&ann)
        .set_admin_disabled("mine", true)
        .await
        .unwrap();
    fixture.manager.owned_by(&ann).remove("mine").await.unwrap();
    assert!(
        fixture
            .secret(&format!("users/ann/instances/{}/api_key", mine.id))
            .await
            .is_none()
    );
    assert!(
        fixture
            .store
            .instance_admin_disabled(mine.id)
            .await
            .is_err()
    );
    let again = fixture
        .manager
        .owned_by(&ann)
        .add("anthropic", "mine", local("a2"))
        .await
        .unwrap();
    assert!(!again.admin_disabled);
    assert_eq!(again.status, InstanceStatus::Running);
}

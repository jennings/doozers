//! The instance manager with the toolset host: instances of a stdio plugin and of the built-in
//! `mcp` plugin reach the store, the secret store, the live configuration, and the toolset host
//! together, with fake servers behind the host.

use std::path::Path;
use std::sync::Arc;

use doozers_store::Store;
use doozers_types::{Kind, UserId};
use serde_json::{Value, json};

use crate::admin::{PluginControl, PluginRunState};
use crate::config::{Auth, Config, LoadOptions, Secret, ToolsetTransport};
use crate::instances::{
    InstanceError, InstanceManager, InstanceManagerOptions, InstanceStatus, Settings,
};
use crate::paths::DataRoot;
use crate::registry::Registry;
use crate::secrets::{KeyFile, LocalSecrets, SecretPath, SecretProvider};
use crate::sessions::SystemClock;
use crate::toolsets::ToolsetInstanceHost;
use crate::toolsets::cache::ToolCache;
use crate::toolsets::credentials;
use crate::toolsets::host::ToolsetHost;
use crate::toolsets::tests::{FakeConnector, Script, settle};

type Manager = InstanceManager<ToolsetInstanceHost>;

/// A stdio plugin `files` with a secret token, a mode with a default, and an optional org.
const FILES: &str = "[toolset.files]\ncommand = \"/nonexistent/files\"\n\
    [toolset.files.fields.TOKEN]\nlabel = \"Token\"\nsecret = true\n\
    [toolset.files.fields.MODE]\ndefault = \"fast\"\n\
    [toolset.files.fields.ORG]\nrequired = false\n";

struct Fixture {
    _dir: tempfile::TempDir,
    root: DataRoot,
    store: Store,
    secrets: Arc<dyn SecretProvider>,
    registry: Arc<Registry>,
    connector: Arc<FakeConnector>,
    host: Arc<ToolsetInstanceHost>,
    manager: Arc<Manager>,
}

impl Fixture {
    /// A data root with `doozers.toml` holding `toml`, the agents `(id, agent.toml)`, and fake
    /// servers for the instance names `scripts`.
    async fn start(toml: &str, agents: &[(&str, &str)], scripts: &[&'static str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        root.create_layout().unwrap();
        std::fs::write(
            root.config_file(),
            format!("[owner]\nidentities = [\"web:owner\"]\n{toml}"),
        )
        .unwrap();
        for (id, text) in agents {
            let agent = root.agents_dir().join(id);
            std::fs::create_dir_all(&agent).unwrap();
            std::fs::write(agent.join("agent.toml"), text).unwrap();
        }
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
        let config = Config::load_with(
            &root,
            &LoadOptions {
                env: &|_| None,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let registry = Arc::new(Registry::new(root.clone(), Arc::new(config)));
        let connector = FakeConnector::with(
            scripts
                .iter()
                .map(|name| (*name, Script::new(&["read", "write"]))),
        );
        let toolsets = Arc::new(
            ToolsetHost::start_with(
                connector.clone(),
                &registry,
                ToolCache::new(root.cache_dir().join("toolsets")),
            )
            .await,
        );
        let host =
            ToolsetInstanceHost::new(registry.clone(), toolsets, root.clone(), secrets.clone());
        let manager = InstanceManager::start(InstanceManagerOptions {
            store: store.clone(),
            root: root.clone(),
            secrets: secrets.clone(),
            config: registry.live_config().clone(),
            host: host.clone(),
            agent_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
        .await
        .unwrap();
        host.bind(&manager);
        Self {
            _dir: dir,
            root,
            store,
            secrets,
            registry,
            connector,
            host,
            manager,
        }
    }

    async fn secret(&self, path: &str) -> Option<String> {
        self.secrets
            .get(&SecretPath::new(path).unwrap())
            .await
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    /// The tools new sessions get, sorted.
    async fn offered(&self) -> Vec<String> {
        settle().await;
        let mut names: Vec<String> = self
            .registry
            .tools()
            .snapshot()
            .tools()
            .iter()
            .map(|tool| tool.spec.name.clone())
            .collect();
        names.sort();
        names
    }

    /// The environment of the running instance `name`.
    fn env(&self, name: &str) -> Vec<(String, String)> {
        let config = self.registry.config();
        let ToolsetTransport::Stdio(server) = &config.toolsets[name].transport else {
            panic!("{name} isn't a stdio server");
        };
        server
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.expose().to_owned()))
            .collect()
    }
}

fn settings(values: Value) -> Settings {
    Settings {
        values,
        ..Settings::default()
    }
}

#[tokio::test]
async fn two_instances_of_one_stdio_plugin_each_run_with_their_own_environment() {
    let f = Fixture::start(FILES, &[], &["work", "home"]).await;
    assert_eq!(f.manager.plugins(), ["files", "mcp"]);

    let work = f
        .manager
        .add(
            "files",
            "work",
            settings(json!({ "TOKEN": "t-work", "ORG": "acme" })),
        )
        .await
        .unwrap();
    let home = f
        .manager
        .add(
            "files",
            "home",
            settings(json!({ "TOKEN": "t-home", "MODE": "slow" })),
        )
        .await
        .unwrap();
    assert_ne!(work.id, home.id);
    assert_eq!(work.status, InstanceStatus::Running);
    assert_eq!(home.status, InstanceStatus::Running);

    // Each runs with its own values: a default fills what the instance leaves out, and an
    // optional field with no value isn't in the environment.
    assert_eq!(
        f.env("work"),
        [
            ("MODE".to_owned(), "fast".to_owned()),
            ("ORG".to_owned(), "acme".to_owned()),
            ("TOKEN".to_owned(), "t-work".to_owned()),
        ]
    );
    assert_eq!(
        f.env("home"),
        [
            ("MODE".to_owned(), "slow".to_owned()),
            ("TOKEN".to_owned(), "t-home".to_owned()),
        ]
    );
    // Tool names keep the form `<name>__<tool>`; each instance has its own connection.
    assert_eq!(
        f.offered().await,
        ["home__read", "home__write", "work__read", "work__write"]
    );
    assert_eq!(
        (f.connector.connects("work"), f.connector.connects("home")),
        (1, 1)
    );
    let ids = f.registry.config();
    assert_eq!(ids.toolsets["work"].id, work.id);
    assert_eq!(ids.toolsets["home"].plugin, "files");

    // The secret isn't in the row: it is in the secret store at the instance's own path.
    assert_eq!(
        f.secret(&format!("instances/{}/token", work.id))
            .await
            .as_deref(),
        Some("t-work")
    );
    let row = f.store.instance_by_id(work.id).await.unwrap().unwrap();
    assert_eq!(row.settings, json!({ "ORG": "acme" }));

    // A required field without a value refuses the instance, and nothing is stored.
    let err = f
        .manager
        .add("files", "bare", settings(json!({})))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, InstanceError::Invalid { key, .. } if key == "TOKEN"),
        "{err}"
    );
    assert!(
        f.store
            .instance(Kind::Toolset, "bare")
            .await
            .unwrap()
            .is_none()
    );

    // Changing one reconnects it alone.
    f.manager
        .update("work", settings(json!({ "ORG": "globex" })), None)
        .await
        .unwrap();
    settle().await;
    assert_eq!(
        (f.connector.connects("work"), f.connector.connects("home")),
        (2, 1)
    );
    assert_eq!(f.env("work")[1], ("ORG".to_owned(), "globex".to_owned()));
    // A blank secret keeps the stored value.
    assert_eq!(f.env("work")[2], ("TOKEN".to_owned(), "t-work".to_owned()));
}

#[tokio::test]
async fn removing_an_instance_deletes_its_secrets_data_and_tokens_and_leaves_the_others() {
    let f = Fixture::start(FILES, &[], &["work", "home"]).await;
    let work = f
        .manager
        .add("files", "work", settings(json!({ "TOKEN": "t-work" })))
        .await
        .unwrap();
    f.manager
        .add("files", "home", settings(json!({ "TOKEN": "t-home" })))
        .await
        .unwrap();
    settle().await;
    // What the instance left on disk and in the secret store, keyed by its id.
    let data = f
        .root
        .plugin_data_dir(Kind::Toolset, &work.id.to_string())
        .unwrap();
    std::fs::create_dir_all(data.join("tmp")).unwrap();
    std::fs::write(data.join("state"), "x").unwrap();
    let cache = f
        .root
        .cache_dir()
        .join("toolsets")
        .join(format!("{}.json", work.id));
    assert!(cache.exists(), "the first start caches the tool list");
    let user = UserId::new("owner").unwrap();
    let token = credentials::user_token_path(&user, work.id).unwrap();
    f.secrets
        .put(&token, &Secret::new("{}"), Some(&user))
        .await
        .unwrap();

    f.manager.remove("work").await.unwrap();
    settle().await;

    assert!(!data.exists());
    assert!(!cache.exists());
    assert_eq!(f.secrets.get(&token).await.unwrap().map(drop), None);
    assert_eq!(
        f.secret(&format!("instances/{}/token", work.id)).await,
        None
    );
    assert_eq!(f.offered().await, ["home__read", "home__write"]);
    assert!(!f.registry.config().toolsets.contains_key("work"));
    // The row stays as a tombstone, and the name can be used again.
    assert!(
        f.store
            .instance(Kind::Toolset, "work")
            .await
            .unwrap()
            .is_none()
    );
    let again = f
        .manager
        .add("files", "work", settings(json!({ "TOKEN": "t2" })))
        .await
        .unwrap();
    assert_ne!(again.id, work.id);
}

#[tokio::test]
async fn a_remote_server_keeps_its_credentials_in_the_secret_store() {
    let f = Fixture::start("", &[], &["gh"]).await;
    let view = f
        .manager
        .add(
            "mcp",
            "gh",
            settings(json!({
                "url": "https://api.example.com/mcp",
                "auth_method": "bearer",
                "bearer_token": "ghp_secret",
                "parallel": true,
                "deadline": "90s",
            })),
        )
        .await
        .unwrap();
    assert_eq!(view.status, InstanceStatus::Running);
    assert!(view.secrets_set.contains("bearer_token"));
    // The row has no token, the secret store has it at the instance's own path, and the running
    // instance sends it.
    let row = f.store.instance_by_id(view.id).await.unwrap().unwrap();
    assert!(!row.settings.to_string().contains("ghp_secret"), "{row:?}");
    assert_eq!(
        f.secret(&format!("instances/{}/bearer_token", view.id))
            .await
            .as_deref(),
        Some("ghp_secret")
    );
    let config = f.registry.config();
    let running = &config.toolsets["gh"];
    assert!(running.parallel);
    assert_eq!(running.plugin, "mcp");
    let ToolsetTransport::Http(remote) = &running.transport else {
        panic!("{running:?}");
    };
    assert_eq!(
        remote.auth,
        Some(Auth::Bearer(crate::config::Secret::new("ghp_secret")))
    );
    // Nothing limits what a global instance's connections reach.
    assert!(!running.addresses.is_restricted());

    // An edit that leaves the token blank keeps it; one that clears it is refused for bearer
    // authentication.
    f.manager
        .update(
            "gh",
            settings(json!({
                "url": "https://api.example.com/mcp",
                "auth_method": "bearer",
                "deadline": "2m",
            })),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        f.secret(&format!("instances/{}/bearer_token", view.id))
            .await
            .as_deref(),
        Some("ghp_secret")
    );
    let err = f
        .manager
        .update(
            "gh",
            Settings {
                values: json!({ "url": "https://api.example.com/mcp", "auth_method": "bearer" }),
                clear: ["bearer_token".to_owned()].into(),
            },
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, InstanceError::Invalid { key, reason }
            if key == "bearer_token" && reason.starts_with("enter the token")),
        "{err:?}"
    );
    assert_eq!(
        f.secret(&format!("instances/{}/bearer_token", view.id))
            .await
            .as_deref(),
        Some("ghp_secret"),
        "a refused change stores nothing"
    );
}

#[tokio::test]
async fn a_remote_server_is_checked_when_it_is_saved() {
    let f = Fixture::start("", &[], &[]).await;
    for (values, key) in [
        (json!({ "url": "http://files.example.com/mcp" }), "url"),
        (
            json!({ "url": "https://x", "deadline": "soon" }),
            "deadline",
        ),
        (
            json!({ "url": "https://x", "auth_method": "basic", "basic": { "username": "a" } }),
            "basic.password",
        ),
        (
            json!({ "url": "https://x", "skills": ["relative"] }),
            "skills",
        ),
    ] {
        let err = f
            .manager
            .add("mcp", "box", settings(values.clone()))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InstanceError::Invalid { key: found, .. } if found == key),
            "{values}: {err:?}"
        );
    }
    // Nested settings are groups.
    let err = f
        .manager
        .add(
            "mcp",
            "box",
            settings(json!({ "url": "https://x", "auth_method": "basic",
                             "basic": { "username": "a:b", "password": "pw" } })),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, InstanceError::Invalid { key, .. } if key == "basic.username"),
        "{err:?}"
    );
    assert!(
        f.store
            .managed_instances(Kind::Toolset)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn renaming_an_instance_rewrites_the_agents_globs_and_moves_nothing() {
    let agents = [
        (
            "jeeves",
            "models = [\"fake/m\"]\ntools = [\"memory_add\", \"box__*\"]\nask = [\"box__delete_*\"]\n",
        ),
        ("wooster", "models = [\"fake/m\"]\ntools = [\"other__*\"]\n"),
    ];
    let f = Fixture::start(FILES, &agents, &["box", "crate"]).await;
    let view = f
        .manager
        .add("files", "box", settings(json!({ "TOKEN": "t" })))
        .await
        .unwrap();
    settle().await;
    let preview = f.manager.rename_preview("box", "crate").await.unwrap();
    assert_eq!(preview.agents.len(), 1);
    assert_eq!(preview.agents[0].agent.as_str(), "jeeves");
    let details: Vec<_> = preview.agents[0]
        .details
        .iter()
        .map(|d| (d.key.as_str(), d.from.as_str(), d.to.as_str()))
        .collect();
    assert_eq!(
        details,
        [
            ("tools", "box__*", "crate__*"),
            ("ask", "box__delete_*", "crate__delete_*")
        ]
    );
    // The preview changed nothing.
    assert!(f.registry.config().toolsets.contains_key("box"));

    let renamed = f.manager.rename("box", "crate").await.unwrap();
    settle().await;
    assert_eq!(renamed.view.id, view.id, "a rename keeps the id");
    let jeeves = std::fs::read_to_string(f.root.agents_dir().join("jeeves/agent.toml")).unwrap();
    assert!(
        jeeves.contains("crate__*") && jeeves.contains("crate__delete_*"),
        "{jeeves}"
    );
    assert!(!jeeves.contains("box__"), "{jeeves}");
    // The instance runs under its new name with the same secrets, and its tools follow.
    let config = f.registry.config();
    assert!(config.toolsets.contains_key("crate") && !config.toolsets.contains_key("box"));
    assert_eq!(config.toolsets["crate"].id, view.id);
    assert_eq!(f.offered().await, ["crate__read", "crate__write"]);
    assert_eq!(
        f.secret(&format!("instances/{}/token", view.id))
            .await
            .as_deref(),
        Some("t")
    );
    // The new config's agents see the rewritten globs.
    assert!(
        config
            .agents
            .values()
            .any(|agent| agent.tools.iter().any(|glob| glob == "crate__*")),
        "{:?}",
        config.agents
    );

    // A glob that matches by the old name without saying it refuses the rename.
    std::fs::write(
        f.root.agents_dir().join("wooster/agent.toml"),
        "models = [\"fake/m\"]\ntools = [\"crat*\"]\n",
    )
    .unwrap();
    let err = f.manager.rename("crate", "tin").await.unwrap_err();
    assert!(
        matches!(&err, InstanceError::Refused { reason } if reason.contains("crat*")),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_instance_whose_plugin_is_gone_is_disabled_and_listed_as_failed() {
    let f = Fixture::start(FILES, &[], &["work"]).await;
    f.manager
        .add("files", "work", settings(json!({ "TOKEN": "t" })))
        .await
        .unwrap();
    // The plugin's table leaves doozers.toml, and Doozers starts again.
    let toml = "[owner]\nidentities = [\"web:owner\"]\n";
    std::fs::write(f.root.config_file(), toml).unwrap();
    let config = Config::load_with(
        &f.root,
        &LoadOptions {
            env: &|_| None,
            doozers_exe: None,
            ..LoadOptions::default()
        },
    )
    .unwrap();
    let registry = Arc::new(Registry::new(f.root.clone(), Arc::new(config)));
    let toolsets = Arc::new(
        ToolsetHost::start_with(
            f.connector.clone(),
            &registry,
            ToolCache::new(f.root.cache_dir().join("toolsets")),
        )
        .await,
    );
    let host = ToolsetInstanceHost::new(
        registry.clone(),
        toolsets,
        f.root.clone(),
        f.secrets.clone(),
    );
    let manager = InstanceManager::start(InstanceManagerOptions {
        store: f.store.clone(),
        root: f.root.clone(),
        secrets: f.secrets.clone(),
        config: registry.live_config().clone(),
        host: host.clone(),
        agent_lock: Arc::new(tokio::sync::Mutex::new(())),
    })
    .await
    .unwrap();
    host.bind(&manager);

    let view = manager.get("work").await.unwrap();
    let InstanceStatus::Disabled(reason) = &view.status else {
        panic!("{view:?}");
    };
    assert!(reason.contains("no toolset plugin `files`"), "{reason}");
    assert!(!registry.config().toolsets.contains_key("work"));
    // Its row and secret are kept, and the admin service lists it as failed with the reason.
    assert_eq!(
        f.secret(&format!("instances/{}/token", view.id))
            .await
            .as_deref(),
        Some("t")
    );
    let runtimes = PluginControl::plugins(&*host);
    assert_eq!(runtimes.len(), 1);
    assert_eq!(runtimes[0].instance.as_str(), "work");
    assert_eq!(runtimes[0].state, PluginRunState::Failed);
    assert_eq!(runtimes[0].last_error.as_deref(), Some(reason.as_str()));
    // It can be removed.
    manager.remove("work").await.unwrap();
    assert!(PluginControl::plugins(&*host).is_empty());
}

#[tokio::test]
async fn the_users_tokens_of_an_oauth_server_are_per_instance() {
    let f = Fixture::start("", &[], &["a", "b"]).await;
    let oauth = || settings(json!({ "url": "https://x.example/mcp", "auth_method": "oauth" }));
    let a = f.manager.add("mcp", "a", oauth()).await.unwrap();
    let b = f.manager.add("mcp", "b", oauth()).await.unwrap();
    let owner = UserId::new("owner").unwrap();
    for id in [a.id, b.id] {
        let path = credentials::user_token_path(&owner, id).unwrap();
        f.secrets
            .put(&path, &Secret::new("{}"), Some(&owner))
            .await
            .unwrap();
    }
    assert_eq!(
        credentials::signed_in(f.secrets.as_ref(), a.id)
            .await
            .unwrap(),
        std::slice::from_ref(&owner)
    );
    // Removing one instance deletes its users' tokens only.
    f.manager.remove("a").await.unwrap();
    assert!(
        credentials::signed_in(f.secrets.as_ref(), a.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        credentials::signed_in(f.secrets.as_ref(), b.id)
            .await
            .unwrap(),
        [owner]
    );
    assert!(f.host.manager.get().is_some());
}

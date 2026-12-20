//! The instance manager with the toolset host: instances of a stdio plugin and of the built-in
//! `mcp` plugin reach the store, the secret store, the live configuration, and the toolset host
//! together, with fake servers behind the host.

use std::path::Path;
use std::sync::Arc;

use doozers_store::Store;
use doozers_types::{Kind, UserId};
use serde_json::{Value, json};

use crate::admin::{PluginControl, PluginRunState};
use crate::config::{Auth, Config, InstanceName, LoadOptions, Secret, ToolsetTransport};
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
        registry.users().set(vec![
            crate::users::User::member("ann", &[]),
            crate::users::User::member("bob", &[]),
        ]);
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

// A user's instances.

fn user(name: &str) -> UserId {
    UserId::new(name).unwrap()
}

/// A user's agent that offers every tool, and a global one.
const AGENTS: [(&str, &str); 3] = [
    (
        "ann-helper",
        "owner = \"ann\"\nmodels = [\"a/b\"]\ntools = [\"*\"]\n",
    ),
    (
        "bob-helper",
        "owner = \"bob\"\nmodels = [\"a/b\"]\ntools = [\"*\"]\n",
    ),
    ("jeeves", "models = [\"a/b\"]\ntools = [\"*\"]\n"),
];

impl Fixture {
    /// The tools `agent`'s session of `who` is offered: each name, and the user who owns its
    /// toolset.
    async fn offered_to(&self, agent: &str, who: &str) -> Vec<(String, Option<UserId>)> {
        settle().await;
        let config = self.registry.config();
        let agent = &config.agents[&doozers_types::AgentId::new(agent).unwrap()];
        let snapshot = self.registry.tools_for_agent(agent, Some(&user(who))).await;
        let mut tools: Vec<_> = snapshot
            .tools()
            .iter()
            .filter_map(|tool| match &tool.target {
                crate::registry::ToolTarget::Toolset { owner, .. } => {
                    Some((tool.spec.name.clone(), owner.clone()))
                }
                _ => None,
            })
            .collect();
        tools.sort();
        tools
    }
}

fn mcp(url: &str) -> Settings {
    settings(json!({ "url": url }))
}

#[tokio::test]
async fn a_users_mcp_server_is_offered_as_my_name_to_their_agents_only() {
    let f = Fixture::start(FILES, &AGENTS, &["search", "notes", "Notes"]).await;
    f.manager
        .add("mcp", "search", mcp("https://search.example.com/mcp"))
        .await
        .unwrap();
    // Two users each have a server called `notes`: the names are only unique per owner.
    let (ann, bob) = (user("ann"), user("bob"));
    f.manager
        .owned_by(&ann)
        .add("mcp", "notes", mcp("https://notes.example.com/mcp"))
        .await
        .unwrap();
    f.manager
        .owned_by(&bob)
        .add("mcp", "Notes", mcp("https://bobs.example.com/mcp"))
        .await
        .unwrap();
    let err = f
        .manager
        .owned_by(&ann)
        .add("mcp", "NOTES", mcp("https://other.example.com/mcp"))
        .await
        .unwrap_err();
    assert!(matches!(err, InstanceError::Exists), "{err:?}");

    // The global index has the global server only.
    assert_eq!(f.offered().await, ["search__read", "search__write"]);
    // Each user's agent is offered the global tools and its owner's, as `my_<name>__<tool>`.
    let mine = |name: &str, owner: &UserId| (name.to_owned(), Some(owner.clone()));
    let global = |name: &str| (name.to_owned(), None);
    assert_eq!(
        f.offered_to("ann-helper", "ann").await,
        [
            mine("my_notes__read", &ann),
            mine("my_notes__write", &ann),
            global("search__read"),
            global("search__write"),
        ]
    );
    assert_eq!(
        f.offered_to("bob-helper", "bob").await,
        [
            mine("my_Notes__read", &bob),
            mine("my_Notes__write", &bob),
            global("search__read"),
            global("search__write"),
        ]
    );
    // A global agent gets no user's server, whoever asks.
    assert_eq!(
        f.offered_to("jeeves", "ann").await,
        [global("search__read"), global("search__write")]
    );
    // Each user lists their own only.
    let names = |views: Vec<crate::instances::InstanceView>| {
        views.into_iter().map(|view| view.name).collect::<Vec<_>>()
    };
    assert_eq!(
        names(f.manager.owned_by(&ann).list().await.unwrap()),
        ["notes"]
    );
    assert_eq!(names(f.manager.list().await.unwrap()), ["search"]);

    // Removing one user's server leaves the other's.
    f.manager.owned_by(&ann).remove("notes").await.unwrap();
    assert!(f.offered_to("ann-helper", "ann").await.len() == 2);
    assert_eq!(f.offered_to("bob-helper", "bob").await.len(), 4);
}

#[tokio::test]
async fn a_users_instance_of_a_stdio_plugin_runs_with_its_own_environment() {
    let f = Fixture::start(FILES, &AGENTS, &["work"]).await;
    let ann = user("ann");
    let view = f
        .manager
        .owned_by(&ann)
        .add(
            "files",
            "work",
            settings(json!({ "TOKEN": "ann-token", "ORG": "acme" })),
        )
        .await
        .unwrap();
    assert_eq!(view.owner.as_ref(), Some(&ann));
    assert_eq!(view.status, InstanceStatus::Running);
    let config = f.registry.config();
    assert!(config.toolsets.is_empty(), "it isn't a global toolset");
    let running = &config.user_toolsets[&(ann.clone(), InstanceName::new("work").unwrap())];
    let ToolsetTransport::Stdio(server) = &running.transport else {
        panic!("not stdio");
    };
    let env: Vec<_> = server
        .env
        .iter()
        .map(|(key, value)| (key.as_str(), value.expose()))
        .collect();
    assert_eq!(
        env,
        [("MODE", "fast"), ("ORG", "acme"), ("TOKEN", "ann-token")]
    );
    // The secret is in the user's own space of the secret store, not the global one.
    assert_eq!(
        f.secret(&format!("users/ann/instances/{}/token", view.id))
            .await
            .as_deref(),
        Some("ann-token")
    );
    assert_eq!(
        f.secret(&format!("instances/{}/token", view.id)).await,
        None
    );
    assert_eq!(
        f.offered_to("ann-helper", "ann").await,
        [
            ("my_work__read".to_owned(), Some(ann.clone())),
            ("my_work__write".to_owned(), Some(ann.clone())),
        ]
    );
    // The instance's own state is on its supervisor, not the admin's list.
    assert!(PluginControl::plugins(&*f.host).is_empty());
    f.manager.owned_by(&ann).remove("work").await.unwrap();
    assert!(f.registry.config().user_toolsets.is_empty());
    assert_eq!(
        f.secret(&format!("users/ann/instances/{}/token", view.id))
            .await,
        None
    );
}

#[tokio::test]
async fn a_users_instance_gets_the_tables_plain_env_but_never_a_reference_in_it() {
    // The table's text `env` reaches every instance, a member's included, so docs say not to put
    // a credential there. A `{ env }` or `{ secret }` reference is not passed on to any instance.
    let toml = format!(
        "{FILES}[toolset.files.env]\nPLAIN = \"visible\"\n\
         ADMIN_TOKEN = {{ env = \"ADMIN_TOKEN\" }}\nVAULT = {{ secret = \"admin\" }}\n"
    );
    let f = Fixture::start(&toml, &AGENTS, &["work"]).await;
    let ann = user("ann");
    f.manager
        .owned_by(&ann)
        .add("files", "work", settings(json!({ "TOKEN": "ann-token" })))
        .await
        .unwrap();
    let config = f.registry.config();
    let running = &config.user_toolsets[&(ann, InstanceName::new("work").unwrap())];
    let ToolsetTransport::Stdio(server) = &running.transport else {
        panic!("not stdio");
    };
    let keys: Vec<_> = server.env.keys().map(String::as_str).collect();
    assert_eq!(keys, ["MODE", "PLAIN", "TOKEN"]);
    assert_eq!(server.env["PLAIN"].expose(), "visible");
}

#[tokio::test]
async fn a_users_mcp_server_follows_the_address_limits() {
    let f = Fixture::start("", &AGENTS, &["a", "b", "c", "d"]).await;
    let ann = user("ann");
    for (url, why) in [
        ("http://mcp.example.com/mcp", "https"),
        ("https://127.0.0.1/mcp", "loopback"),
        ("https://localhost/mcp", "loopback"),
        ("https://10.0.0.5/mcp", "private"),
        ("https://169.254.169.254/mcp", "link-local"),
    ] {
        let err = f
            .manager
            .owned_by(&ann)
            .add("mcp", "a", mcp(url))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InstanceError::Invalid { key, reason }
                if key == "url" && reason.to_lowercase().contains(why)),
            "{url}: {err:?}"
        );
    }
    assert!(f.manager.owned_by(&ann).list().await.unwrap().is_empty());
    // A user can't offer skill directories on the machine.
    let err = f
        .manager
        .owned_by(&ann)
        .add(
            "mcp",
            "b",
            settings(json!({ "url": "https://mcp.example.com/mcp", "skills": ["/etc"] })),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, InstanceError::Invalid { key, .. } if key == "skills"),
        "{err:?}"
    );
    // An admin's server isn't limited, and a public address is fine for a user.
    f.manager
        .add("mcp", "c", mcp("http://127.0.0.1:8080/mcp"))
        .await
        .unwrap();
    f.manager
        .owned_by(&ann)
        .add("mcp", "d", mcp("https://mcp.example.com/mcp"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_users_server_is_renamed_in_their_agents_only() {
    let f = Fixture::start("", &AGENTS, &["notes", "memos"]).await;
    let (ann, bob) = (user("ann"), user("bob"));
    for who in [&ann, &bob] {
        f.manager
            .owned_by(who)
            .add("mcp", "notes", mcp("https://notes.example.com/mcp"))
            .await
            .unwrap();
    }
    for agent in ["ann-helper", "bob-helper"] {
        std::fs::write(
            f.root.agents_dir().join(agent).join("agent.toml"),
            format!(
                "owner = \"{}\"\nmodels = [\"a/b\"]\ntools = [\"my_notes__*\"]\n",
                &agent[..3]
            ),
        )
        .unwrap();
    }
    let preview = f
        .manager
        .owned_by(&ann)
        .rename_preview("notes", "memos")
        .await
        .unwrap();
    assert_eq!(preview.agents.len(), 1);
    assert_eq!(preview.agents[0].agent.as_str(), "ann-helper");
    f.manager
        .owned_by(&ann)
        .rename("notes", "memos")
        .await
        .unwrap();
    let read = |agent: &str| {
        std::fs::read_to_string(f.root.agents_dir().join(agent).join("agent.toml")).unwrap()
    };
    assert!(read("ann-helper").contains("my_memos__*"));
    assert!(read("bob-helper").contains("my_notes__*"));
    let config = f.registry.config();
    let key = |user: UserId, name: &str| (user, InstanceName::new(name).unwrap());
    assert!(config.user_toolsets.contains_key(&key(ann, "memos")));
    assert!(config.user_toolsets.contains_key(&key(bob, "notes")));
}

impl Fixture {
    /// Sets the users to `bob` and, unless `ann` is `None`, `ann` in that state.
    fn set_users(&self, ann: Option<doozers_store::UserState>) {
        let mut users = vec![crate::users::User::member("bob", &[])];
        if let Some(state) = ann {
            let mut ann = crate::users::User::member("ann", &[]);
            ann.state = state;
            users.push(ann);
        }
        self.registry.users().set(users);
    }

    /// `ann`'s instance `notes` once it runs (`running`) or is disabled (`!running`): the host
    /// follows the users in the background, and its store reads need real time, so this polls
    /// every 10 ms for up to 5 seconds.
    async fn notes_once(&self, running: bool) -> crate::instances::InstanceView {
        let ann = user("ann");
        for _ in 0..500 {
            let view = self.manager.owned_by(&ann).get("notes").await.unwrap();
            if matches!(view.status, InstanceStatus::Running) == running {
                return view;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "`notes` never {}",
            if running { "ran" } else { "was disabled" }
        );
    }
}

#[tokio::test]
async fn a_disabled_users_instances_dont_run_until_the_user_is_active_again() {
    use doozers_store::UserState::{Active, Disabled};
    let f = Fixture::start("", &AGENTS, &["notes"]).await;
    f.host.follow_users();
    let ann = user("ann");
    f.manager
        .owned_by(&ann)
        .add("mcp", "notes", mcp("https://notes.example.com/mcp"))
        .await
        .unwrap();
    assert_eq!(f.offered_to("ann-helper", "ann").await.len(), 2);

    f.set_users(Some(Disabled));
    let view = f.notes_once(false).await;
    let InstanceStatus::Disabled(reason) = &view.status else {
        panic!("{view:?}");
    };
    assert!(reason.contains("`ann` is disabled"), "{reason}");
    assert!(f.offered_to("ann-helper", "ann").await.is_empty());
    // Nothing about the instance was lost.
    assert_eq!(view.settings["url"], "https://notes.example.com/mcp");

    f.set_users(Some(Active));
    f.notes_once(true).await;
    assert_eq!(f.offered_to("ann-helper", "ann").await.len(), 2);

    // Restarting an instance while its user is disabled keeps it disabled.
    f.set_users(Some(Disabled));
    f.notes_once(false).await;
    let again = f.manager.owned_by(&ann).restart("notes").await.unwrap();
    assert!(matches!(again.status, InstanceStatus::Disabled(_)));
}

#[tokio::test]
async fn an_admin_disables_a_users_server_and_its_tools_stay_away_until_an_admin_enables_it() {
    use crate::instances::ADMIN_DISABLED;
    let f = Fixture::start("", &AGENTS, &["notes"]).await;
    let ann = user("ann");
    let owned = f.manager.owned_by(&ann);
    owned
        .add("mcp", "notes", mcp("https://notes.example.com/mcp"))
        .await
        .unwrap();
    assert_eq!(f.offered_to("ann-helper", "ann").await.len(), 2);

    let view = owned.set_admin_disabled("notes", true).await.unwrap();
    assert!(view.admin_disabled);
    assert_eq!(
        view.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    assert!(f.offered_to("ann-helper", "ann").await.is_empty());
    // The settings are kept, and the owner can't bring it back by restarting or editing it.
    assert_eq!(view.settings["url"], "https://notes.example.com/mcp");
    let restarted = owned.restart("notes").await.unwrap();
    assert_eq!(
        restarted.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    let edited = owned
        .update("notes", mcp("https://notes.example.com/v2"), None)
        .await
        .unwrap();
    assert_eq!(
        edited.status,
        InstanceStatus::Disabled(ADMIN_DISABLED.to_owned())
    );
    assert!(f.offered_to("ann-helper", "ann").await.is_empty());

    let enabled = owned.set_admin_disabled("notes", false).await.unwrap();
    assert_eq!(enabled.status, InstanceStatus::Running);
    assert_eq!(enabled.settings["url"], "https://notes.example.com/v2");
    assert_eq!(f.offered_to("ann-helper", "ann").await.len(), 2);

    // An admin's delete is the owner's.
    owned.set_admin_disabled("notes", true).await.unwrap();
    owned.remove("notes").await.unwrap();
    assert!(f.manager.list_user_instances().await.unwrap().is_empty());
    assert!(f.offered_to("ann-helper", "ann").await.is_empty());
}

#[tokio::test]
async fn a_user_whose_id_is_used_again_is_followed_as_the_user_they_are_now() {
    use doozers_store::UserState::{Active, Disabled};
    let f = Fixture::start("", &AGENTS, &["notes"]).await;
    f.host.follow_users();
    let ann = user("ann");
    let add = || async {
        f.manager
            .owned_by(&ann)
            .add("mcp", "notes", mcp("https://notes.example.com/mcp"))
            .await
            .unwrap();
    };
    add().await;

    // The user is disabled, and then removed with their instances, as forgetting them does.
    f.set_users(Some(Disabled));
    f.notes_once(false).await;
    f.set_users(None);
    f.manager.owned_by(&ann).remove("notes").await.unwrap();

    // Their id is used again, and the new user adds a server and is disabled: it must stop.
    f.set_users(Some(Active));
    add().await;
    f.notes_once(true).await;
    f.set_users(Some(Disabled));
    f.notes_once(false).await;
}

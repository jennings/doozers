//! Router-level tests of the MCP server pages and the Connections page over the test configuration
//! (the channel `web`, the agents `jeeves` and `bunter`, and the stdio plugin `files` of
//! `doozers.toml`), a real [`InstanceManager`] over the toolset host whose servers never answer,
//! and a fake admin service.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use doozers_proto::admin::v1 as pb;
use doozers_store::InstanceId;
use doozers_types::{Kind, ToolSpec};
use serde_json::{Value, json};

use super::admin::FakeAdmin;
use super::agents::guest;
use super::*;
use crate::agents::{AgentManager, AgentManagerOptions};
use crate::config::{Config, LoadOptions};
use crate::instances::{InstanceManager, InstanceManagerOptions, InstanceStatus, Settings};
use crate::registry::Registry;
use crate::routes::Routes;
use crate::secrets::SecretPath;
use crate::toolsets::{SignIns, ToolsetHost, ToolsetInstanceHost, ToolsetLauncher};

type Manager = InstanceManager<ToolsetInstanceHost>;

const XSS: &str = "<script>alert(1)</script>";

const ESCAPED: &str = "&#60;script&#62;alert(1)&#60;/script&#62;";

/// The fields the stdio plugin `files` has in the tests: a secret `TOKEN` the instance must have,
/// a `MODE` with a default, and an optional `ORG`.
pub(super) const FILES_FIELDS: &str = "[toolset.files.fields.TOKEN]\nlabel = \"Token\"\n\
    secret = true\n[toolset.files.fields.MODE]\ndefault = \"fast\"\n\
    [toolset.files.fields.ORG]\nrequired = false\n";

/// The settings `values` as an add or an edit gives them.
pub(super) fn settings(values: Value) -> Settings {
    Settings {
        values,
        ..Settings::default()
    }
}

/// The settings of a remote server that never answers: nothing listens on the port.
pub(super) fn box_settings() -> Settings {
    settings(json!({ "url": "http://127.0.0.1:9/mcp" }))
}

/// `pairs` as a form body.
fn encode(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// What the fake admin service says about a toolset.
fn plugin(
    instance: &str,
    state: pb::PluginState,
    tools: u32,
    error: Option<&str>,
) -> pb::PluginInstance {
    pb::PluginInstance {
        instance: instance.into(),
        kind: pb::InstanceKind::Toolset.into(),
        state: state.into(),
        tool_count: Some(tools),
        last_error: error.map(str::to_owned),
        ..pb::PluginInstance::default()
    }
}

/// The MCP server pages over a registry of their own, so a test can change `doozers.toml` first.
pub(super) struct Toolsets {
    /// The stored servers the page says were not imported: none unless a test sets some.
    pub(super) not_imported: Vec<crate::toolsets::NotImported>,
    app: WebApp,
    registry: Arc<Registry>,
    pub(super) manager: Arc<Manager>,
    sign_ins: Arc<SignIns>,
    pub(super) secrets: Arc<dyn crate::secrets::SecretProvider>,
    admin: Arc<FakeAdmin>,
}

impl Env {
    /// The MCP server pages of this environment's configuration, plus an agent `wooster` that
    /// lists tools of a server `box`, and `core` (TOML) appended to `doozers.toml`.
    pub(super) async fn toolsets(&self, core: &str) -> Toolsets {
        let root = self.root();
        let wooster = root.agents_dir().join("wooster");
        std::fs::create_dir_all(&wooster).unwrap();
        std::fs::write(
            wooster.join("agent.toml"),
            "models = [\"fake/test-model\"]\ntools = [\"memory_add\", \"box__*\"]\n\
             ask = [\"box__delete_*\"]\n",
        )
        .unwrap();
        let path = root.config_file();
        let toml = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{toml}{core}")).unwrap();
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
        let app = WebApp::new(
            self.channel.clone(),
            self.store.clone(),
            self.blobs.clone(),
            registry.live_config().clone(),
            self.route_list.clone(),
            crate::scheduler::JobChanges::default(),
            self.shutdown.clone(),
        );
        let host = Arc::new(
            ToolsetHost::start(
                ToolsetLauncher::new(
                    root.clone(),
                    root.secret_key_file(),
                    self.secrets.clone(),
                    PathBuf::from("/nonexistent/doozers"),
                    Err("there is no sandbox in tests".to_owned()),
                    self.blobs.clone(),
                ),
                &registry,
            )
            .await,
        );
        let instances = ToolsetInstanceHost::new(
            registry.clone(),
            host.clone(),
            root.clone(),
            self.secrets.clone(),
        );
        let manager = InstanceManager::start(InstanceManagerOptions {
            store: self.store.clone(),
            root: root.clone(),
            secrets: self.secrets.clone(),
            config: registry.live_config().clone(),
            host: instances.clone(),
            agent_lock: Arc::default(),
        })
        .await
        .unwrap();
        instances.bind(&manager);
        let sign_ins = SignIns::new(
            manager.clone(),
            registry.clone(),
            self.secrets.clone(),
            host,
        );
        Toolsets {
            app,
            registry,
            manager,
            sign_ins,
            secrets: self.secrets.clone(),
            admin: Arc::new(FakeAdmin::default()),
            not_imported: Vec::new(),
        }
    }
}

impl Toolsets {
    pub(super) fn router(&self, user: Option<WebUser>) -> axum::Router {
        let builder = self.app.install(RouterBuilder::new());
        let builder = self.app.install_connections(builder, self.sign_ins.clone());
        let app = self
            .app
            .install_toolsets(
                builder,
                self.manager.clone(),
                self.admin.clone(),
                self.registry.clone(),
                self.not_imported.clone(),
            )
            .build();
        match user {
            Some(user) => app.layer(Extension(user)),
            None => app,
        }
    }

    /// `method path` as the owner, with the CSRF token and `pairs` as the form if `pairs` is
    /// given. Every answer is `no-store`. The status, body, and `Location`.
    async fn send(
        &self,
        method: Method,
        path: &str,
        pairs: Option<&[(&str, &str)]>,
    ) -> (StatusCode, String, Option<String>) {
        self.send_as(owner(), method, path, pairs).await
    }

    /// [`Self::send`] as `user`.
    pub(super) async fn send_as(
        &self,
        user: WebUser,
        method: Method,
        path: &str,
        pairs: Option<&[(&str, &str)]>,
    ) -> (StatusCode, String, Option<String>) {
        let form = pairs.map(|pairs| {
            let mut all = vec![("csrf", CSRF)];
            all.extend_from_slice(pairs);
            encode(&all)
        });
        let response = call(self.router(Some(user)), method, path, &[], form.as_deref()).await;
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store", "{path}");
        let status = response.status();
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        (status, body_text(response).await, location)
    }

    pub(super) async fn get(&self, path: &str) -> (StatusCode, String) {
        let (status, html, _) = self.send(Method::GET, path, None).await;
        (status, html)
    }

    pub(super) async fn post(
        &self,
        path: &str,
        pairs: &[(&str, &str)],
    ) -> (StatusCode, String, Option<String>) {
        self.send(Method::POST, path, Some(pairs)).await
    }

    /// `method path` of the agent pages as `user`, over this registry, whose agent forms have a box
    /// for each toolset in the running configuration. The status, body, and `Location`.
    pub(super) async fn agents_as(
        &self,
        env: &Env,
        user: WebUser,
        method: Method,
        path: &str,
        pairs: Option<&[(&str, &str)]>,
    ) -> (StatusCode, String, Option<String>) {
        let manager = Arc::new(AgentManager::new(AgentManagerOptions {
            registry: self.registry.clone(),
            store: env.store.clone(),
            memory_dbs: env.memory_dbs.clone(),
            routes: Arc::new(
                Routes::open(env.store.clone(), self.registry.live_config().clone())
                    .await
                    .unwrap(),
            ),
            jobs: env.jobs.clone(),
            activity: env.activity.clone(),
            lock: Arc::default(),
        }));
        let app = self
            .app
            .install_agents(self.app.install(RouterBuilder::new()), manager)
            .build()
            .layer(Extension(user));
        let form = pairs.map(|pairs| {
            let mut all = vec![("csrf", CSRF)];
            all.extend_from_slice(pairs);
            encode(&all)
        });
        let response = call(app, method, path, &[], form.as_deref()).await;
        let status = response.status();
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        (status, body_text(response).await, location)
    }

    /// The admin's new agent form.
    pub(super) async fn agent_form(&self, env: &Env) -> String {
        let (status, html, _) = self
            .agents_as(env, owner(), Method::GET, "/admin/agents/new", None)
            .await;
        assert_eq!(status, StatusCode::OK);
        html
    }

    /// Makes `users` the users of the registry, who are members: the instances a user owns run
    /// only while the user exists.
    pub(super) fn set_members(&self, users: &[&str]) {
        self.registry.users().set(
            users
                .iter()
                .map(|id| crate::users::User::member(id, &[&format!("web:{id}")]))
                .collect(),
        );
    }

    /// The names of the instances, sorted.
    pub(super) async fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .manager
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|view| view.name)
            .collect();
        names.sort();
        names
    }

    /// The secret stored for the field `key` of the instance `name`.
    async fn secret(&self, name: &str, key: &str) -> Option<String> {
        let id = self.manager.get(name).await.unwrap().id;
        let path = SecretPath::new(format!("instances/{id}/{}", key.to_ascii_lowercase())).unwrap();
        self.secrets
            .get(&path)
            .await
            .unwrap()
            .map(|secret| secret.expose().to_owned())
    }

    /// Whether the running configuration has the toolset `name`.
    fn runs(&self, name: &str) -> bool {
        self.registry
            .config()
            .toolsets
            .keys()
            .any(|n| n.as_str() == name)
    }

    /// The `updated_at` of the instance `name`, as its form carries it.
    async fn updated_at(&self, name: &str) -> String {
        self.manager.get(name).await.unwrap().updated_at.to_string()
    }

    pub(super) async fn add_box(&self, name: &str) {
        self.manager.add("mcp", name, box_settings()).await.unwrap();
    }

    fn set_plugins(&self, plugins: Vec<pb::PluginInstance>) {
        self.admin.status.lock().unwrap().plugins = plugins;
    }
}

/// A form that adds the `mcp` instance `name`, a remote server that never answers.
fn remote_form(name: &str) -> Vec<(&str, &str)> {
    vec![
        ("plugin", "mcp"),
        ("name", name),
        ("f.url", "http://127.0.0.1:9/mcp"),
    ]
}

#[tokio::test]
async fn only_an_admin_gets_the_toolset_pages() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    let before = t.manager.get("box").await.unwrap();
    let cases = [
        (Method::GET, "/admin/mcp-servers"),
        (Method::GET, "/admin/mcp-servers/new"),
        (Method::GET, "/admin/mcp-servers/new?plugin=mcp"),
        (Method::GET, "/admin/mcp-servers/box"),
        (Method::GET, "/admin/mcp-servers/box/edit"),
        (Method::GET, "/admin/mcp-servers/box/remove"),
        (Method::GET, "/admin/mcp-servers/box/rename?new=chest"),
        (Method::POST, "/admin/mcp-servers"),
        (Method::POST, "/admin/mcp-servers/box/edit"),
        (Method::POST, "/admin/mcp-servers/box/remove"),
        (Method::POST, "/admin/mcp-servers/box/rename"),
        (Method::POST, "/admin/mcp-servers/box/restart"),
    ];
    let body = encode(&[
        ("csrf", CSRF),
        ("plugin", "mcp"),
        ("name", "other"),
        ("f.url", "http://127.0.0.1:9/other"),
        ("new", "chest"),
    ]);
    for (method, path) in cases {
        for (user, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(guest()), StatusCode::FORBIDDEN),
        ] {
            let response = call(
                t.router(user),
                method.clone(),
                path,
                &[("x-csrf-token", CSRF)],
                Some(&body),
            )
            .await;
            assert_eq!(response.status(), expected, "{method} {path}");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        }
    }
    assert_eq!(t.names().await, ["box"]);
    assert_eq!(t.manager.get("box").await.unwrap(), before);
}

#[tokio::test]
async fn every_change_needs_the_csrf_token() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    let before = t.manager.get("box").await.unwrap();
    let updated = t.updated_at("box").await;
    let form = encode(&[
        ("plugin", "mcp"),
        ("name", "other"),
        ("updated_at", updated.as_str()),
        ("f.url", "http://127.0.0.1:9/other"),
        ("new", "chest"),
    ]);
    for path in [
        "/admin/mcp-servers",
        "/admin/mcp-servers/box/edit",
        "/admin/mcp-servers/box/remove",
        "/admin/mcp-servers/box/rename",
        "/admin/mcp-servers/box/restart",
        "/connections/box/sign-out",
    ] {
        for (headers, body) in [
            // No token, a wrong token in the form, and a wrong one in the header.
            (vec![], form.clone()),
            (vec![], format!("csrf=wrong&{form}")),
            (
                vec![("x-csrf-token", "wrong")],
                format!("csrf={CSRF}&{form}"),
            ),
        ] {
            let response = call(
                t.router(Some(owner())),
                Method::POST,
                path,
                &headers,
                Some(&body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
    }
    assert_eq!(t.names().await, ["box"]);
    assert_eq!(t.manager.get("box").await.unwrap(), before);
    // The token may come in the header instead of the form, like the other pages.
    let response = call(
        t.router(Some(owner())),
        Method::POST,
        "/admin/mcp-servers/box/restart",
        &[("x-csrf-token", CSRF)],
        Some(""),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = call(
        t.router(Some(owner())),
        Method::POST,
        "/admin/mcp-servers/box/remove",
        &[("x-csrf-token", CSRF)],
        Some(""),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(t.names().await.is_empty());
}

#[tokio::test]
async fn the_list_shows_both_kinds_with_state_tools_errors_and_why_one_is_disabled() {
    let env = env().await;
    // A row of a plugin that doesn't exist, as after its table is removed from `doozers.toml`.
    env.store
        .instance_create(
            Kind::Toolset,
            "gone",
            "gone-plugin",
            &json!({ "TOKEN": "x" }),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let t = env.toolsets(FILES_FIELDS).await;
    let (_, html) = t.get("/admin/mcp-servers").await;
    assert!(html.contains(r#"id="toolset-gone""#), "{html}");
    t.add_box("box").await;
    t.manager
        .add(
            "mcp",
            "remote",
            settings(json!({ "url": "https://mcp.example.com/mcp" })),
        )
        .await
        .unwrap();
    t.manager
        .add("files", "work", settings(json!({ "TOKEN": "t-work" })))
        .await
        .unwrap();
    t.set_plugins(vec![
        plugin("work", pb::PluginState::Running, 4, None),
        plugin(
            "box",
            pb::PluginState::Failed,
            0,
            Some(&format!("cannot connect {XSS}")),
        ),
        plugin("remote", pb::PluginState::Idle, 2, None),
    ]);
    let (status, html) = t.get("/admin/mcp-servers").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<a href="/admin/mcp-servers" aria-current="page">MCP servers<span class="sr-only"> (shared by all users)</span></a>"#,
        r#"<a class="button button-primary" href="/admin/mcp-servers/new">New MCP server</a>"#,
        r#"<a href="/admin/mcp-servers/box">box</a>"#,
        r#"<a href="/admin/mcp-servers/work">work</a>"#,
        // The plugin of each instance: the built-in, and the table of doozers.toml.
        r#"<td data-label="Plugin" class="secondary m-meta"><code>mcp</code></td>"#,
        r#"<td data-label="Plugin" class="secondary m-meta"><code>files</code></td>"#,
        r#"<td data-label="State" class="m-aside"><span class="pill pill-bad">failed</span></td>"#,
        r#"<td data-label="State" class="m-aside"><span class="pill pill-ok">running</span></td>"#,
        r#"<td data-label="State" class="m-aside"><span class="pill pill-ok">idle</span></td>"#,
        r#"<td data-label="Tools" class="secondary m-meta m-label">4</td>"#,
        r#"<td data-label="Tools" class="secondary m-meta m-label">2</td>"#,
        &format!("cannot connect {ESCAPED}"),
        // An instance that doesn't run says why.
        r#"<span class="pill pill-warn">disabled</span>"#,
        "no toolset plugin `gone-plugin`",
        r#"href="/admin/mcp-servers/box/edit""#,
        r#"href="/admin/mcp-servers/box/remove""#,
        r#"href="/admin/mcp-servers/work/edit""#,
        // Each row's actions name the server.
        r#"aria-label="Edit box">Edit</a>"#,
        r#"aria-label="Remove box">Remove</a>"#,
        r#"aria-label="Edit work">Edit</a>"#,
        r#"aria-label="Remove work">Remove</a>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains(XSS), "{html}");
    // Neither the stdio plugin nor the built-in is listed as an instance.
    assert!(!html.contains(r#"id="toolset-files""#), "{html}");
    assert!(!html.contains(r#"id="toolset-mcp""#), "{html}");
}

#[tokio::test]
async fn the_new_page_lets_the_admin_pick_the_plugin_and_shows_the_mcp_form() {
    let env = env().await;
    let t = env.toolsets(FILES_FIELDS).await;
    let (status, html) = t.get("/admin/mcp-servers/new").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<form class="card form" method="get" action="/admin/mcp-servers/new">"#,
        r#"<select id="plugin" name="plugin">"#,
        // The built-in is the default.
        r#"<option value="mcp" selected>mcp</option>"#,
        r#"<option value="files">files</option>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }

    // The form of the built-in plugin: its fields, a write-only box for each secret, and nothing
    // that looks like a value already filled in.
    let (status, html) = t.get("/admin/mcp-servers/new?plugin=mcp").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"<form class="card form form-wide" method="post" action="/admin/mcp-servers">"#,
        &format!(r#"name="csrf" value="{CSRF}""#),
        r#"name="plugin" value="mcp""#,
        r#"id="name" name="name""#,
        r#"id="field-url" name="f.url""#,
        r#"<select id="field-auth_method" name="f.auth_method">"#,
        r#"<option value="none">No authentication</option>"#,
        r#"<option value="bearer">Bearer token</option>"#,
        r#"<option value="basic">Basic: user name and password</option>"#,
        r#"<option value="oauth">OAuth: each user signs in</option>"#,
        r#"<input type="password" id="field-bearer_token" name="f.bearer_token" autocomplete="off">"#,
        r#"<input type="password" id="field-basic-password" name="f.basic.password" autocomplete="off">"#,
        r#"<input type="password" id="field-oauth-client_secret" name="f.oauth.client_secret" autocomplete="off">"#,
        r#"name="f.oauth.scopes""#,
        r#"name="f.insecure""#,
        r#"name="f.deadline""#,
        r#"name="f.parallel""#,
        r#"name="f.skills""#,
        "It can't be <code>new</code>.",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // A blank choice is the plugin's default, which the help text names.
    assert!(
        html.contains(r#"<option value="" selected>Default</option>"#),
        "{html}"
    );

    // The form of a stdio plugin has the plugin's own fields.
    let (status, html) = t.get("/admin/mcp-servers/new?plugin=files").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        r#"name="plugin" value="files""#,
        r#"<label for="field-TOKEN">Token</label>"#,
        r#"<input type="password" id="field-TOKEN" name="f.TOKEN" autocomplete="off" required>"#,
        r#"name="f.MODE" value="" class="mono" placeholder="fast""#,
        r#"name="f.ORG""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("f.url"), "{html}");

    // A plugin that isn't there has no form.
    let (status, html) = t.get("/admin/mcp-servers/new?plugin=nothing").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("no toolset plugin `nothing`"), "{html}");
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[("plugin", "nothing"), ("name", "box")],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("no toolset plugin `nothing`"), "{html}");
    assert!(t.names().await.is_empty());
}

#[tokio::test]
async fn creating_an_mcp_server_stores_it_starts_it_and_gives_agents_a_box_for_it() {
    let env = env().await;
    let t = env.toolsets("").await;
    assert!(!t.agent_form(&env).await.contains("box__*"));

    let (status, _, location) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "mcp"),
                ("name", "box"),
                ("f.url", "http://mcp.example.com/mcp"),
                ("f.insecure", "true"),
                ("f.auth_method", "bearer"),
                ("f.bearer_token", "s3cr3t-value"),
                ("f.deadline", "90s"),
                ("f.parallel", "true"),
                ("f.skills", "/srv/skills\r\n\r\n"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/mcp-servers/box"));
    let view = t.manager.get("box").await.unwrap();
    assert_eq!(view.plugin, "mcp");
    assert_eq!(
        view.settings,
        json!({
            "url": "http://mcp.example.com/mcp",
            "insecure": true,
            "auth_method": "bearer",
            "deadline": "90s",
            "parallel": true,
            "skills": ["/srv/skills"],
        })
    );
    // The token isn't in the settings: it is in the secret store, at the instance's own path.
    assert_eq!(
        t.secret("box", "bearer_token").await.as_deref(),
        Some("s3cr3t-value")
    );
    // It is running: in the live configuration, so the agent form offers its box at once.
    assert!(t.runs("box"));
    assert!(t.agent_form(&env).await.contains("box__*"));

    // Without authentication, only the URL is stored.
    let (status, _, _) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "mcp"),
                ("name", "remote"),
                ("f.url", "https://mcp.example.com/mcp"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.manager.get("remote").await.unwrap().settings,
        json!({ "url": "https://mcp.example.com/mcp" })
    );
    assert_eq!(t.secret("remote", "bearer_token").await, None);
}

#[tokio::test]
async fn two_instances_of_one_stdio_plugin_have_each_their_own_values_and_secrets() {
    let env = env().await;
    let t = env.toolsets(FILES_FIELDS).await;
    for (name, extra) in [
        ("work", vec![("f.TOKEN", "t-work"), ("f.ORG", "acme")]),
        ("home", vec![("f.TOKEN", "t-home"), ("f.MODE", "slow")]),
    ] {
        let mut form = vec![("plugin", "files"), ("name", name)];
        form.extend(extra);
        let (status, html, location) = t.post("/admin/mcp-servers", &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{name}: {html}");
        assert_eq!(
            location.as_deref(),
            Some(format!("/admin/mcp-servers/{name}").as_str())
        );
    }
    assert_eq!(t.names().await, ["home", "work"]);
    let (work, home) = (
        t.manager.get("work").await.unwrap(),
        t.manager.get("home").await.unwrap(),
    );
    assert_ne!(work.id, home.id);
    assert!(work.status == InstanceStatus::Running && home.status == InstanceStatus::Running);
    // Each has its own values. The secret is in the secret store, not in the settings.
    assert_eq!(work.settings, json!({ "ORG": "acme" }));
    assert_eq!(home.settings, json!({ "MODE": "slow" }));
    assert_eq!(t.secret("work", "TOKEN").await.as_deref(), Some("t-work"));
    assert_eq!(t.secret("home", "TOKEN").await.as_deref(), Some("t-home"));
    // Both run, each under its own name.
    assert!(t.runs("work") && t.runs("home"));

    // Each page shows its own values and says a secret is stored without showing it.
    let (_, html) = t.get("/admin/mcp-servers/work").await;
    for expected in [
        "<h1>work</h1>",
        "<dt>Plugin</dt>\n<dd><code>files</code></dd>",
        "<dt>Token</dt>\n<dd><code>stored</code></dd>",
        "<dt>ORG</dt>\n<dd><code>acme</code></dd>",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    let (_, other) = t.get("/admin/mcp-servers/home").await;
    assert!(other.contains("<code>slow</code>"), "{other}");
    assert!(!other.contains("acme"), "{other}");
    for html in [&html, &other] {
        assert!(
            !html.contains("t-work") && !html.contains("t-home"),
            "{html}"
        );
    }

    // A required field the instance leaves blank is refused at the field, and nothing is stored.
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[("plugin", "files"), ("name", "bare"), ("f.ORG", "kept")],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(r#"role="alert">TOKEN: "#), "{html}");
    assert!(html.contains(r#"name="f.ORG" value="kept""#), "{html}");
    assert_eq!(t.names().await, ["home", "work"]);

    // Editing one leaves the other alone. A blank secret keeps the stored value.
    let (_, html) = t.get("/admin/mcp-servers/work/edit").await;
    for expected in [
        r#"name="plugin" value="files""#,
        r#"name="f.ORG" value="acme""#,
        r#"placeholder="stored; leave blank to keep it""#,
        r#"<code class="field-value">work</code>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("t-work"), "{html}");
    let updated = t.updated_at("work").await;
    let (status, _, _) = t
        .post(
            "/admin/mcp-servers/work/edit",
            &[
                ("plugin", "files"),
                ("updated_at", updated.as_str()),
                ("f.ORG", "globex"),
                ("f.TOKEN", ""),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.manager.get("work").await.unwrap().settings,
        json!({ "ORG": "globex" })
    );
    assert_eq!(t.secret("work", "TOKEN").await.as_deref(), Some("t-work"));
    assert_eq!(t.manager.get("home").await.unwrap(), home);
    assert_eq!(t.secret("home", "TOKEN").await.as_deref(), Some("t-home"));
    // A typed secret replaces it, for that instance only.
    let updated = t.updated_at("work").await;
    let (status, _, _) = t
        .post(
            "/admin/mcp-servers/work/edit",
            &[
                ("updated_at", updated.as_str()),
                ("f.ORG", "globex"),
                ("f.TOKEN", "t-new"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.secret("work", "TOKEN").await.as_deref(), Some("t-new"));
    assert_eq!(t.secret("home", "TOKEN").await.as_deref(), Some("t-home"));

    // Removing one deletes its secret and leaves the other running.
    let (status, _, _) = t.post("/admin/mcp-servers/work/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.names().await, ["home"]);
    assert!(t.runs("home") && !t.runs("work"));
    let path = SecretPath::new(format!("instances/{}/token", work.id)).unwrap();
    assert!(t.secrets.get(&path).await.unwrap().is_none());
    assert_eq!(t.secret("home", "TOKEN").await.as_deref(), Some("t-home"));
}

#[tokio::test]
async fn an_authentication_method_without_its_credential_is_refused_at_the_field() {
    let env = env().await;
    let t = env.toolsets("").await;
    let url = "https://mcp.example.com/mcp";
    for (method, extra, field, error) in [
        (
            "bearer",
            vec![("f.oauth.client_id", "client-1")],
            "bearer_token",
            "enter the token",
        ),
        (
            "basic",
            vec![("f.basic.username", "alice")],
            "basic.password",
            "enter the password",
        ),
        (
            "basic",
            vec![("f.basic.password", "pw-typed-77")],
            "basic.username",
            "enter the user name",
        ),
        (
            "basic",
            vec![
                ("f.basic.username", "a:b"),
                ("f.basic.password", "pw-typed-77"),
            ],
            "basic.username",
            "colon",
        ),
    ] {
        let mut form = vec![
            ("plugin", "mcp"),
            ("name", "bad"),
            ("f.url", url),
            ("f.auth_method", method),
        ];
        form.extend(extra);
        let (status, html, _) = t.post("/admin/mcp-servers", &form).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {field}");
        assert!(html.contains(error), "{error}\n{html}");
        assert!(
            html.contains(&format!(r#"<p class="warn-text">{field}: "#))
                || html.contains(&format!(r#"role="alert">{field}: "#)),
            "{field}\n{html}"
        );
        // What was typed comes back, except a secret.
        assert!(
            html.contains(&format!(r#"<option value="{method}" selected>"#)),
            "{html}"
        );
        assert!(
            html.contains(&format!(r#"name="f.url" value="{url}""#)),
            "{html}"
        );
        assert!(!html.contains("pw-typed-77"), "{html}");
    }
    assert!(t.names().await.is_empty());
}

#[tokio::test]
async fn an_invalid_form_keeps_its_values_and_names_the_key() {
    let env = env().await;
    let t = env.toolsets("").await;
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "mcp"),
                ("name", "box"),
                ("f.url", "https://mcp.example.com/mcp"),
                ("f.auth_method", "oauth"),
                ("f.oauth.scopes", "repo\nread:org"),
                ("f.deadline", "soon"),
                ("f.parallel", "true"),
                ("f.skills", "/keep/me\n/and/me"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for expected in [
        "deadline: ",
        r#"id="name" name="name" value="box""#,
        r#"id="field-url" name="f.url" value="https://mcp.example.com/mcp""#,
        r#"<option value="oauth" selected>"#,
        r#"name="f.deadline" value="soon""#,
        r#"<option value="true" selected>"#,
        "/keep/me\n/and/me</textarea>",
        "repo\nread:org</textarea>",
        &format!(r#"name="csrf" value="{CSRF}""#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // A URL that isn't one, and plain http to another machine. A token typed into a form that is
    // refused isn't shown again.
    for (url, error) in [
        ("not a url", "url: "),
        ("http://mcp.example.com/mcp", "url: "),
    ] {
        let (status, html, _) = t
            .post(
                "/admin/mcp-servers",
                &[
                    ("plugin", "mcp"),
                    ("name", "box"),
                    ("f.url", url),
                    ("f.auth_method", "bearer"),
                    ("f.bearer_token", "typed-token-31"),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
        assert!(html.contains(error), "{error}\n{html}");
        assert!(!html.contains("typed-token-31"), "{html}");
        assert!(
            html.contains(&format!(r#"name="f.url" value="{url}""#)),
            "{html}"
        );
    }
    // Nothing was stored or started.
    assert!(t.names().await.is_empty());
    assert!(!t.runs("box"));
}

#[tokio::test]
async fn a_taken_name_is_a_conflict_and_a_bad_name_is_not() {
    let env = env().await;
    let t = env.toolsets("").await;
    let (status, _, _) = t.post("/admin/mcp-servers", &remote_form("box")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // The name is taken, ignoring case.
    for name in ["box", "BOX"] {
        let (status, html, _) = t.post("/admin/mcp-servers", &remote_form(name)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}");
        assert!(
            html.contains("there is already an instance with that name"),
            "{html}"
        );
        assert!(
            html.contains(&format!(r#"id="name" name="name" value="{name}""#)),
            "{html}"
        );
    }
    // A name that can't be one is an invalid value; so is the address of the form.
    for name in ["", "two words", "new", "NEW", "a__b"] {
        let (status, _, _) = t.post("/admin/mcp-servers", &remote_form(name)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name:?}");
    }
    assert_eq!(t.names().await, ["box"]);

    // The channel `web` is another kind of instance, so its name is free for a toolset.
    let (status, _, _) = t.post("/admin/mcp-servers", &remote_form("web")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.names().await, ["box", "web"]);
}

#[tokio::test]
async fn editing_replaces_the_settings_and_a_stale_edit_is_refused() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.manager
        .add(
            "mcp",
            "box",
            settings(json!({ "url": "http://127.0.0.1:9/v1", "deadline": "30m" })),
        )
        .await
        .unwrap();
    let loaded = t.updated_at("box").await;

    let (status, html) = t.get("/admin/mcp-servers/box/edit").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "<h1>Edit box</h1>",
        r#"action="/admin/mcp-servers/box/edit""#,
        &format!(r#"name="updated_at" value="{loaded}""#),
        r#"name="f.url" value="http://127.0.0.1:9/v1""#,
        r#"name="f.deadline" value="30m""#,
        r#"<code class="field-value">box</code>"#,
        r#"<a href="/admin/mcp-servers/box/rename">Rename the MCP server</a>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // The name can't be changed here.
    assert!(!html.contains(r#"name="name""#), "{html}");

    async fn edit(t: &Toolsets, url: &str, updated: &str) -> (StatusCode, String, Option<String>) {
        t.post(
            "/admin/mcp-servers/box/edit",
            &[
                ("updated_at", updated),
                ("f.url", url),
                ("f.deadline", "10m"),
            ],
        )
        .await
    }
    let (status, _, location) = edit(&t, "http://127.0.0.1:9/v2", &loaded).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/mcp-servers/box"));
    let v2 = json!({ "url": "http://127.0.0.1:9/v2", "deadline": "10m" });
    assert_eq!(t.manager.get("box").await.unwrap().settings, v2);
    assert_ne!(t.updated_at("box").await, loaded);

    // The form was loaded before that change, so this one is refused, with the values typed and
    // a way to reload.
    let (status, html, _) = edit(&t, "http://127.0.0.1:9/v3", &loaded).await;
    assert_eq!(status, StatusCode::CONFLICT);
    for expected in [
        "the instance was changed since it was loaded",
        r#"<a href="/admin/mcp-servers/box/edit">Reload the current values</a>"#,
        r#"name="f.url" value="http://127.0.0.1:9/v3""#,
        &format!(r#"name="updated_at" value="{loaded}""#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert_eq!(t.manager.get("box").await.unwrap().settings, v2);

    // An invalid edit is shown again with its key (400), and changes nothing. So is an
    // `updated_at` that isn't a time.
    let now = t.updated_at("box").await;
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers/box/edit",
            &[
                ("updated_at", now.as_str()),
                ("f.url", "http://127.0.0.1:9/v2"),
                ("f.deadline", "never"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("deadline: "), "{html}");
    assert!(
        html.contains(r#"name="f.deadline" value="never""#),
        "{html}"
    );
    let (status, html, _) = edit(&t, "http://127.0.0.1:9/v2", "yesterday").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("a time: reload the form"), "{html}");
    assert_eq!(t.manager.get("box").await.unwrap().settings, v2);
    // An instance that isn't there is a 404.
    let (status, _) = t.get("/admin/mcp-servers/nothing/edit").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn removing_lists_the_agents_that_mention_the_server_then_removes_it() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    t.add_box("other").await;
    assert!(t.agent_form(&env).await.contains("box__*"));

    let (status, html) = t.get("/admin/mcp-servers/box/remove").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "<h1>Remove box?</h1>",
        r#"<a href="/admin/agents/wooster/edit">wooster</a>"#,
        "<code>box__*</code>",
        "<code>box__delete_*</code>",
        r#"action="/admin/mcp-servers/box/remove""#,
        &format!(r#"name="csrf" value="{CSRF}""#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(
        !html.contains("jeeves") && !html.contains("bunter"),
        "{html}"
    );
    // A server no agent mentions says so. Looking at the page removes nothing.
    let (_, html) = t.get("/admin/mcp-servers/other/remove").await;
    assert!(
        html.contains("No agent's tools or ask-first list mentions"),
        "{html}"
    );
    assert_eq!(t.names().await, ["box", "other"]);

    let (status, _, location) = t.post("/admin/mcp-servers/box/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/mcp-servers"));
    assert_eq!(t.names().await, ["other"]);
    assert!(!t.runs("box"));
    assert!(!t.agent_form(&env).await.contains("box__*"));
    // The agent's settings are left alone, and the server is gone.
    assert!(
        t.registry
            .config()
            .agents
            .values()
            .any(|agent| agent.tools.iter().any(|tool| tool == "box__*"))
    );
    let (status, _) = t.get("/admin/mcp-servers/box").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = t.post("/admin/mcp-servers/box/remove", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn values_are_escaped() {
    let env = env().await;
    let t = env.toolsets("").await;
    // On the form that shows an error.
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "mcp"),
                ("name", XSS),
                ("f.url", XSS),
                ("f.auth_method", "bearer"),
                ("f.bearer_token", XSS),
                ("f.deadline", XSS),
                ("f.skills", XSS),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(ESCAPED), "{html}");
    assert!(!html.contains(XSS), "{html}");

    // On every page of a stored instance.
    t.manager
        .add(
            "mcp",
            "box",
            settings(json!({
                "url": "http://127.0.0.1:9/mcp",
                "skills": [format!("/srv/{XSS}")],
            })),
        )
        .await
        .unwrap();
    t.set_plugins(vec![plugin(
        "box",
        pb::PluginState::Failed,
        0,
        Some(&format!("broken {XSS}")),
    )]);
    t.registry.tools().set_toolset_tools(
        &InstanceName::new("box").unwrap(),
        vec![ToolSpec {
            name: "read".into(),
            description: format!("Reads {XSS}"),
            input_schema: json!({ "type": "object" }),
        }],
    );
    for path in [
        "/admin/mcp-servers",
        "/admin/mcp-servers/box",
        "/admin/mcp-servers/box/edit",
        "/admin/mcp-servers/box/remove",
    ] {
        let (status, html) = t.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.contains(XSS), "{path}\n{html}");
        if path != "/admin/mcp-servers/box/remove" {
            assert!(html.contains(ESCAPED), "{path}\n{html}");
        }
    }
}

#[tokio::test]
async fn a_secret_never_appears_in_the_html_and_a_blank_box_keeps_it() {
    let env = env().await;
    let t = env.toolsets("").await;
    let url = "https://mcp.example.com/mcp";
    for (name, extra) in [
        (
            "remote",
            vec![
                ("f.auth_method", "bearer"),
                ("f.bearer_token", "tok-9f8e7d"),
            ],
        ),
        (
            "wiki",
            vec![
                ("f.auth_method", "basic"),
                ("f.basic.username", " alice "),
                ("f.basic.password", "pw:9f8e7d"),
            ],
        ),
        (
            "notes",
            vec![
                ("f.auth_method", "oauth"),
                ("f.oauth.client_id", "doozers"),
                ("f.oauth.client_secret", "client-secret-42"),
            ],
        ),
    ] {
        let mut form = vec![("plugin", "mcp"), ("name", name), ("f.url", url)];
        form.extend(extra);
        let (status, html, _) = t.post("/admin/mcp-servers", &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{name}: {html}");
    }
    assert_eq!(
        t.manager.get("wiki").await.unwrap().settings,
        json!({ "url": url, "auth_method": "basic", "basic": { "username": "alice" } })
    );
    let secrets = ["tok-9f8e7d", "pw:9f8e7d", "client-secret-42"];
    let mut pages = vec!["/admin/mcp-servers".to_owned()];
    for name in ["remote", "wiki", "notes"] {
        pages.push(format!("/admin/mcp-servers/{name}"));
        pages.push(format!("/admin/mcp-servers/{name}/edit"));
        pages.push(format!("/admin/mcp-servers/{name}/remove"));
    }
    pages.push("/connections".to_owned());
    for path in &pages {
        let (status, html) = t.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        for secret in secrets {
            assert!(!html.contains(secret), "{path} shows {secret}\n{html}");
        }
    }
    // The pages say there is one.
    let (_, html) = t.get("/admin/mcp-servers/remote").await;
    assert!(
        html.contains("<dt>Bearer token</dt>\n<dd><code>stored</code></dd>"),
        "{html}"
    );
    let (_, html) = t.get("/admin/mcp-servers/wiki").await;
    for expected in [
        "<dt>User name</dt>\n<dd><code>alice</code></dd>",
        "<dt>Password</dt>\n<dd><code>stored</code></dd>",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    let (_, html) = t.get("/admin/mcp-servers/remote/edit").await;
    for expected in [
        r#"<option value="bearer" selected>"#,
        r#"placeholder="stored; leave blank to keep it""#,
        "A value is stored. Doozers never shows it again",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }

    // Saving with the box blank keeps the secret; typing one replaces it.
    for (typed, kept) in [("", "tok-9f8e7d"), ("new-token-55", "new-token-55")] {
        let updated = t.updated_at("remote").await;
        let (status, html, _) = t
            .post(
                "/admin/mcp-servers/remote/edit",
                &[
                    ("updated_at", updated.as_str()),
                    ("f.url", url),
                    ("f.auth_method", "bearer"),
                    ("f.bearer_token", typed),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
        assert_eq!(
            t.secret("remote", "bearer_token").await.as_deref(),
            Some(kept)
        );
    }
    // A secret the admin ticks "remove" for is deleted.
    let updated = t.updated_at("notes").await;
    let (_, html) = t.get("/admin/mcp-servers/notes/edit").await;
    assert!(
        html.contains(r#"name="clear.oauth.client_secret""#),
        "{html}"
    );
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers/notes/edit",
            &[
                ("updated_at", updated.as_str()),
                ("f.url", url),
                ("f.auth_method", "oauth"),
                ("f.oauth.client_id", "doozers"),
                ("clear.oauth.client_secret", "on"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    assert_eq!(t.secret("notes", "oauth.client_secret").await, None);
    // The other instances' secrets stay.
    assert_eq!(
        t.secret("wiki", "basic.password").await.as_deref(),
        Some("pw:9f8e7d")
    );
}

#[tokio::test]
async fn the_server_page_shows_settings_state_and_tools_and_restarts() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.manager
        .add(
            "mcp",
            "box",
            settings(json!({
                "url": "http://127.0.0.1:9/mcp",
                "auth_method": "bearer",
                "bearer_token": "s3cr3t-value",
                "deadline": "90s",
                "parallel": true,
                "skills": ["/srv/skills"],
            })),
        )
        .await
        .unwrap();
    t.set_plugins(vec![plugin("box", pb::PluginState::Running, 2, None)]);
    t.registry.tools().set_toolset_tools(
        &InstanceName::new("box").unwrap(),
        vec![
            ToolSpec {
                name: "read".into(),
                description: "Read a <b>file</b>.".into(),
                input_schema: json!({ "type": "object" }),
            },
            ToolSpec {
                name: "write".into(),
                description: "Write a file.".into(),
                input_schema: json!({ "type": "object" }),
            },
        ],
    );
    let (status, html) = t.get("/admin/mcp-servers/box").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "<h1>box</h1>",
        "<dt>Plugin</dt>\n<dd><code>mcp</code></dd>",
        r#"<dd><span class="pill pill-ok">running</span>"#,
        "<dt>URL</dt>\n<dd><code>http://127.0.0.1:9/mcp</code></dd>",
        "<dt>Bearer token</dt>\n<dd><code>stored</code></dd>",
        "<code>90s</code>",
        "<code>true</code>",
        "<code>/srv/skills</code>",
        "<dt>Added</dt>",
        "<dt>Changed</dt>",
        "<code>box__read</code>",
        "Read a &#60;b&#62;file&#60;/b&#62;.",
        "<code>box__write</code>",
        r#"href="/admin/mcp-servers/box/edit""#,
        r#"href="/admin/mcp-servers/box/rename""#,
        r#"href="/admin/mcp-servers/box/remove""#,
        r#"action="/admin/mcp-servers/box/restart""#,
        &format!(r#"name="csrf" value="{CSRF}""#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("<b>file</b>"), "{html}");
    assert!(!html.contains("s3cr3t-value"), "{html}");
    // No sign-in callback: the server doesn't use OAuth.
    assert!(!html.contains("Sign-in callback"), "{html}");

    // Restart starts it over, then comes back here. The name may be in any case.
    let before = t.manager.get("box").await.unwrap();
    for name in ["box", "BOX"] {
        let (status, _, location) = t
            .post(&format!("/admin/mcp-servers/{name}/restart"), &[])
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{name}");
        assert_eq!(location.as_deref(), Some("/admin/mcp-servers/box"));
    }
    let after = t.manager.get("box").await.unwrap();
    assert_eq!(
        (after.settings, after.status),
        (before.settings, before.status)
    );
    assert!(t.runs("box"));
    // An instance that is gone is a 404.
    let (status, html, _) = t.post("/admin/mcp-servers/nothing/restart", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(html.contains("No such MCP server"), "{html}");
    let (status, _) = t.get("/admin/mcp-servers/nothing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_oauth_server_page_shows_the_callback_to_register_with_a_copy_button() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.manager
        .add(
            "mcp",
            "notes",
            settings(json!({
                "url": "http://127.0.0.1:9/mcp",
                "auth_method": "oauth",
                "oauth": { "client_id": "doozers", "scopes": ["repo", "read:org"] },
            })),
        )
        .await
        .unwrap();
    let (status, html) = t.get("/admin/mcp-servers/notes").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "<dt>Sign-in callback</dt>",
        r#"<div class="input-group">"#,
        r#"<input id="callback" class="mono" readonly value=""#,
        "/connections/notes/callback\">",
        r#"data-copy-from="callback""#,
        "/static/copy-button-",
        "<code>repo, read:org</code>",
        r#"<a href="/connections">Connections</a>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
}

/// The form's script hides the settings of the other authentication methods, so the browser
/// doesn't submit them. The manager drops them anyway, and deletes their secrets, so a post from
/// a browser without the script (or a stale form) can't keep a credential the chosen method
/// doesn't use.
#[tokio::test]
async fn credentials_the_chosen_authentication_does_not_use_are_dropped_and_deleted() {
    let env = env().await;
    let t = env.toolsets("").await;
    let url = "https://mcp.example.com/mcp";
    let all = [
        ("f.bearer_token", "tok-1"),
        ("f.basic.username", "alice"),
        ("f.basic.password", "pw-1"),
        ("f.oauth.client_id", "client-1"),
        ("f.oauth.client_secret", "cs-1"),
        ("f.oauth.scopes", "repo"),
    ];
    for (name, method) in [
        ("bearer", "bearer"),
        ("basic", "basic"),
        ("oauth", "oauth"),
        ("none", "none"),
    ] {
        let mut form = vec![
            ("plugin", "mcp"),
            ("name", name),
            ("f.url", url),
            ("f.auth_method", method),
        ];
        form.extend(all);
        let (status, html, _) = t.post("/admin/mcp-servers", &form).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{name}: {html}");
    }
    let settings = |name: &str| {
        let t = &t;
        let name = name.to_owned();
        async move { t.manager.get(&name).await.unwrap().settings }
    };
    assert_eq!(
        settings("bearer").await,
        json!({ "url": url, "auth_method": "bearer" })
    );
    assert_eq!(
        settings("basic").await,
        json!({ "url": url, "auth_method": "basic", "basic": { "username": "alice" } })
    );
    assert_eq!(
        settings("oauth").await,
        json!({ "url": url, "auth_method": "oauth",
                "oauth": { "client_id": "client-1", "scopes": ["repo"] } })
    );
    assert_eq!(
        settings("none").await,
        json!({ "url": url, "auth_method": "none" })
    );
    // Only the chosen method's secret is stored.
    for (name, bearer, basic, oauth) in [
        ("bearer", Some("tok-1"), None, None),
        ("basic", None, Some("pw-1"), None),
        ("oauth", None, None, Some("cs-1")),
        ("none", None, None, None),
    ] {
        assert_eq!(t.secret(name, "bearer_token").await.as_deref(), bearer);
        assert_eq!(t.secret(name, "basic.password").await.as_deref(), basic);
        assert_eq!(
            t.secret(name, "oauth.client_secret").await.as_deref(),
            oauth
        );
    }

    // Choosing another method on an edit deletes the old method's secret.
    let updated = t.updated_at("bearer").await;
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers/bearer/edit",
            &[
                ("updated_at", updated.as_str()),
                ("f.url", url),
                ("f.auth_method", "basic"),
                ("f.basic.username", "bob"),
                ("f.basic.password", "pw-2"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    assert_eq!(t.secret("bearer", "bearer_token").await, None);
    assert_eq!(
        t.secret("bearer", "basic.password").await.as_deref(),
        Some("pw-2")
    );

    // The form shows a method's settings only while it is chosen.
    let (_, html) = t.get("/admin/mcp-servers/bearer/edit").await;
    for expected in [
        r#"data-show-when="field-auth_method=basic""#,
        r#"data-show-when="field-auth_method=bearer""#,
        r#"data-show-when="field-auth_method=oauth""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(html.contains("choice-fields-"), "{html}");
}

#[tokio::test]
async fn a_post_that_describes_a_program_to_run_is_refused_and_stores_nothing() {
    let env = env().await;
    let t = env.toolsets("").await;
    // The form of `mcp` has no program to run: such keys are not settings, and there is no URL.
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "mcp"),
                ("name", "shell"),
                ("command", "/bin/sh"),
                ("args", "-c\nid"),
                ("f.command", "/bin/sh"),
                ("unsandboxed", "on"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("url: is required"), "{html}");
    // A program is a plugin of `doozers.toml`: a name that is none can't be chosen.
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "shell"),
                ("name", "shell"),
                ("f.command", "/bin/sh"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("no toolset plugin `shell`"), "{html}");
    assert!(t.names().await.is_empty());
}

#[tokio::test]
async fn another_server_needs_the_basic_password_typed_again() {
    let env = env().await;
    let t = env.toolsets("").await;
    let url = "https://mcp.example.com/mcp";
    let (status, html, _) = t
        .post(
            "/admin/mcp-servers",
            &[
                ("plugin", "mcp"),
                ("name", "wiki"),
                ("f.url", url),
                ("f.auth_method", "basic"),
                ("f.basic.username", " alice "),
                ("f.basic.password", "pw:9f8e7d"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    assert_eq!(
        t.secret("wiki", "basic.password").await.as_deref(),
        Some("pw:9f8e7d")
    );

    let edit = |user: &'static str, url: &'static str, password: &'static str| {
        let t = &t;
        async move {
            let updated = t.updated_at("wiki").await;
            t.post(
                "/admin/mcp-servers/wiki/edit",
                &[
                    ("updated_at", updated.as_str()),
                    ("f.url", url),
                    ("f.auth_method", "basic"),
                    ("f.basic.username", user),
                    ("f.basic.password", password),
                ],
            )
            .await
        }
    };
    // The same server, another path, another user name: a blank password keeps the stored one.
    let (status, html, _) = edit("bob", "https://mcp.example.com/v2/mcp", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    assert_eq!(
        t.secret("wiki", "basic.password").await.as_deref(),
        Some("pw:9f8e7d")
    );
    // Another scheme, host, or port takes the password typed again.
    for other in [
        "https://evil.example/mcp",
        "http://mcp.example.com/mcp",
        "https://mcp.example.com:8443/mcp",
    ] {
        let (status, html, _) = edit("bob", other, "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{other}");
        assert!(
            html.contains("basic.password: the URL now points at another server"),
            "{other}\n{html}"
        );
    }
    assert_eq!(
        t.secret("wiki", "basic.password").await.as_deref(),
        Some("pw:9f8e7d")
    );
    let (status, html, _) = edit("bob", "https://other.example/mcp", "pw-new-55").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    assert_eq!(
        t.secret("wiki", "basic.password").await.as_deref(),
        Some("pw-new-55")
    );
}

#[tokio::test]
async fn a_stored_server_that_was_not_imported_is_listed_with_why() {
    let env = env().await;
    let mut t = env.toolsets("").await;
    let (_, html) = t.get("/admin/mcp-servers").await;
    assert!(!html.contains("Not imported"), "{html}");

    t.not_imported = vec![crate::toolsets::NotImported {
        name: "files".to_owned(),
        reason: "an instance is already called `files`. Rename it".to_owned(),
    }];
    let (status, html) = t.get("/admin/mcp-servers").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "Not imported",
        r#"id="not-imported-files""#,
        "an instance is already called `files`. Rename it",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
}

#[tokio::test]
async fn a_disabled_instance_says_why_and_can_be_restarted_renamed_and_removed() {
    let env = env().await;
    // A row of a plugin that doesn't exist, as after its table is removed from `doozers.toml`.
    env.store
        .instance_create(
            Kind::Toolset,
            "gone",
            "gone-plugin",
            &json!({ "ORG": "acme" }),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let t = env.toolsets("").await;
    let view = t.manager.get("gone").await.unwrap();
    assert!(
        matches!(view.status, InstanceStatus::Disabled(_)),
        "{view:?}"
    );

    let (status, html) = t.get("/admin/mcp-servers/gone").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "This MCP server isn't running: ",
        "no toolset plugin `gone-plugin`",
        r#"<span class="pill pill-warn">disabled</span>"#,
        // The values it keeps, as stored.
        "<code>acme</code>",
        r#"action="/admin/mcp-servers/gone/restart""#,
        r#"href="/admin/mcp-servers/gone/rename""#,
        r#"href="/admin/mcp-servers/gone/remove""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // No fields to build the form from.
    let (status, html) = t.get("/admin/mcp-servers/gone/edit").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("until its plugin is back"), "{html}");

    // Restarting says why it still doesn't run.
    let (status, _, location) = t.post("/admin/mcp-servers/gone/restart", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/mcp-servers/gone"));
    // It can be renamed (nothing mentions it) and removed.
    let (status, html) = t.get("/admin/mcp-servers/gone/rename?new=left").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("so no agent changes"), "{html}");
    let (status, _, location) = t
        .post("/admin/mcp-servers/gone/rename", &[("new", "left")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/mcp-servers/left"));
    assert_eq!(t.names().await, ["left"]);
    let (status, _, _) = t.post("/admin/mcp-servers/left/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(t.names().await.is_empty());
}

/// The text of the test agent `wooster`'s `agent.toml`.
fn wooster(env: &Env) -> String {
    std::fs::read_to_string(env.root().agents_dir().join("wooster").join("agent.toml")).unwrap()
}

#[tokio::test]
async fn renaming_previews_the_agents_whose_globs_change_then_renames() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    let before = wooster(&env);

    // The page links to the form, which asks for the name and says what happens to sessions.
    let (_, html) = t.get("/admin/mcp-servers/box").await;
    assert!(
        html.contains(r#"href="/admin/mcp-servers/box/rename""#),
        "{html}"
    );
    let (status, html) = t.get("/admin/mcp-servers/box/rename").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "<h1>Rename box</h1>",
        r#"name="new""#,
        "Running conversations keep the old tool names",
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("What changes"), "{html}");

    // With a name, the globs that change in each agent, and the button. Nothing changes yet.
    let (status, html) = t.get("/admin/mcp-servers/box/rename?new=chest").await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "What changes",
        r#"<a href="/admin/agents/wooster/edit">wooster</a>"#,
        "tools: <code>box__*</code> becomes <code>chest__*</code>",
        "ask: <code>box__delete_*</code> becomes <code>chest__delete_*</code>",
        r#"action="/admin/mcp-servers/box/rename""#,
        r#"name="new" value="chest""#,
        &format!(r#"name="csrf" value="{CSRF}""#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(
        !html.contains("jeeves") && !html.contains("bunter"),
        "{html}"
    );
    assert_eq!(t.names().await, ["box"]);
    assert_eq!(wooster(&env), before);

    // A server no agent mentions says so.
    t.add_box("other").await;
    let (status, html) = t.get("/admin/mcp-servers/other/rename?new=lone").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("so no agent changes"), "{html}");

    // Posting renames, and the page is now at the new name.
    let (status, _, location) = t
        .post("/admin/mcp-servers/box/rename", &[("new", "chest")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/mcp-servers/chest"));
    assert_eq!(t.names().await, ["chest", "other"]);
    let after = wooster(&env);
    assert!(
        after.contains("chest__*") && after.contains("chest__delete_*"),
        "{after}"
    );
    assert!(!after.contains("box__"), "{after}");
    assert!(t.runs("chest") && !t.runs("box"));
    let (status, _) = t.get("/admin/mcp-servers/chest").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = t.get("/admin/mcp-servers/box").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t.get("/admin/mcp-servers/box/rename").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = t
        .post("/admin/mcp-servers/box/rename", &[("new", "x")])
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_glob_that_would_stop_matching_refuses_the_rename_and_changes_nothing() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    let file = env.root().agents_dir().join("wooster").join("agent.toml");
    std::fs::write(
        &file,
        "models = [\"fake/test-model\"]\ntools = [\"memory_add\", \"box*\"]\n",
    )
    .unwrap();
    let before = wooster(&env);
    let previewed = t.get("/admin/mcp-servers/box/rename?new=chest").await;
    let (status, html, _) = t
        .post("/admin/mcp-servers/box/rename", &[("new", "chest")])
        .await;
    for (status, html) in [previewed, (status, html)] {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{html}");
        // The manager's reason names the agent and the glob, and the form keeps the name.
        for expected in ["box*", "wooster", r#"name="new" value="chest""#] {
            assert!(html.contains(expected), "{expected}\n{html}");
        }
        assert!(!html.contains("What changes"), "{html}");
    }
    assert_eq!(t.names().await, ["box"]);
    assert_eq!(wooster(&env), before);
}

/// A file the manager can't read isn't the admin's name or glob to fix: the check fails, the page
/// says which step and why with a 500, and nothing changed. Undoing a step that failed is shown by
/// a unit test of the page in `toolsets.rs`, because it can't be provoked from here.
#[tokio::test]
async fn an_agent_file_that_cannot_be_read_fails_the_rename_and_changes_nothing() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    let file = env.root().agents_dir().join("wooster").join("agent.toml");
    let before = wooster(&env);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        // Running as root: permissions don't stop the read, so this failure can't be provoked.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        return;
    }
    let previewed = t.get("/admin/mcp-servers/box/rename?new=chest").await;
    let (status, html, _) = t
        .post("/admin/mcp-servers/box/rename", &[("new", "chest")])
        .await;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    for (status, html) in [previewed, (status, html)] {
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{html}");
        for expected in [
            "Renaming can't go ahead",
            "reading the agent `wooster`",
            "Permission denied",
            "Nothing was changed.",
            r#"name="new" value="chest""#,
        ] {
            assert!(html.contains(expected), "{expected}\n{html}");
        }
        assert!(!html.contains("What changes"), "{html}");
        assert!(!html.contains("partly done"), "{html}");
    }
    assert_eq!(t.names().await, ["box"]);
    assert_eq!(wooster(&env), before);
}

#[tokio::test]
async fn a_name_that_cannot_be_used_comes_back_on_the_form() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.add_box("box").await;
    t.add_box("chest").await;
    let before = wooster(&env);

    // Taken by another instance, ignoring case: 409.
    for taken in ["chest", "CHEST"] {
        let (status, html, _) = t
            .post("/admin/mcp-servers/box/rename", &[("new", taken)])
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{taken}\n{html}");
        assert!(
            html.contains(&format!(r#"name="new" value="{taken}""#)),
            "{html}"
        );
        let (status, _) = t
            .get(&format!("/admin/mcp-servers/box/rename?new={taken}"))
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{taken}");
    }
    // Not a name, or the address of the form: 400.
    for bad in ["has space", "new", "box"] {
        let (status, _, _) = t
            .post("/admin/mcp-servers/box/rename", &[("new", bad)])
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // What was typed is escaped, in the form and in the reason.
    let (status, html, _) = t
        .post("/admin/mcp-servers/box/rename", &[("new", XSS)])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(ESCAPED), "{html}");
    assert!(!html.contains(XSS), "{html}");
    let query: String = url::form_urlencoded::byte_serialize(XSS.as_bytes()).collect();
    let (status, html) = t
        .get(&format!("/admin/mcp-servers/box/rename?new={query}"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!html.contains(XSS), "{html}");
    // No name at all is asked for again.
    let (status, _, _) = t
        .post("/admin/mcp-servers/box/rename", &[("new", " ")])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(t.names().await, ["box", "chest"]);
    assert_eq!(wooster(&env), before);
}

/// The Connections page lists the instances that sign each user in, and only those.
#[tokio::test]
async fn the_connections_page_signs_the_user_in_and_out() {
    let env = env().await;
    let t = env.toolsets("").await;
    t.manager
        .add(
            "mcp",
            "notes",
            settings(json!({
                "url": "http://127.0.0.1:9/mcp",
                "auth_method": "oauth",
                "oauth": { "client_id": "doozers" },
            })),
        )
        .await
        .unwrap();
    t.add_box("box").await;
    let id: InstanceId = t.manager.get("notes").await.unwrap().id;

    // Only the server that signs users in is listed, with a link that starts the sign-in.
    let (status, html) = t.get("/connections").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(&format!(
            r#"<a class="button button-small button-primary" href="/connections/notes/sign-in?csrf={CSRF}" aria-label="Sign in to notes">Sign in</a>"#
        )),
        "{html}"
    );
    // Without the token, or with another, another site can't start a sign-in.
    for path in [
        "/connections/notes/sign-in",
        "/connections/notes/sign-in?csrf=wrong",
    ] {
        let response = call(t.router(Some(owner())), Method::GET, path, &[], None).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    assert!(!html.contains("box"), "{html}");

    // Signed in: the page says so, and offers a sign-out that needs the CSRF token. The tokens
    // are the user's own, in their space of the secret store, by the instance's id.
    let path = SecretPath::new(format!("users/owner/instances/{id}/oauth-token")).unwrap();
    t.secrets
        .put(&path, &crate::config::Secret::new("{}"), None)
        .await
        .unwrap();
    let (_, html) = t.get("/connections").await;
    assert!(
        html.contains(r#"<span class="pill pill-ok m-aside">Signed in</span>"#),
        "{html}"
    );
    // When the tokens changed is a sentence of its own, not a lowercase run-on of the state.
    assert!(
        html.contains(r#"<span class="muted m-meta">Tokens updated "#),
        "{html}"
    );
    assert!(!html.contains("tokens updated"), "{html}");
    assert!(
        html.contains(r#"action="/connections/notes/sign-out""#),
        "{html}"
    );
    assert!(
        html.contains(r#"aria-label="Sign out of notes">Sign out</button>"#),
        "{html}"
    );
    let (status, _, location) = t.post("/connections/notes/sign-out", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/connections?signed_out=notes"));
    assert!(t.secrets.get(&path).await.unwrap().is_none());

    // A callback with the server's refusal, or with a state no sign-in has, signs no one in.
    let (status, html) = t
        .get("/connections/notes/callback?error=access_denied")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("access_denied"), "{html}");
    let (status, html) = t
        .get("/connections/notes/callback?code=c&state=made-up")
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(html.contains("expired"), "{html}");
    assert!(t.secrets.get(&path).await.unwrap().is_none());
    // A server that doesn't exist, or doesn't sign users in, can't be signed in to or out of.
    let (status, _) = t
        .get(&format!("/connections/nothing/sign-in?csrf={CSRF}"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .get(&format!("/connections/box/sign-in?csrf={CSRF}"))
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn a_disabled_oauth_server_is_not_available_on_the_connections_page() {
    let env = env().await;
    // A server whose settings no longer validate: it signs users in, but can't run.
    env.store
        .instance_create(
            Kind::Toolset,
            "notes",
            "mcp",
            &json!({ "auth_method": "oauth" }),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let t = env.toolsets("").await;
    let view = t.manager.get("notes").await.unwrap();
    assert!(
        matches!(view.status, InstanceStatus::Disabled(_)),
        "{view:?}"
    );
    let (status, html) = t.get("/connections").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Not available"), "{html}");
    assert!(html.contains("url: "), "{html}");
    assert!(!html.contains("/connections/notes/sign-in"), "{html}");
}

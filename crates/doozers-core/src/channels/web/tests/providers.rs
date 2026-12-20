//! Router-level tests of the Providers pages over the test configuration (the plugin `fake`, a
//! table of `doozers.toml`, and the agents `jeeves` and `bunter`, whose models name `fake`), a real
//! [`InstanceManager`] over the provider host, and the secret store of the test root.

use async_trait::async_trait;
use bytes::Bytes;
use doozers_types::MediaRef;

use super::agents::guest;
use super::user_agents::{new_agent, user, with_users};
use super::*;
use crate::instances::{InstanceManager, InstanceManagerOptions, InstanceStatus};
use crate::providers::{MediaSource, ProviderHost};
use crate::secrets::SecretPath;

type Manager = InstanceManager<ProviderHost>;

struct NoMedia;

#[async_trait]
impl MediaSource for NoMedia {
    async fn read(&self, media: &MediaRef) -> doozers_types::Result<Bytes> {
        Err(doozers_types::Error::NotFound(media.id.to_string()))
    }
}

const XSS: &str = "<script>alert(1)</script>";

fn encode(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// The provider pages over this environment's registry and secret store.
pub(super) struct Providers {
    app: WebApp,
    pub(super) manager: Arc<Manager>,
}

impl Env {
    pub(super) async fn providers(&self) -> Providers {
        let manager = InstanceManager::start(InstanceManagerOptions {
            store: self.store.clone(),
            root: self.root().clone(),
            secrets: self.secrets.clone(),
            config: self.registry.live_config().clone(),
            host: Arc::new(ProviderHost::new(self.registry.clone(), Arc::new(NoMedia))),
            agent_lock: Arc::default(),
        })
        .await
        .unwrap();
        Providers {
            app: self.app.clone(),
            manager,
        }
    }
}

impl Providers {
    fn router(&self, user: Option<WebUser>) -> axum::Router {
        let app = self
            .app
            .install_providers(RouterBuilder::new(), self.manager.clone())
            .build();
        match user {
            Some(user) => app.layer(Extension(user)),
            None => app,
        }
    }

    async fn send(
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

    async fn get(&self, path: &str) -> (StatusCode, String) {
        let (status, html, _) = self.send(owner(), Method::GET, path, None).await;
        (status, html)
    }

    async fn post(
        &self,
        path: &str,
        pairs: &[(&str, &str)],
    ) -> (StatusCode, String, Option<String>) {
        self.send(owner(), Method::POST, path, Some(pairs)).await
    }
}

async fn secret(env: &Env, id: doozers_store::InstanceId, key: &str) -> Option<String> {
    let path = SecretPath::new(format!("instances/{id}/{key}")).unwrap();
    env.secrets
        .get(&path)
        .await
        .unwrap()
        .map(|secret| secret.expose().to_owned())
}

/// The fields a browser posts for a new Anthropic provider.
const ANTHROPIC: &[(&str, &str)] = &[
    ("plugin", "anthropic"),
    ("name", "claude"),
    ("f.api_key", "sk-ant-secret"),
    ("f.base_url", ""),
    ("f.max_tokens", "2048"),
];

#[tokio::test]
async fn only_an_admin_gets_the_pages_and_a_change_needs_the_csrf_token() {
    let env = env().await;
    let t = env.providers().await;
    for path in ["/admin/providers", "/admin/providers/new"] {
        let (status, _, _) = t.send(guest(), Method::GET, path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let (status, _, _) = t
        .send(guest(), Method::POST, "/admin/providers", Some(ANTHROPIC))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // No login at all.
    let response = call(t.router(None), Method::GET, "/admin/providers", &[], None).await;
    assert_ne!(response.status(), StatusCode::OK);
    // The right form, with the wrong token.
    let response = call(
        t.router(Some(owner())),
        Method::POST,
        "/admin/providers",
        &[],
        Some(&encode(&[("csrf", "wrong"), ("plugin", "anthropic")])),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(t.manager.list().await.unwrap().is_empty());
}

/// Every change is a form post, and none of them goes through with the wrong token.
#[tokio::test]
async fn a_wrong_csrf_token_stops_every_change_of_an_existing_provider() {
    let env = env().await;
    let t = env.providers().await;
    t.post(
        "/admin/providers",
        &[
            ("plugin", "openai"),
            ("name", "fake"),
            ("f.base_url", "http://127.0.0.1:9/v1"),
        ],
    )
    .await;
    let before = t.manager.get("fake").await.unwrap();

    for (path, pairs) in [
        (
            "/admin/providers/fake/edit",
            vec![
                ("plugin", "openai"),
                ("f.base_url", "http://127.0.0.1:1/v1"),
            ],
        ),
        ("/admin/providers/fake/rename", vec![("new", "local")]),
        ("/admin/providers/fake/remove", vec![]),
        ("/admin/providers/fake/restart", vec![]),
    ] {
        let mut all = vec![("csrf", "wrong")];
        all.extend(pairs);
        let response = call(
            t.router(Some(owner())),
            Method::POST,
            path,
            &[],
            Some(&encode(&all)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(t.manager.get("fake").await.unwrap(), before);
    assert!(env.registry.provider("fake").is_some());
}

/// The form shown again after a bad `updated_at` still has the Models section, though the stored
/// settings have no `models`.
#[tokio::test]
async fn a_form_shown_again_keeps_the_models_section_of_a_provider_without_models() {
    let env = env().await;
    let t = env.providers().await;
    t.post(
        "/admin/providers",
        &[
            ("plugin", "openai"),
            ("name", "fake"),
            ("f.base_url", "http://127.0.0.1:9/v1"),
        ],
    )
    .await;
    assert!(
        t.manager
            .get("fake")
            .await
            .unwrap()
            .settings
            .get("models")
            .is_none()
    );

    let (status, html, _) = t
        .post(
            "/admin/providers/fake/edit",
            &[
                ("plugin", "openai"),
                ("updated_at", "not a time"),
                ("f.base_url", "http://127.0.0.1:9/v1"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("<legend>Models</legend>"), "{html}");
}

#[tokio::test]
async fn the_new_provider_page_offers_the_plugins_and_then_the_form_of_the_one_chosen() {
    let env = env().await;
    let t = env.providers().await;
    let (status, html) = t.get("/admin/providers/new").await;
    assert_eq!(status, StatusCode::OK);
    for plugin in ["anthropic", "fake", "openai"] {
        assert!(
            html.contains(&format!("/admin/providers/new?plugin={plugin}")),
            "{html}"
        );
    }

    let (status, html) = t.get("/admin/providers/new?plugin=anthropic").await;
    assert_eq!(status, StatusCode::OK);
    // A box for each field, in the type's control, the secret write-only and required.
    for expected in [
        r#"name="f.api_key""#,
        r#"type="password""#,
        r#"name="f.base_url""#,
        r#"placeholder="https://api.anthropic.com""#,
        r#"name="f.beta""#,
        r#"name="f.max_tokens""#,
        r#"name="plugin" value="anthropic""#,
        r#"name="name""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(
        !html.contains("Models</legend>"),
        "anthropic has no models table"
    );
    let (_, html) = t.get("/admin/providers/new?plugin=openai").await;
    assert!(html.contains("Models</legend>"), "{html}");
    assert!(html.contains(r#"name="f.headers""#) && html.contains(r#"name="f.reasoning""#));
    let (status, _) = t.get("/admin/providers/new?plugin=nonesuch").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn adding_a_provider_stores_it_runs_it_and_never_shows_its_secret() {
    let env = env().await;
    let t = env.providers().await;
    let (status, _, location) = t.post("/admin/providers", ANTHROPIC).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers/claude"));

    let view = t.manager.get("claude").await.unwrap();
    assert_eq!(view.status, InstanceStatus::Running);
    assert_eq!(view.settings, serde_json::json!({ "max_tokens": 2048 }));
    assert_eq!(
        secret(&env, view.id, "api_key").await.as_deref(),
        Some("sk-ant-secret")
    );
    assert!(env.registry.provider("claude").is_some());

    // The pages say a key is stored, and no page holds the value.
    for path in [
        "/admin/providers",
        "/admin/providers/claude",
        "/admin/providers/claude/edit",
    ] {
        let (status, html) = t.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.contains("sk-ant-secret"), "{path}\n{html}");
    }
    let (_, html) = t.get("/admin/providers/claude").await;
    assert!(
        html.contains("running") && html.contains("stored") && html.contains("2048"),
        "{html}"
    );
    let (_, html) = t.get("/admin/providers").await;
    assert!(
        html.contains("/admin/providers/claude") && html.contains("anthropic"),
        "{html}"
    );
    let (_, html) = t.get("/admin/providers/claude/edit").await;
    assert!(html.contains("stored; leave blank to keep it"), "{html}");
    assert!(
        !html.contains(r#"name="clear.api_key""#),
        "a required secret can't be removed"
    );
}

#[tokio::test]
async fn a_form_that_is_refused_is_shown_again_with_the_reason_and_nothing_is_stored() {
    let env = env().await;
    let t = env.providers().await;
    // Not a number: caught by the form.
    let (status, html, _) = t
        .post(
            "/admin/providers",
            &[
                ("plugin", "anthropic"),
                ("name", "claude"),
                ("f.api_key", "sk"),
                ("f.max_tokens", "many"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        html.contains("must be a whole number") && html.contains(r#"value="many""#),
        "{html}"
    );
    // A required setting missing: caught by the manager, and shown next to its field.
    let (status, html, _) = t
        .post(
            "/admin/providers",
            &[("plugin", "anthropic"), ("name", "claude")],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("api_key: is required"), "{html}");
    // The name: reserved, invalid, and escaped when shown again.
    for name in ["new", "bad name", XSS] {
        let (status, html, _) = t
            .post(
                "/admin/providers",
                &[("plugin", "anthropic"), ("name", name), ("f.api_key", "sk")],
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        assert!(!html.contains(XSS), "{html}");
    }
    // A typed secret isn't filled in again.
    let (_, html, _) = t
        .post(
            "/admin/providers",
            &[
                ("plugin", "anthropic"),
                ("name", "x"),
                ("f.api_key", "sk-typed"),
                ("f.max_tokens", "many"),
            ],
        )
        .await;
    assert!(!html.contains("sk-typed"), "{html}");
    assert!(t.manager.list().await.unwrap().is_empty());

    // A name in use is a conflict, in any case.
    t.post("/admin/providers", ANTHROPIC).await;
    let (status, html, _) = t
        .post(
            "/admin/providers",
            &[
                ("plugin", "anthropic"),
                ("name", "CLAUDE"),
                ("f.api_key", "sk"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        html.contains("already an instance with that name"),
        "{html}"
    );
}

#[tokio::test]
async fn the_models_section_adds_edits_and_removes_models_and_its_problems_are_shown() {
    let env = env().await;
    let t = env.providers().await;
    let (status, _, _) = t
        .post(
            "/admin/providers",
            &[
                ("plugin", "openai"),
                ("name", "ollama"),
                ("f.base_url", "http://localhost:11434/v1"),
                ("model.0.id", "qwen3:8b"),
                ("model.0.context_window", "40960"),
                ("model.0.reasoning", "true"),
                ("model.1.id", ""),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let view = t.manager.get("ollama").await.unwrap();
    assert_eq!(
        view.settings["models"],
        serde_json::json!({ "qwen3:8b": { "context_window": 40960, "reasoning": true } })
    );
    let (_, html) = t.get("/admin/providers/ollama").await;
    assert!(
        html.contains("qwen3:8b") && html.contains("context_window: 40960"),
        "{html}"
    );

    // The edit form shows the model, plus a blank row.
    let (_, html) = t.get("/admin/providers/ollama/edit").await;
    assert!(
        html.contains(r#"name="model.0.id" value="qwen3:8b""#),
        "{html}"
    );
    assert!(html.contains(r#"name="model.1.id" value="""#), "{html}");

    // Adding a model, and editing the first.
    let updated = view.updated_at.to_string();
    let (status, _, _) = t
        .post(
            "/admin/providers/ollama/edit",
            &[
                ("updated_at", &updated),
                ("f.base_url", "http://localhost:11434/v1"),
                ("model.0.id", "qwen3:8b"),
                ("model.0.context_window", "8192"),
                ("model.1.id", "llava"),
                ("model.1.media_types", "image/png image/jpeg"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let view = t.manager.get("ollama").await.unwrap();
    assert_eq!(
        view.settings["models"],
        serde_json::json!({
            "qwen3:8b": { "context_window": 8192 },
            "llava": { "media_types": ["image/png", "image/jpeg"] },
        })
    );

    // A model the provider refuses is shown in the section, and nothing changes.
    let updated = view.updated_at.to_string();
    let (status, html, _) = t
        .post(
            "/admin/providers/ollama/edit",
            &[
                ("updated_at", &updated),
                ("f.base_url", "http://localhost:11434/v1"),
                ("model.0.id", "qwen3:8b"),
                ("model.0.max_tokens", "0"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("models.qwen3:8b.max_tokens"), "{html}");
    assert!(
        html.contains(r#"name="model.0.max_tokens" value="0""#),
        "{html}"
    );
    // Not a number.
    let (status, html, _) = t
        .post(
            "/admin/providers/ollama/edit",
            &[
                ("updated_at", &updated),
                ("model.0.id", "m"),
                ("model.0.context_window", "big"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        html.contains("`m`: context_window must be a whole number"),
        "{html}"
    );

    // Emptying every id removes the models.
    let (status, _, _) = t
        .post(
            "/admin/providers/ollama/edit",
            &[
                ("updated_at", &updated),
                ("f.base_url", "http://localhost:11434/v1"),
                ("model.0.id", ""),
                ("model.1.id", ""),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        t.manager
            .get("ollama")
            .await
            .unwrap()
            .settings
            .get("models")
            .is_none()
    );
}

#[tokio::test]
async fn an_edit_keeps_a_blank_secret_replaces_a_typed_one_and_refuses_a_stale_form() {
    let env = env().await;
    let t = env.providers().await;
    t.post("/admin/providers", ANTHROPIC).await;
    let view = t.manager.get("claude").await.unwrap();
    let updated = view.updated_at.to_string();

    let (status, _, location) = t
        .post(
            "/admin/providers/claude/edit",
            &[
                ("updated_at", &updated),
                ("f.api_key", ""),
                ("f.max_tokens", "4096"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers/claude"));
    assert_eq!(
        secret(&env, view.id, "api_key").await.as_deref(),
        Some("sk-ant-secret")
    );
    assert_eq!(
        t.manager.get("claude").await.unwrap().settings["max_tokens"],
        4096
    );

    // The form was loaded before that change: a conflict, and a link to reload it.
    let (status, html, _) = t
        .post(
            "/admin/providers/claude/edit",
            &[
                ("updated_at", &updated),
                ("f.api_key", "sk-new"),
                ("f.max_tokens", "1"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("Reload the current values"), "{html}");
    assert_eq!(
        secret(&env, view.id, "api_key").await.as_deref(),
        Some("sk-ant-secret")
    );

    let updated = t
        .manager
        .get("claude")
        .await
        .unwrap()
        .updated_at
        .to_string();
    t.post(
        "/admin/providers/claude/edit",
        &[("updated_at", &updated), ("f.api_key", "sk-new")],
    )
    .await;
    assert_eq!(
        secret(&env, view.id, "api_key").await.as_deref(),
        Some("sk-new")
    );
    let (status, html, _) = t
        .post(
            "/admin/providers/claude/edit",
            &[("updated_at", "yesterday")],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("reload the form"), "{html}");
    let (status, _, _) = t.post("/admin/providers/nonesuch/edit", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_stored_secret_can_be_removed_when_the_field_is_optional() {
    let env = env().await;
    let t = env.providers().await;
    t.post(
        "/admin/providers",
        &[
            ("plugin", "openai"),
            ("name", "router"),
            ("f.api_key", "sk-r"),
            ("f.headers", "X-Gateway: hunter2"),
        ],
    )
    .await;
    let view = t.manager.get("router").await.unwrap();
    let (_, html) = t.get("/admin/providers/router/edit").await;
    assert!(
        html.contains(r#"name="clear.api_key""#) && html.contains(r#"name="clear.headers""#),
        "{html}"
    );
    assert!(!html.contains("hunter2"), "the headers are secret: {html}");
    let (status, _, _) = t
        .post(
            "/admin/providers/router/edit",
            &[
                ("updated_at", &view.updated_at.to_string()),
                ("clear.api_key", "on"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(secret(&env, view.id, "api_key").await, None);
    assert!(secret(&env, view.id, "headers").await.is_some());
}

#[tokio::test]
async fn removing_a_provider_says_what_it_does_and_deletes_it_and_its_secrets() {
    let env = env().await;
    let t = env.providers().await;
    t.post(
        "/admin/providers",
        &[
            ("plugin", "openai"),
            ("name", "fake"),
            ("f.api_key", "sk-f"),
            ("f.base_url", "http://127.0.0.1:9/v1"),
        ],
    )
    .await;
    let view = t.manager.get("fake").await.unwrap();
    // The agents of the test configuration name it.
    let (status, html) = t.get("/admin/providers/fake/remove").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("These agents name") && html.contains("fake/test-model"),
        "{html}"
    );
    assert!(
        html.contains("/admin/agents/jeeves/edit") && html.contains("/admin/agents/bunter/edit"),
        "{html}"
    );
    assert!(
        t.manager.get("fake").await.is_ok(),
        "the page changes nothing"
    );

    let (status, _, location) = t.post("/admin/providers/fake/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers"));
    assert!(t.manager.list().await.unwrap().is_empty());
    assert_eq!(secret(&env, view.id, "api_key").await, None);
    assert!(env.registry.provider("fake").is_none());
    let (status, _) = t.get("/admin/providers/fake").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = t.post("/admin/providers/fake/remove", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_rename_shows_the_agents_it_changes_and_then_rewrites_them() {
    let env = env().await;
    let t = env.providers().await;
    t.post(
        "/admin/providers",
        &[
            ("plugin", "openai"),
            ("name", "fake"),
            ("f.base_url", "http://127.0.0.1:9/v1"),
        ],
    )
    .await;
    let (status, html) = t.get("/admin/providers/fake/rename").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("What changes"), "{html}");
    let (status, html) = t.get("/admin/providers/fake/rename?new=local").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("What changes") && html.contains("Rename to local"),
        "{html}"
    );
    assert!(html.contains("jeeves") && html.contains("bunter"), "{html}");
    assert_eq!(t.manager.get("fake").await.unwrap().name, "fake");

    // Refused: the same name, one that is taken, and one that isn't a name.
    let (status, html) = t.get("/admin/providers/fake/rename?new=fake").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("already has that name"), "{html}");
    let (status, _) = t.get("/admin/providers/fake/rename?new=bad%20name").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = t.post("/admin/providers/fake/rename", &[("new", "")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, location) = t
        .post("/admin/providers/fake/rename", &[("new", "local")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers/local"));
    let toml = std::fs::read_to_string(env.root().agents_dir().join("bunter/agent.toml")).unwrap();
    assert_eq!(toml, "models = [\"local/test-model\"]\n");
    assert!(env.registry.provider("local").is_some() && env.registry.provider("fake").is_none());
    let (_, html) = t.get("/admin/providers/local").await;
    assert!(html.contains("local/test-model"), "{html}");
}

#[tokio::test]
async fn a_disabled_provider_says_why_and_a_restart_tries_it_again() {
    let env = env().await;
    // A row of a plugin that doesn't exist, as after its table is removed from `doozers.toml`.
    env.store
        .instance_create(
            doozers_types::Kind::Provider,
            "gone",
            "gone-plugin",
            &serde_json::json!({ "base_url": "http://x/v1" }),
            Timestamp::now(),
        )
        .await
        .unwrap();
    let t = env.providers().await;
    let (_, html) = t.get("/admin/providers").await;
    assert!(
        html.contains("disabled") && html.contains("no provider plugin `gone-plugin`"),
        "{html}"
    );
    let (_, html) = t.get("/admin/providers/gone").await;
    assert!(
        html.contains("isn't running") && html.contains("base_url"),
        "{html}"
    );
    // No fields to build the form from.
    let (status, html) = t.get("/admin/providers/gone/edit").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("until its plugin is back"), "{html}");
    // Restarting tells why it still doesn't run, and the admin can delete it.
    let (status, _, location) = t.post("/admin/providers/gone/restart", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers/gone"));
    let (status, _, _) = t.post("/admin/providers/gone/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

/// A signed-in member.
fn member(id: &str) -> WebUser {
    WebUser {
        user: user(id),
        role: doozers_store::Role::Member,
        sender: NativeId::new(id).unwrap(),
        csrf: CSRF.into(),
        display_name: id.into(),
        login: auth::Login::Test,
    }
}

async fn user_secret(
    env: &Env,
    owner: &str,
    id: doozers_store::InstanceId,
    key: &str,
) -> Option<String> {
    let path = SecretPath::new(format!("users/{owner}/instances/{id}/{key}")).unwrap();
    env.secrets
        .get(&path)
        .await
        .unwrap()
        .map(|secret| secret.expose().to_owned())
}

#[tokio::test]
async fn a_member_adds_a_provider_that_only_they_have_and_no_one_else_reaches_it() {
    let env = env().await;
    with_users(&env);
    let t = env.providers().await;
    let (ann, bob) = (member("ann"), member("bob"));

    let (status, html, _) = t.send(ann.clone(), Method::GET, "/providers", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("You have no providers yet."), "{html}");
    // The admin's pages stay the admin's.
    for path in ["/admin/providers", "/admin/providers/new"] {
        let (status, _, _) = t.send(ann.clone(), Method::GET, path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    let (status, _, location) = t
        .send(ann.clone(), Method::POST, "/providers", Some(ANTHROPIC))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/providers/claude"));

    // It is Ann's instance, registered as hers and not as a global provider.
    let view = t.manager.owned_by(&ann.user).get("claude").await.unwrap();
    assert_eq!(view.owner, Some(ann.user.clone()));
    assert!(t.manager.list().await.unwrap().is_empty());
    assert!(env.registry.provider("claude").is_none());
    let references = |who: &WebUser| -> Vec<String> {
        env.registry
            .providers_for(Some(&who.user))
            .into_iter()
            .map(|listed| listed.reference)
            .collect()
    };
    assert!(references(&ann).contains(&"my:claude".to_owned()));
    assert!(!references(&bob).contains(&"my:claude".to_owned()));
    assert_eq!(
        user_secret(&env, "ann", view.id, "api_key")
            .await
            .as_deref(),
        Some("sk-ant-secret")
    );

    // Her pages show it without its secret, and say how an agent names a model on it.
    for path in ["/providers", "/providers/claude", "/providers/claude/edit"] {
        let (status, html, _) = t.send(ann.clone(), Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.contains("sk-ant-secret"), "{path}\n{html}");
        assert!(html.contains("/providers/claude"), "{path}\n{html}");
    }
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/providers/claude", None)
        .await;
    assert!(
        html.contains(r#"value="my:claude/""#)
            && html.contains(r#"data-copy-from="reference-prefix""#),
        "{html}"
    );
    assert!(
        html.contains(crate::http::assets::copy_script_path()),
        "{html}"
    );

    // Another member and the admin don't see it, and a change of it is a 404 for them.
    let (_, html, _) = t.send(bob.clone(), Method::GET, "/providers", None).await;
    assert!(!html.contains(r#"id="provider-claude""#), "{html}");
    let (_, html) = t.get("/admin/providers").await;
    assert!(!html.contains(r#"id="provider-claude""#), "{html}");
    for (method, path, pairs) in [
        (Method::GET, "/providers/claude", None),
        (Method::GET, "/providers/claude/edit", None),
        (Method::GET, "/providers/claude/rename", None),
        (Method::GET, "/providers/claude/remove", None),
        (
            Method::POST,
            "/providers/claude/edit",
            Some(&[("plugin", "anthropic"), ("f.max_tokens", "1")][..]),
        ),
        (
            Method::POST,
            "/providers/claude/rename",
            Some(&[("new", "x")][..]),
        ),
        (Method::POST, "/providers/claude/restart", Some(&[][..])),
        (Method::POST, "/providers/claude/remove", Some(&[][..])),
    ] {
        let (status, _, _) = t.send(bob.clone(), method, path, pairs).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _, _) = t
        .send(owner(), Method::GET, "/admin/providers/claude", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        t.manager.owned_by(&ann.user).get("claude").await.unwrap(),
        view
    );

    // Bob may call his own provider the same, and the global provider of that name is a third.
    let (status, _, _) = t
        .send(bob.clone(), Method::POST, "/providers", Some(ANTHROPIC))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, _, _) = t.post("/admin/providers", ANTHROPIC).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(env.registry.provider("claude").is_some());
    assert_eq!(t.manager.owned_by(&ann.user).list().await.unwrap().len(), 1);

    // Removing it is hers to do, and takes its secret.
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            "/providers/claude/remove",
            Some(&[]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/providers"));
    assert!(
        t.manager
            .owned_by(&ann.user)
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(user_secret(&env, "ann", view.id, "api_key").await, None);
    assert!(!references(&ann).contains(&"my:claude".to_owned()));
    assert!(references(&bob).contains(&"my:claude".to_owned()));
}

#[tokio::test]
async fn a_members_pages_list_their_agents_that_use_the_provider_and_a_rename_rewrites_them() {
    let env = env().await;
    with_users(&env);
    let t = env.providers().await;
    let agents = env.manager().await;
    let ann = member("ann");
    // Ann has a provider, and a global one has the same name.
    t.send(ann.clone(), Method::POST, "/providers", Some(ANTHROPIC))
        .await;
    t.post("/admin/providers", ANTHROPIC).await;
    let mut mine = new_agent("ann-helper", Some("ann"), &[]);
    mine.models = vec!["my:claude/sonnet".into()];
    agents.create(&mine).await.unwrap();
    let mut global = new_agent("shared", None, &[]);
    global.models = vec!["claude/haiku".into()];
    agents.create(&global).await.unwrap();

    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/providers/claude", None)
        .await;
    assert!(html.contains("/agents/ann-helper/edit"), "{html}");
    assert!(html.contains("my:claude/sonnet"), "{html}");
    assert!(!html.contains("shared"), "{html}");
    let (_, html) = t.get("/admin/providers/claude").await;
    assert!(html.contains("/admin/agents/shared/edit"), "{html}");
    assert!(!html.contains("ann-helper"), "{html}");

    // The rename shows what it changes, and rewrites her agent and not the global one.
    let (status, html, _) = t
        .send(
            ann.clone(),
            Method::GET,
            "/providers/claude/rename?new=local",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("/agents/ann-helper/edit"), "{html}");
    assert!(!html.contains("shared"), "{html}");
    let (status, _, location) = t
        .send(
            ann,
            Method::POST,
            "/providers/claude/rename",
            Some(&[("new", "local")]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/providers/local"));
    let models = |id: &str| {
        env.registry.config().agents[&AgentId::new(id).unwrap()]
            .models
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(models("ann-helper"), ["my:local/sonnet"]);
    assert_eq!(models("shared"), ["claude/haiku"]);
}

#[tokio::test]
async fn the_admins_forms_choose_who_may_use_a_provider_and_a_member_form_has_no_such_section() {
    let env = env().await;
    with_users(&env);
    let t = env.providers().await;
    let agents = env.manager().await;
    let ann = member("ann");

    // Every user may, unless the admin lists some; the form says so and lists the users.
    let (_, html) = t.get("/admin/providers/new?plugin=anthropic").await;
    assert!(html.contains("<legend>Who may use it</legend>"), "{html}");
    for expected in [
        r#"name="access" value="everyone" checked"#,
        r#"name="access" value="listed">"#,
        r#"name="access_user:ann""#,
        r#"name="access_user:bob""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    let (_, html, _) = t
        .send(
            ann.clone(),
            Method::GET,
            "/providers/new?plugin=anthropic",
            None,
        )
        .await;
    assert!(!html.contains("Who may use it"), "{html}");

    // Added for Ann only.
    let mut listed = ANTHROPIC.to_vec();
    listed.extend([("access", "listed"), ("access_user:ann", "on")]);
    let (status, _, _) = t.post("/admin/providers", &listed).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.manager.access("claude").await.unwrap(),
        doozers_store::Access::Users([user("ann")].into())
    );

    // Each of them has an agent on it. Bob's is flagged, and its turns fail with the reason.
    let for_user = |id: &str, owner: &str| {
        let mut agent = new_agent(id, Some(owner), &[]);
        agent.models = vec!["claude/haiku".into()];
        agent
    };
    let anns = agents.create(&for_user("ann-helper", "ann")).await.unwrap();
    let bobs = agents.create(&for_user("bob-helper", "bob")).await.unwrap();
    assert!(agents.reference_problems(&anns).is_empty());
    let problems = agents.reference_problems(&bobs);
    assert_eq!(problems.len(), 1);
    assert!(
        problems[0]
            .reason
            .contains("may not use the provider `claude`"),
        "{}",
        problems[0].reason
    );
    assert!(
        env.registry
            .resolve_model(Some(&user("bob")), &bobs.models[0])
            .is_err()
    );

    // The provider's page says who may use it, and which agents can't.
    let (_, html) = t.get("/admin/providers/claude").await;
    assert!(html.contains("Only these users may use it"), "{html}");
    assert!(html.contains("Ann Example (ann)"), "{html}");
    let flagged = html
        .split("Agents that use it")
        .nth(1)
        .expect("the agents section");
    let (ann_part, bob_part) = flagged.split_once("bob-helper").expect("both agents");
    assert!(ann_part.contains("ann-helper") && !ann_part.contains("Its owner may not"));
    assert!(
        bob_part.contains("Its owner may not use this provider"),
        "{html}"
    );
    // The edit form has Ann ticked and Bob not.
    let (_, html) = t.get("/admin/providers/claude/edit").await;
    assert!(
        html.contains(r#"name="access" value="listed" checked"#),
        "{html}"
    );
    assert!(html.contains(r#"name="access_user:ann" checked"#), "{html}");
    assert!(
        !html.contains(r#"name="access_user:bob" checked"#),
        "{html}"
    );

    // An edit that leaves the section out leaves the list as it is.
    let (status, _, _) = t
        .post(
            "/admin/providers/claude/edit",
            &[("plugin", "anthropic"), ("f.max_tokens", "1024")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        t.manager.access("claude").await.unwrap(),
        doozers_store::Access::Users([user("ann")].into())
    );
    // A user that doesn't exist is refused, the form keeps what was typed, and nothing changes.
    let (status, html, _) = t
        .post(
            "/admin/providers/claude/edit",
            &[
                ("plugin", "anthropic"),
                ("f.max_tokens", "512"),
                ("access", "listed"),
                ("access_user:zed", "on"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("there is no user `zed`"), "{html}");
    assert_eq!(
        t.manager.get("claude").await.unwrap().settings,
        serde_json::json!({ "max_tokens": 1024 })
    );
    // Both users, then everyone: Bob's agent works again at once.
    let (status, _, _) = t
        .post(
            "/admin/providers/claude/edit",
            &[
                ("plugin", "anthropic"),
                ("f.max_tokens", "1024"),
                ("access", "everyone"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        env.registry
            .resolve_model(Some(&user("bob")), &bobs.models[0])
            .is_ok()
    );
    assert!(agents.reference_problems(&bobs).is_empty());

    // A member's own form never changes a global provider's access: it ignores the field.
    let (status, _, _) = t
        .send(
            ann,
            Method::POST,
            "/providers",
            Some(&[
                ("plugin", "anthropic"),
                ("name", "mine"),
                ("f.api_key", "k"),
                ("access", "listed"),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(t.manager.access("claude").await.unwrap().is_everyone());
}

const ADMIN_DISABLED: &str = crate::instances::ADMIN_DISABLED;

#[tokio::test]
async fn an_admin_lists_every_users_providers_with_the_owner_and_never_a_secret() {
    let env = env().await;
    with_users(&env);
    let t = env.providers().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for who in [&ann, &bob] {
        let (status, _, _) = t
            .send(who.clone(), Method::POST, "/providers", Some(ANTHROPIC))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    // A global provider is listed where it always was, and not in the users' section.
    t.post("/admin/providers", &global_provider("shared")).await;

    let (status, html) = t.get("/admin/providers").await;
    assert_eq!(status, StatusCode::OK);
    let (global, users) = html.split_once("Users' providers").expect(&html);
    assert!(global.contains(r#"id="provider-shared""#), "{html}");
    assert!(!global.contains(r#"id="provider-claude""#), "{html}");
    for expected in [
        "Ann Example (ann)",
        r#"id="user-instance-ann-claude""#,
        r#"id="user-instance-bob-claude""#,
        "/admin/providers/users/ann/claude/disable",
        "/admin/providers/users/bob/claude/disable",
        "/admin/providers/users/ann/claude/remove",
    ] {
        assert!(users.contains(expected), "{expected}\n{html}");
    }
    assert!(!users.contains("shared"), "{html}");
    // Nothing the owner typed reaches the admin: not the key, and not even the settings.
    for page in [
        "/admin/providers",
        "/admin/providers/users/ann/claude/remove",
    ] {
        let (_, html) = t.get(page).await;
        assert!(!html.contains("sk-ant-secret"), "{page}\n{html}");
        assert!(!html.contains("2048"), "{page}\n{html}");
    }

    // A member's own page has no such section, and no admin page is theirs.
    let (_, html, _) = t.send(ann.clone(), Method::GET, "/providers", None).await;
    assert!(!html.contains("Users' providers"), "{html}");
    assert!(!html.contains("Ann Example"), "{html}");

    // A provider named like the section's path keeps its own pages.
    t.post("/admin/providers", &global_provider("users")).await;
    for path in ["/admin/providers/users", "/admin/providers/users/edit"] {
        let (status, _) = t.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn an_admin_disables_enables_and_deletes_a_members_provider_and_only_an_admin_can() {
    let env = env().await;
    with_users(&env);
    let t = env.providers().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for who in [&ann, &bob] {
        t.send(who.clone(), Method::POST, "/providers", Some(ANTHROPIC))
            .await;
    }
    let view = t.manager.owned_by(&ann.user).get("claude").await.unwrap();
    let problem = |who: &WebUser| {
        env.registry
            .model_problem(Some(&who.user), &"my:claude/m".parse().unwrap())
    };
    assert_eq!(problem(&ann), None);

    // No member gets any of the forms, and the right form with the wrong token changes nothing.
    for (method, action) in [
        (Method::GET, "remove"),
        (Method::POST, "disable"),
        (Method::POST, "enable"),
        (Method::POST, "remove"),
    ] {
        let path = format!("/admin/providers/users/ann/claude/{action}");
        for who in [ann.clone(), bob.clone(), guest()] {
            let pairs = (method == Method::POST).then_some(&[][..]);
            let (status, _, _) = t.send(who, method.clone(), &path, pairs).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
        if method == Method::POST {
            let response = call(
                t.router(Some(owner())),
                Method::POST,
                &path,
                &[],
                Some(&encode(&[("csrf", "wrong")])),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        }
    }
    let now = t.manager.owned_by(&ann.user).get("claude").await.unwrap();
    assert_eq!(now, view, "nothing changed");

    // Disabled: 303 to the list, the owner sees it on her page and in her agents' models.
    let (status, _, location) = t
        .post("/admin/providers/users/ann/claude/disable", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers#user-instances"));
    assert!(problem(&ann).unwrap().contains(ADMIN_DISABLED));
    assert_eq!(problem(&bob), None);
    for path in ["/providers", "/providers/claude"] {
        let (_, html, _) = t.send(ann.clone(), Method::GET, path, None).await;
        assert!(html.contains("disabled"), "{path}\n{html}");
        assert!(html.contains(ADMIN_DISABLED), "{path}\n{html}");
    }
    let (_, html) = t.get("/admin/providers").await;
    assert!(
        html.contains("/admin/providers/users/ann/claude/enable"),
        "{html}"
    );
    assert!(
        html.contains("/admin/providers/users/bob/claude/disable"),
        "{html}"
    );

    // Her restart doesn't bring it back.
    let (status, _, _) = t
        .send(
            ann.clone(),
            Method::POST,
            "/providers/claude/restart",
            Some(&[]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(problem(&ann).unwrap().contains(ADMIN_DISABLED));
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/providers/claude", None)
        .await;
    assert!(html.contains(ADMIN_DISABLED), "{html}");

    // Enabled: running again.
    let (status, _, location) = t
        .post("/admin/providers/users/ann/claude/enable", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers#user-instances"));
    assert_eq!(problem(&ann), None);
    let again = t.manager.owned_by(&ann.user).get("claude").await.unwrap();
    assert_eq!(again.status, InstanceStatus::Running);
    assert!(!again.admin_disabled);

    // Deleting asks first, then removes it as the owner's Remove does, with its secret.
    let (status, html) = t.get("/admin/providers/users/ann/claude/remove").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("Delete Ann Example (ann)'s claude?"),
        "{html}"
    );
    assert!(
        t.manager.owned_by(&ann.user).get("claude").await.is_ok(),
        "the page changes nothing"
    );
    let (status, _, location) = t
        .post("/admin/providers/users/ann/claude/remove", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/providers#user-instances"));
    assert!(
        t.manager
            .owned_by(&ann.user)
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(user_secret(&env, "ann", view.id, "api_key").await, None);
    assert!(t.manager.owned_by(&bob.user).get("claude").await.is_ok());
    let (_, html) = t.get("/admin/providers").await;
    assert!(!html.contains("user-instance-ann-claude"), "{html}");
    assert!(html.contains("user-instance-bob-claude"), "{html}");

    // What isn't there is a 404, not a change: a gone instance, an unknown or invalid owner.
    for (method, path) in [
        (Method::POST, "/admin/providers/users/ann/claude/disable"),
        (Method::POST, "/admin/providers/users/ann/claude/remove"),
        (Method::GET, "/admin/providers/users/ann/claude/remove"),
        (Method::POST, "/admin/providers/users/nobody/claude/enable"),
        (
            Method::POST,
            "/admin/providers/users/NOT_A_USER/claude/enable",
        ),
    ] {
        let pairs = (method == Method::POST).then_some(&[][..]);
        let (status, _, _) = t.send(owner(), method, path, pairs).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

/// The fields for a global Anthropic provider called `name`.
fn global_provider(name: &str) -> [(&str, &str); 4] {
    [
        ("plugin", "anthropic"),
        ("name", name),
        ("f.api_key", "sk-global"),
        ("f.max_tokens", "100"),
    ]
}

/// The provider of the plugin [`serve_plugin`] runs: one model, which answers with nothing.
struct TaggedProvider;

#[async_trait]
impl doozers_types::Provider for TaggedProvider {
    async fn list_models(&self) -> doozers_types::Result<Vec<doozers_types::ModelInfo>> {
        Ok(vec![doozers_types::ModelInfo {
            id: "tagged-1".to_owned(),
            display_name: None,
            context_window: None,
            max_output_tokens: None,
            media_types: Vec::new(),
            reasoning: false,
        }])
    }

    async fn complete(
        &self,
        _: doozers_types::CompletionRequest,
    ) -> doozers_types::Result<
        futures::stream::BoxStream<'static, doozers_types::Result<doozers_types::CompletionEvent>>,
    > {
        Err(doozers_types::Error::other("this plugin completes nothing"))
    }
}

/// Runs a remote provider plugin `tagged` in this process, with one setting `tag`, and says where
/// it listens. Cancel the token to stop it.
async fn serve_plugin(
    state: &std::path::Path,
) -> (std::net::SocketAddr, tokio_util::sync::CancellationToken) {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        #[allow(dead_code)]
        tag: String,
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stop = CancellationToken::new();
    let server = doozers_plugin_sdk::RemoteServer::new(
        listener,
        state.join("state"),
        doozers_plugin_sdk::RemoteAuth::None,
    )
    .shutdown_on(stop.clone().cancelled_owned());
    let addr = server.local_addr().unwrap();
    tokio::spawn(
        doozers_plugin_sdk::ProviderPlugin::new("tagged", "1.0.0")
            .instance_fields([doozers_types::InstanceField::string("tag").label("Tag")])
            .serve_remote(server, |ctx: doozers_plugin_sdk::Configure| async move {
                let _: Config = ctx.parse_config()?;
                Ok(TaggedProvider)
            }),
    );
    (addr, stop)
}

/// A plugin that has no instance yet has never been asked what its settings are, and the pages
/// still offer it and show its form, so that its first instance can be added there.
#[tokio::test]
async fn the_first_instance_of_a_provider_plugin_is_added_on_the_pages() {
    let state = tempfile::tempdir().unwrap();
    let (addr, stop) = serve_plugin(state.path()).await;
    let (env, sessions, runtime) = daemon_with(
        Arc::new(SlowProvider),
        &format!("[provider.tagged]\ncomponent = \"tagged\"\naddress = \"http://{addr}\"\n"),
    )
    .await;
    // What the daemon does when its plugin host exists: credentials of the remote plugin (none
    // are needed), then the host is bound and the instances that waited start.
    runtime
        .plugins
        .set(
            crate::config::Kind::Provider,
            "tagged",
            crate::plugins::ConnectionUpdate::new(crate::plugins::AuthMethod::None),
            None,
        )
        .await
        .unwrap();
    let host = Arc::new(crate::plugin_host::PluginHost::new(
        crate::plugin_host::Launcher::new(
            env.root().clone(),
            std::path::PathBuf::from("/nonexistent/doozers"),
            Ok(()),
        )
        .env(|_| None),
        crate::plugin_host::ChannelWiring {
            registry: env.registry.clone(),
            sessions: sessions.clone(),
            blobs: env.blobs.clone(),
        },
        runtime.plugins.clone(),
    ));
    runtime
        .providers
        .host()
        .bind_plugins(host.clone(), runtime.store.clone());
    runtime.providers.start_deferred().await;
    // The plugin has no instance, so nothing has asked it what its settings are.
    let listed = runtime.providers.list().await.unwrap();
    assert!(listed.iter().all(|view| view.plugin != "tagged"));
    let t = Providers {
        app: env.app.clone(),
        manager: runtime.providers.clone(),
    };

    // The picker offers the plugin, and the form of the plugin asks for its settings.
    let (status, html) = t.get("/admin/providers/new").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("/admin/providers/new?plugin=tagged"),
        "{html}"
    );
    let (status, html) = t.get("/admin/providers/new?plugin=tagged").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains(r#"name="f.tag""#) && html.contains(r#"name="plugin" value="tagged""#),
        "{html}"
    );

    // Posting the form adds the instance, which runs once the plugin has answered.
    let (status, html, location) = t
        .post(
            "/admin/providers",
            &[("plugin", "tagged"), ("name", "first"), ("f.tag", "a")],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    assert_eq!(location.as_deref(), Some("/admin/providers/first"));
    let view = t.manager.get("first").await.unwrap();
    assert_eq!(view.plugin, "tagged");
    assert_eq!(view.settings, serde_json::json!({ "tag": "a" }));
    let model = "first/tagged-1".parse().unwrap();
    tokio::time::timeout(WAIT, async {
        while env.registry.resolve_model(None, &model).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the plugin never registered its provider");
    assert_eq!(
        t.manager.get("first").await.unwrap().status,
        InstanceStatus::Running
    );

    host.stop_all().await;
    stop.cancel();
    env.shutdown.cancel();
    sessions.closed().await;
}

//! Router-level tests of the Channels pages over the test configuration, a real
//! [`InstanceManager`] over a recording host (`instances::fake`), and the secret store of the test
//! root. The host has the plugins `irc` and `discord`, which declare a server and a secret token
//! and get the `core.*` settings, and the built-in `web`, whose one channel is locked.
use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::admin::ChannelStatuses;
use crate::config::{ChannelInstanceRecord, InstanceName};
use crate::instances::InstanceView;
use doozers_types::InstanceField;

use super::agents::guest;
use super::user_agents::{new_agent, user, with_users};
use super::*;
use crate::channels::core_fields;
use crate::instances::fake::FakeHost;
use crate::instances::{InstanceManager, InstanceManagerOptions, InstanceStatus, Settings};
use crate::secrets::SecretPath;
use crate::sessions::ChannelStatusRecord;

type Manager = InstanceManager<FakeHost>;

const XSS: &str = "<script>alert(1)</script>";

fn encode(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// What the channels report, which a test sets.
#[derive(Default)]
struct Statuses(Mutex<BTreeMap<InstanceName, ChannelStatusRecord>>);

impl ChannelStatuses for Statuses {
    fn channel_statuses(&self) -> BTreeMap<InstanceName, ChannelStatusRecord> {
        self.0.lock().unwrap().clone()
    }
}

/// The channel pages over this environment's store and secret store.
struct Channels {
    app: WebApp,
    manager: Arc<Manager>,
    host: Arc<FakeHost>,
    routes: Arc<crate::routes::Routes>,
    users: Arc<crate::users::Users>,
    statuses: Arc<Statuses>,
}

impl Env {
    /// The pages with the channels `web` (the built-in one) already running.
    async fn channels(&self) -> Channels {
        let mut fields = vec![
            InstanceField::string("server").label("Server").required(),
            InstanceField::string("token").label("Token").secret(),
        ];
        fields.extend(core_fields());
        let host = Arc::new(FakeHost::new(&["irc", "discord"], fields).with_builtin("web"));
        let manager = InstanceManager::start(InstanceManagerOptions {
            store: self.store.clone(),
            root: self.root().clone(),
            secrets: self.secrets.clone(),
            config: self.registry.live_config().clone(),
            host: host.clone(),
            agent_lock: Arc::default(),
        })
        .await
        .unwrap();
        manager
            .add(
                "web",
                "web",
                Settings {
                    values: serde_json::json!({}),
                    ..Settings::default()
                },
            )
            .await
            .unwrap();
        host.clear_calls();
        Channels {
            app: self.app.clone(),
            manager,
            host,
            routes: self.shared_routes().await,
            users: Arc::new(
                crate::users::Users::open(
                    self.store.clone(),
                    crate::users::UserList::default(),
                    &self.registry.config(),
                    &self.root().config_file(),
                )
                .await
                .unwrap(),
            ),
            statuses: Arc::default(),
        }
    }
}

impl Channels {
    fn router(&self, user: Option<WebUser>) -> axum::Router {
        let app = self
            .app
            .install_channels(
                RouterBuilder::new(),
                self.manager.clone(),
                self.routes.clone(),
                self.users.clone(),
                self.statuses.clone(),
            )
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

    /// Adds a channel of `plugin` the way the form posts it.
    async fn add(&self, plugin: &str, name: &str) -> InstanceView {
        let (status, html, _) = self
            .post(
                "/admin/channels",
                &[
                    ("plugin", plugin),
                    ("name", name),
                    ("f.server", "irc.example.com"),
                    ("f.token", "tok-secret"),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
        self.manager.get(name).await.unwrap()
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

#[tokio::test]
async fn only_an_admin_gets_the_pages_and_every_post_needs_the_csrf_token() {
    let env = env().await;
    let t = env.channels().await;
    t.add("irc", "libera").await;
    let before = t.manager.get("libera").await.unwrap();
    t.host.clear_calls();

    for path in [
        "/admin/channels",
        "/admin/channels/new",
        "/admin/channels/libera",
        "/admin/channels/libera/edit",
        "/admin/channels/libera/rename",
        "/admin/channels/libera/remove",
    ] {
        let (status, _, _) = t.send(guest(), Method::GET, path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    // No login at all.
    let response = call(t.router(None), Method::GET, "/admin/channels", &[], None).await;
    assert_ne!(response.status(), StatusCode::OK);

    // A guest's post is refused even with the right token, and the right form with the wrong
    // token is refused for an admin, for every change.
    let posts: [(&str, Vec<(&str, &str)>); 6] = [
        (
            "/admin/channels",
            vec![
                ("plugin", "irc"),
                ("name", "second"),
                ("f.server", "irc.example.com"),
            ],
        ),
        (
            "/admin/channels/libera/edit",
            vec![("plugin", "irc"), ("f.server", "irc.other.example")],
        ),
        (
            "/admin/channels/libera/rename",
            vec![("new", "libera-chat")],
        ),
        ("/admin/channels/libera/remove", vec![]),
        ("/admin/channels/libera/restart", vec![]),
        ("/admin/channel-plugins/irc/restart", vec![]),
    ];
    for (path, pairs) in &posts {
        let (status, _, _) = t
            .send(guest(), Method::POST, path, Some(pairs.as_slice()))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        let mut all = vec![("csrf", "wrong")];
        all.extend(pairs.iter().copied());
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
    // Nothing changed, and the host was asked nothing.
    assert_eq!(t.manager.get("libera").await.unwrap(), before);
    assert_eq!(t.manager.list().await.unwrap().len(), 2);
    assert_eq!(t.host.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn the_new_channel_page_offers_the_plugins_and_then_the_form_of_the_one_chosen() {
    let env = env().await;
    let t = env.channels().await;
    let (status, html) = t.get("/admin/channels/new").await;
    assert_eq!(status, StatusCode::OK);
    for plugin in ["irc", "discord"] {
        assert!(
            html.contains(&format!("/admin/channels/new?plugin={plugin}")),
            "{html}"
        );
    }
    // The web channel is part of Doozers: it isn't a plugin to add.
    assert!(!html.contains("new?plugin=web"), "{html}");
    // The host was asked what each plugin's settings are before they were offered.
    let calls = t.host.calls();
    assert!(
        calls.contains(&"refresh:irc".to_owned()) && calls.contains(&"refresh:discord".to_owned()),
        "{calls:?}"
    );

    t.host.clear_calls();
    let (status, html) = t.get("/admin/channels/new?plugin=irc").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t.host.calls(), ["refresh:irc"]);
    // A box for each setting of the plugin, the secret write-only, and the group Doozers adds.
    for expected in [
        r#"name="f.server""#,
        r#"name="f.token""#,
        r#"type="password""#,
        r#"name="f.core.unknown_senders""#,
        r#"name="f.core.max_blob""#,
        r#"name="f.core.deadline""#,
        r#"name="f.core.concurrency""#,
        r#"name="plugin" value="irc""#,
        r#"name="name""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    let (status, _) = t.get("/admin/channels/new?plugin=nonesuch").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn adding_a_channel_stores_it_starts_it_and_never_shows_its_secret() {
    let env = env().await;
    let t = env.channels().await;
    let (status, _, location) = t
        .post(
            "/admin/channels",
            &[
                ("plugin", "irc"),
                ("name", "libera"),
                ("f.server", "irc.libera.chat"),
                ("f.token", "tok-secret"),
                ("f.core.deadline", "30s"),
                ("f.core.concurrency", "2"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels/libera"));
    assert_eq!(
        t.host.calls(),
        ["refresh:irc", "refresh:irc", "start:libera"]
    );

    let view = t.manager.get("libera").await.unwrap();
    assert_eq!(view.status, InstanceStatus::Running);
    // The `core.*` settings are the group `core` of the settings; the secret isn't among them.
    assert_eq!(
        view.settings,
        serde_json::json!({
            "server": "irc.libera.chat",
            "core": { "deadline": "30s", "concurrency": 2 },
        })
    );
    assert_eq!(
        secret(&env, view.id, "token").await.as_deref(),
        Some("tok-secret")
    );

    for path in [
        "/admin/channels",
        "/admin/channels/libera",
        "/admin/channels/libera/edit",
    ] {
        let (status, html) = t.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.contains("tok-secret"), "{path}\n{html}");
    }
    let (_, html) = t.get("/admin/channels/libera").await;
    for shown in [
        "irc.libera.chat",
        "stored",
        "30s",
        "running",
        "Send deadline",
    ] {
        assert!(html.contains(shown), "{shown}\n{html}");
    }
    let (_, html) = t.get("/admin/channels").await;
    assert!(
        html.contains("/admin/channels/libera") && html.contains("<code>irc</code>"),
        "{html}"
    );
}

#[tokio::test]
async fn a_form_that_is_refused_is_shown_again_with_the_reason_and_nothing_is_stored() {
    let env = env().await;
    let t = env.channels().await;
    // Not a number: caught by the form, next to its field.
    let (status, html, _) = t
        .post(
            "/admin/channels",
            &[
                ("plugin", "irc"),
                ("name", "libera"),
                ("f.server", "irc.libera.chat"),
                ("f.token", "tok-typed"),
                ("f.core.concurrency", "many"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        html.contains("must be a whole number") && html.contains(r#"value="many""#),
        "{html}"
    );
    // A typed secret isn't filled in again.
    assert!(!html.contains("tok-typed"), "{html}");
    // A required setting missing: caught by the manager, with its key.
    let (status, html, _) = t
        .post("/admin/channels", &[("plugin", "irc"), ("name", "libera")])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("server: is required"), "{html}");
    // A name that isn't valid or is reserved, escaped when shown again.
    for name in ["new", "bad name", XSS] {
        let (status, html, _) = t
            .post(
                "/admin/channels",
                &[("plugin", "irc"), ("name", name), ("f.server", "x")],
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        assert!(!html.contains(XSS), "{html}");
    }
    // A plugin that doesn't exist.
    let (status, _, _) = t
        .post("/admin/channels", &[("plugin", "nonesuch"), ("name", "x")])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(t.manager.list().await.unwrap().len(), 1);

    // A name in use is a conflict, in any case.
    t.add("irc", "libera").await;
    let (status, html, _) = t
        .post(
            "/admin/channels",
            &[("plugin", "irc"), ("name", "LIBERA"), ("f.server", "x")],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        html.contains("already an instance with that name"),
        "{html}"
    );
}

/// The list and the page of a channel show what the host reports now, and why a channel that
/// isn't running isn't.
#[tokio::test]
async fn the_pages_show_how_each_channel_is_doing_now() {
    let env = env().await;
    let t = env.channels().await;
    let starting = t.add("irc", "slow").await;
    let backing_off = t.add("irc", "flaky").await;
    let failed = t.add("discord", "broken").await;
    let disabled = t.add("discord", "off").await;
    t.host.set_status(starting.id, InstanceStatus::Starting);
    t.host.set_status(
        backing_off.id,
        InstanceStatus::BackingOff {
            until: Timestamp::now(),
            error: "connection refused".to_owned(),
        },
    );
    t.host.set_status(
        failed.id,
        InstanceStatus::Failed("the plugin refused its settings".to_owned()),
    );
    t.host.set_status(
        disabled.id,
        InstanceStatus::Disabled("its plugin is gone".to_owned()),
    );

    let (_, html) = t.get("/admin/channels").await;
    for shown in [
        "starting",
        "retrying",
        "connection refused",
        "Next attempt",
        "failed",
        "the plugin refused its settings",
        "disabled",
        "its plugin is gone",
        "running",
    ] {
        assert!(html.contains(shown), "{shown}\n{html}");
    }
    let (_, html) = t.get("/admin/channels/flaky").await;
    assert!(
        html.contains("retrying") && html.contains("isn't running"),
        "{html}"
    );
    assert!(html.contains("connection refused"), "{html}");
    let (_, html) = t.get("/admin/channels/broken").await;
    assert!(
        html.contains("failed") && html.contains("the plugin refused its settings"),
        "{html}"
    );
    // The form of a channel that fails says so, and that saving starts it again.
    let (status, html) = t.get("/admin/channels/broken/edit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Saving starts it again"), "{html}");
    let (status, _) = t.get("/admin/channels/nonesuch").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_edit_keeps_a_blank_secret_replaces_a_typed_one_and_refuses_a_stale_form() {
    let env = env().await;
    let t = env.channels().await;
    let view = t.add("irc", "libera").await;
    let (status, html) = t.get("/admin/channels/libera/edit").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains(r#"value="irc.example.com""#)
            && html.contains("stored; leave blank to keep it"),
        "{html}"
    );
    assert!(
        html.contains(r#"name="clear.token""#),
        "an optional secret can be removed: {html}"
    );
    let at = view.updated_at.to_string();

    // A blank secret keeps the stored one, and the channel starts again with the new settings.
    t.host.clear_calls();
    let (status, _, location) = t
        .post(
            "/admin/channels/libera/edit",
            &[
                ("plugin", "irc"),
                ("updated_at", &at),
                ("f.server", "irc.other.example"),
                ("f.token", ""),
                ("f.core.deadline", "1m"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels/libera"));
    assert_eq!(t.host.calls(), ["refresh:irc", "start:libera"]);
    let edited = t.manager.get("libera").await.unwrap();
    assert_eq!(
        edited.settings,
        serde_json::json!({ "server": "irc.other.example", "core": { "deadline": "1m" } })
    );
    assert_eq!(
        secret(&env, view.id, "token").await.as_deref(),
        Some("tok-secret")
    );

    // The same form again is stale now.
    let (status, html, _) = t
        .post(
            "/admin/channels/libera/edit",
            &[
                ("plugin", "irc"),
                ("updated_at", &at),
                ("f.server", "irc.third.example"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(html.contains("Reload the current values"), "{html}");
    assert_eq!(
        t.manager.get("libera").await.unwrap().settings["server"],
        "irc.other.example"
    );

    // A typed secret replaces the stored one, and ticking the box removes it.
    let at = edited.updated_at.to_string();
    let (status, _, _) = t
        .post(
            "/admin/channels/libera/edit",
            &[
                ("updated_at", &at),
                ("f.server", "irc.other.example"),
                ("f.token", "tok-new"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        secret(&env, view.id, "token").await.as_deref(),
        Some("tok-new")
    );
    let at = t
        .manager
        .get("libera")
        .await
        .unwrap()
        .updated_at
        .to_string();
    let (status, _, _) = t
        .post(
            "/admin/channels/libera/edit",
            &[
                ("updated_at", &at),
                ("f.server", "irc.other.example"),
                ("clear.token", "on"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(secret(&env, view.id, "token").await, None);

    // A value that isn't of its type is shown again with what was typed.
    let at = t
        .manager
        .get("libera")
        .await
        .unwrap()
        .updated_at
        .to_string();
    let (status, html, _) = t
        .post(
            "/admin/channels/libera/edit",
            &[
                ("updated_at", &at),
                ("f.server", "irc.other.example"),
                ("f.core.concurrency", "lots"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(r#"value="lots""#), "{html}");
    let (status, html, _) = t
        .post(
            "/admin/channels/libera/edit",
            &[("updated_at", "not a time"), ("f.server", "x")],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("reload the form"), "{html}");
}

#[tokio::test]
async fn renaming_a_channel_restarts_it_under_the_new_name_and_refuses_bad_names() {
    let env = env().await;
    let t = env.channels().await;
    let view = t.add("irc", "libera").await;
    t.add("irc", "oftc").await;

    let (status, html) = t.get("/admin/channels/libera/rename").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"name="new""#), "{html}");

    t.host.clear_calls();
    let (status, _, location) = t
        .post("/admin/channels/libera/rename", &[("new", "libera-chat")])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels/libera-chat"));
    assert_eq!(
        t.host.calls(),
        ["stop:libera", "refresh:irc", "start:libera-chat"]
    );
    // The same instance, with its settings and secrets, under the new name.
    let renamed = t.manager.get("libera-chat").await.unwrap();
    assert_eq!(renamed.id, view.id);
    assert_eq!(renamed.settings, view.settings);
    assert_eq!(
        secret(&env, view.id, "token").await.as_deref(),
        Some("tok-secret")
    );
    let (status, _) = t.get("/admin/channels/libera").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The names the manager refuses are shown on the form again, with what was typed.
    for (new, expected) in [
        ("oftc", StatusCode::CONFLICT),
        ("OFTC", StatusCode::CONFLICT),
        ("new", StatusCode::BAD_REQUEST),
        ("bad name", StatusCode::BAD_REQUEST),
        ("", StatusCode::BAD_REQUEST),
        (XSS, StatusCode::BAD_REQUEST),
    ] {
        let (status, html, _) = t
            .post("/admin/channels/libera-chat/rename", &[("new", new)])
            .await;
        assert_eq!(status, expected, "{new:?}");
        assert!(!html.contains(XSS), "{html}");
    }
    assert!(t.manager.get("libera-chat").await.is_ok());
}

#[tokio::test]
async fn removing_a_channel_stops_it_and_deletes_its_secrets() {
    let env = env().await;
    let t = env.channels().await;
    let view = t.add("irc", "libera").await;
    let (status, html) = t.get("/admin/channels/libera/remove").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Remove channel"), "{html}");

    t.host.clear_calls();
    let (status, _, location) = t.post("/admin/channels/libera/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels"));
    assert_eq!(t.host.calls(), ["stop:libera"]);
    assert!(t.manager.get("libera").await.is_err());
    assert_eq!(secret(&env, view.id, "token").await, None);
    let (status, _, _) = t.post("/admin/channels/libera/remove", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The web channel is part of Doozers: its pages offer no way to remove, rename, or edit it, and
/// the posts are refused too. It can be restarted.
#[tokio::test]
async fn the_web_channel_can_be_restarted_and_nothing_else() {
    let env = env().await;
    let t = env.channels().await;
    let (status, html) = t.get("/admin/channels/web").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("part of Doozers"), "{html}");
    for link in [
        "/admin/channels/web/remove",
        "/admin/channels/web/rename",
        "/admin/channels/web/edit",
    ] {
        assert!(!html.contains(link), "{link}\n{html}");
    }
    assert!(html.contains("/admin/channels/web/restart"), "{html}");
    let (_, html) = t.get("/admin/channels").await;
    assert!(!html.contains("/admin/channels/web/remove"), "{html}");

    for path in [
        "/admin/channels/web/remove",
        "/admin/channels/web/rename",
        "/admin/channels/web/edit",
    ] {
        let (status, html) = t.get(path).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert!(html.contains("part of Doozers"), "{path}\n{html}");
    }
    let (status, _, _) = t.post("/admin/channels/web/remove", &[]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _, _) = t
        .post("/admin/channels/web/rename", &[("new", "chat")])
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(t.manager.get("web").await.is_ok());
    // It can't be added again.
    assert!(!t.manager.plugins().contains(&"web".to_owned()));

    t.host.clear_calls();
    let (status, _, location) = t.post("/admin/channels/web/restart", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels/web"));
    assert_eq!(t.host.calls(), ["retry:web", "refresh:web", "start:web"]);
}

#[tokio::test]
async fn restarting_one_channel_or_every_channel_of_a_plugin() {
    let env = env().await;
    let t = env.channels().await;
    t.add("irc", "libera").await;
    t.add("irc", "oftc").await;
    t.add("discord", "guild").await;

    // One channel: its plugin is told to forget a failure, then the channel starts again.
    t.host.clear_calls();
    let (status, _, location) = t.post("/admin/channels/oftc/restart", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels/oftc"));
    assert_eq!(t.host.calls(), ["retry:irc", "refresh:irc", "start:oftc"]);

    // Every channel of a plugin, and no other.
    t.host.clear_calls();
    let (_, html) = t.get("/admin/channels").await;
    assert!(
        html.contains("/admin/channel-plugins/irc/restart")
            && html.contains("/admin/channel-plugins/discord/restart"),
        "{html}"
    );
    let (status, _, location) = t.post("/admin/channel-plugins/irc/restart", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels"));
    assert_eq!(
        t.host.calls(),
        [
            "retry:irc",
            "refresh:irc",
            "start:libera",
            "refresh:irc",
            "start:oftc"
        ]
    );

    let (status, _, _) = t.post("/admin/channels/nonesuch/restart", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A channel whose start is refused is stored and listed as disabled with the reason, and a
/// restart tries it again.
#[tokio::test]
async fn a_channel_that_does_not_start_is_listed_with_why_and_can_be_restarted() {
    let env = env().await;
    let t = env.channels().await;
    t.host.refuse_to_start("libera");
    let view = t.add("irc", "libera").await;
    assert!(matches!(view.status, InstanceStatus::Disabled(_)));
    let (_, html) = t.get("/admin/channels").await;
    assert!(
        html.contains("disabled") && html.contains("it cannot start"),
        "{html}"
    );
    let (status, _, _) = t.post("/admin/channels/libera/restart", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(matches!(
        t.manager.get("libera").await.unwrap().status,
        InstanceStatus::Disabled(_)
    ));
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

/// What the form of a member's channel posts, with the admin-only setting a member's form doesn't
/// have.
const MINE: &[(&str, &str)] = &[
    ("plugin", "irc"),
    ("name", "libera"),
    ("f.server", "irc.libera.chat"),
    ("f.token", "tok-secret"),
    ("f.core.unknown_senders", "disabled"),
];

impl Channels {
    /// As [`send`](Self::send) with a CSRF token that is wrong.
    async fn send_forged(&self, user: &WebUser, path: &str, pairs: &[(&str, &str)]) -> StatusCode {
        let mut all = vec![("csrf", "wrong")];
        all.extend_from_slice(pairs);
        call(
            self.router(Some(user.clone())),
            Method::POST,
            path,
            &[],
            Some(&encode(&all)),
        )
        .await
        .status()
    }

    /// Tells the running configuration about the channel `name` that `owner` owns, as the
    /// channel host does when it starts one: routes can only name channels that are in it.
    fn register(&self, env: &Env, owner: &WebUser, name: &str) -> InstanceName {
        let own = InstanceName::new(name).unwrap();
        let key = InstanceName::owned(&owner.user, &own);
        env.registry
            .live_config()
            .set_channel_instance(ChannelInstanceRecord::new(
                key.clone(),
                InstanceName::new("irc").unwrap(),
                "irc",
            ));
        key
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
async fn a_member_adds_a_channel_that_only_they_have_and_no_one_else_reaches_it() {
    let env = env().await;
    with_users(&env);
    let t = env.channels().await;
    let (ann, bob) = (member("ann"), member("bob"));

    let (status, html, _) = t.send(ann.clone(), Method::GET, "/channels", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("You have no channels yet."), "{html}");
    // The nav has the page in the You group, and the admin's pages stay the admin's.
    assert!(html.contains(r#"href="/channels""#), "{html}");
    for path in [
        "/admin/channels",
        "/admin/channels/new",
        "/admin/channels/web",
        "/admin/channels/web/edit",
    ] {
        let (status, _, _) = t.send(ann.clone(), Method::GET, path, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    for path in ["/admin/channels", "/admin/channel-plugins/irc/restart"] {
        let (status, _, _) = t.send(ann.clone(), Method::POST, path, Some(MINE)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }

    // The plugins on offer are the same, and the form has no unknown-senders setting.
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/new", None)
        .await;
    assert!(html.contains("/channels/new?plugin=irc"), "{html}");
    assert!(!html.contains("new?plugin=web"), "{html}");
    let (status, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/new?plugin=irc", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [r#"name="f.server""#, r#"name="f.core.max_blob""#] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("unknown_senders"), "{html}");

    // A posted unknown-senders setting is ignored.
    let (status, _, location) = t
        .send(ann.clone(), Method::POST, "/channels", Some(MINE))
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/channels/libera"));
    let view = t.manager.owned_by(&ann.user).get("libera").await.unwrap();
    assert_eq!(view.owner, Some(ann.user.clone()));
    assert_eq!(
        view.settings,
        serde_json::json!({ "server": "irc.libera.chat" })
    );
    assert_eq!(
        user_secret(&env, "ann", view.id, "token").await.as_deref(),
        Some("tok-secret")
    );
    assert!(t.host.calls().contains(&"start:ann/libera".to_owned()));
    // It isn't a global channel.
    assert_eq!(t.manager.list().await.unwrap().len(), 1);

    // Her pages show it without its secret.
    for path in ["/channels", "/channels/libera", "/channels/libera/edit"] {
        let (status, html, _) = t.send(ann.clone(), Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(!html.contains("tok-secret"), "{path}\n{html}");
        assert!(html.contains("/channels/libera"), "{path}\n{html}");
        assert!(!html.contains("unknown_senders"), "{path}\n{html}");
    }
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    for shown in [
        "irc.libera.chat",
        "stored",
        "/channels/libera/routes",
        "/account/identities",
    ] {
        assert!(html.contains(shown), "{shown}\n{html}");
    }

    // An edit that posts the setting a member's form doesn't have, with a value that would be
    // refused if it counted, saves the rest.
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            "/channels/libera/edit",
            Some(&[
                ("plugin", "irc"),
                ("f.server", "irc.other.example"),
                ("f.core.unknown_senders", "pairing"),
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/channels/libera"));
    let view = t.manager.owned_by(&ann.user).get("libera").await.unwrap();
    assert_eq!(
        view.settings,
        serde_json::json!({ "server": "irc.other.example" })
    );

    // Another member and the admin don't see it, and any page or change of it is a 404 for them.
    let (_, html, _) = t.send(bob.clone(), Method::GET, "/channels", None).await;
    assert!(!html.contains(r#"id="channel-libera""#), "{html}");
    let (_, html) = t.get("/admin/channels").await;
    assert!(!html.contains(r#"id="channel-libera""#), "{html}");
    let edit = [("plugin", "irc"), ("f.server", "x")];
    for (method, path, pairs) in [
        (Method::GET, "/channels/libera", None),
        (Method::GET, "/channels/libera/edit", None),
        (Method::GET, "/channels/libera/rename", None),
        (Method::GET, "/channels/libera/remove", None),
        (Method::GET, "/channels/libera/routes", None),
        (Method::GET, "/channels/libera/routes/new", None),
        (Method::POST, "/channels/libera/edit", Some(&edit[..])),
        (
            Method::POST,
            "/channels/libera/rename",
            Some(&[("new", "x")][..]),
        ),
        (Method::POST, "/channels/libera/restart", Some(&[][..])),
        (Method::POST, "/channels/libera/remove", Some(&[][..])),
        (
            Method::POST,
            "/channels/libera/routes",
            Some(&[("agent", "jeeves")][..]),
        ),
    ] {
        let (status, _, _) = t.send(bob.clone(), method, path, pairs).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _, _) = t
        .send(owner(), Method::GET, "/admin/channels/libera", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        t.manager.owned_by(&ann.user).get("libera").await.unwrap(),
        view
    );

    // Bob may call his own channel the same, and so may the admin's global channel.
    for user in [&bob, &owner()] {
        let (status, _, _) = t
            .send(user.clone(), Method::POST, "/channels", Some(MINE))
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    t.add("irc", "libera").await;
    assert_eq!(t.manager.owned_by(&ann.user).list().await.unwrap().len(), 1);
    assert_eq!(t.manager.owned_by(&bob.user).list().await.unwrap().len(), 1);
    assert_eq!(t.manager.list().await.unwrap().len(), 2);

    // She restarts, renames, and removes it herself, and removing takes its secret.
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            "/channels/libera/restart",
            Some(&[]),
        )
        .await;
    assert_eq!(
        (status, location.as_deref()),
        (StatusCode::SEE_OTHER, Some("/channels/libera"))
    );
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            "/channels/libera/rename",
            Some(&[("new", "home")]),
        )
        .await;
    assert_eq!(
        (status, location.as_deref()),
        (StatusCode::SEE_OTHER, Some("/channels/home"))
    );
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            "/channels/home/remove",
            Some(&[]),
        )
        .await;
    assert_eq!(
        (status, location.as_deref()),
        (StatusCode::SEE_OTHER, Some("/channels"))
    );
    assert!(
        t.manager
            .owned_by(&ann.user)
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(user_secret(&env, "ann", view.id, "token").await, None);
    assert_eq!(t.manager.owned_by(&bob.user).list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn every_change_to_a_members_channel_and_its_routes_needs_the_csrf_token() {
    let env = env().await;
    with_users(&env);
    let t = env.channels().await;
    let ann = member("ann");
    t.send(ann.clone(), Method::POST, "/channels", Some(MINE))
        .await;
    t.register(&env, &ann, "libera");
    let before = t.manager.owned_by(&ann.user).get("libera").await.unwrap();
    t.host.clear_calls();

    let posts: [(&str, Vec<(&str, &str)>); 11] = [
        ("/channels", MINE.to_vec()),
        (
            "/channels/libera/edit",
            vec![("plugin", "irc"), ("f.server", "x")],
        ),
        ("/channels/libera/rename", vec![("new", "home")]),
        ("/channels/libera/remove", vec![]),
        ("/channels/libera/restart", vec![]),
        ("/channels/libera/routes", vec![("agent", "jeeves")]),
        ("/channels/libera/routes/1", vec![("agent", "jeeves")]),
        ("/channels/libera/routes/1/remove", vec![]),
        ("/channels/libera/routes/1/move", vec![("direction", "up")]),
        ("/channels/libera/routes/2", vec![("agent", "jeeves")]),
        (
            "/channels/libera/links/remove",
            vec![("identity", "irc:libera.chat:boss")],
        ),
    ];
    for (path, pairs) in &posts {
        assert_eq!(
            t.send_forged(&ann, path, pairs).await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        t.manager.owned_by(&ann.user).get("libera").await.unwrap(),
        before
    );
    assert_eq!(t.manager.owned_by(&ann.user).list().await.unwrap().len(), 1);
    assert_eq!(t.host.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn a_members_routes_name_a_global_agent_or_their_own_and_never_another_users() {
    let env = env().await;
    with_users(&env);
    let t = env.channels().await;
    let agents = env.manager().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for (id, owner) in [
        ("shared", None),
        ("ann-helper", Some("ann")),
        ("bob-helper", Some("bob")),
    ] {
        agents.create(&new_agent(id, owner, &[])).await.unwrap();
    }
    for who in [&ann, &bob] {
        t.send(who.clone(), Method::POST, "/channels", Some(MINE))
            .await;
        t.register(&env, who, "libera");
    }
    let key = InstanceName::owned(&ann.user, &InstanceName::new("libera").unwrap());
    let hers = || t.routes.of(&key);

    let (status, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera/routes", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("No routes"), "{html}");

    // The form offers the global agents and hers, not Bob's.
    let (status, html, _) = t
        .send(
            ann.clone(),
            Method::GET,
            "/channels/libera/routes/new",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("shared") && html.contains("ann-helper (yours)"),
        "{html}"
    );
    assert!(!html.contains("bob-helper"), "{html}");
    assert!(!html.contains(r#"name="channel""#), "{html}");

    let add = |pairs: &'static [(&'static str, &'static str)]| {
        t.send(
            ann.clone(),
            Method::POST,
            "/channels/libera/routes",
            Some(pairs),
        )
    };
    // Another user's agent is refused with the reason and the form again; nothing is stored.
    let (status, html, _) = add(&[("agent", "bob-helper")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("belongs to another user"), "{html}");
    assert!(hers().view().await.unwrap().is_empty());
    // A global agent for one conversation, then her own for the rest.
    let (status, _, location) = add(&[("agent", "shared"), ("conversation", "#a")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let first = hers().view().await.unwrap()[0].id;
    assert_eq!(
        location.as_deref(),
        Some(format!("/channels/libera/routes#route-{first}").as_str())
    );
    let (status, _, _) = add(&[("agent", "ann-helper")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let agents_in_order = async || {
        hers()
            .view()
            .await
            .unwrap()
            .into_iter()
            .map(|view| view.route.agent.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(agents_in_order().await, ["shared", "ann-helper"]);
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera/routes", None)
        .await;
    assert!(html.contains("/agents/ann-helper"), "{html}");
    assert!(html.contains("<code>#a</code>"), "{html}");

    // The routes are hers alone: not the admin's list, not Bob's channel of the same name.
    assert!(t.routes.view().await.unwrap().is_empty());
    let (_, html, _) = t
        .send(bob.clone(), Method::GET, "/channels/libera/routes", None)
        .await;
    assert!(html.contains("No routes"), "{html}");
    let second = hers().view().await.unwrap()[1].id;
    for path in [
        format!("/channels/libera/routes/{first}/remove"),
        format!("/channels/libera/routes/{first}/move"),
        format!("/channels/libera/routes/{first}"),
    ] {
        let (status, _, _) = t
            .send(
                bob.clone(),
                Method::POST,
                &path,
                Some(&[("agent", "shared"), ("direction", "up")]),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _, _) = t
        .send(
            bob.clone(),
            Method::GET,
            &format!("/channels/libera/routes/{first}/edit"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(agents_in_order().await, ["shared", "ann-helper"]);

    // She moves one, edits one, and removes one.
    let (status, _, _) = t
        .send(
            ann.clone(),
            Method::POST,
            &format!("/channels/libera/routes/{second}/move"),
            Some(&[("direction", "up")]),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the catch-all would hide the other route"
    );
    let (status, html, _) = t
        .send(
            ann.clone(),
            Method::GET,
            &format!("/channels/libera/routes/{first}/edit"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r##"value="#a""##), "{html}");
    let (status, _, _) = t
        .send(
            ann.clone(),
            Method::POST,
            &format!("/channels/libera/routes/{first}"),
            Some(&[("agent", "ann-helper"), ("conversation", "#b")]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(agents_in_order().await, ["ann-helper", "ann-helper"]);
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            &format!("/channels/libera/routes/{first}/remove"),
            Some(&[]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/channels/libera/routes"));
    assert_eq!(hers().view().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_owner_sees_how_to_link_their_channel_and_can_copy_what_it_shows() {
    let env = env().await;
    with_users(&env);
    let t = env.channels().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for who in [&ann, &bob] {
        t.send(who.clone(), Method::POST, "/channels", Some(MINE))
            .await;
    }
    let key = |who: &WebUser| InstanceName::owned(&who.user, &InstanceName::new("libera").unwrap());
    let set = |name: InstanceName, challenge| {
        t.statuses.0.lock().unwrap().insert(
            name,
            ChannelStatusRecord {
                status: ChannelStatus::NeedsAuth {
                    challenge,
                    expires_at: None,
                },
                at: Timestamp::now(),
            },
        );
    };

    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    assert!(!html.contains("Link this channel"), "{html}");

    set(
        key(&ann),
        doozers_types::AuthChallenge::PairCode {
            code: "ABCD-EFGH".to_owned(),
        },
    );
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    for expected in [
        "Link this channel",
        r#"id="pair-code" class="mono" readonly value="ABCD-EFGH""#,
        r#"data-copy-from="pair-code""#,
        r#"http-equiv="refresh""#,
        crate::http::assets::copy_script_path(),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    // It is hers: Bob's channel of the same name and the admin's don't show it.
    let (_, html, _) = t
        .send(bob.clone(), Method::GET, "/channels/libera", None)
        .await;
    assert!(!html.contains("ABCD-EFGH"), "{html}");

    set(
        key(&ann),
        doozers_types::AuthChallenge::Url {
            url: "https://example.com/login?code=1".to_owned(),
        },
    );
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    for expected in [
        r#"id="login-url" class="mono" readonly value="https://example.com/login?code=1""#,
        r#"data-copy-from="login-url""#,
        r#"href="https://example.com/login?code=1""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }

    set(
        key(&ann),
        doozers_types::AuthChallenge::QrCode {
            payload: "2@abc,def".to_owned(),
        },
    );
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    assert!(
        html.contains("<svg") && html.contains("Linked devices"),
        "{html}"
    );
}

/// Makes `user` in the store, as `Users` reads them.
async fn stored_user(env: &Env, user: &str) {
    env.store
        .user_create(
            doozers_store::NewUser {
                id: doozers_types::UserId::new(user).unwrap(),
                username: user.to_owned(),
                display_name: user.to_uppercase(),
                role: doozers_store::Role::Member,
                timezone: None,
                default_identity: None,
            },
            vec![],
            Timestamp::now(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn the_owner_sees_and_revokes_the_accounts_linked_through_their_channel() {
    let env = env().await;
    with_users(&env);
    stored_user(&env, "ann").await;
    stored_user(&env, "bob").await;
    let t = env.channels().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for who in [&ann, &bob] {
        t.send(who.clone(), Method::POST, "/channels", Some(MINE))
            .await;
        t.register(&env, who, "libera");
    }
    // Ann links two accounts through her channel; Bob links one through his.
    let now = Timestamp::now();
    for (who, sender) in [("ann", "boss"), ("ann", "pal"), ("bob", "boss")] {
        let user = doozers_types::UserId::new(who).unwrap();
        env.store
            .user_link_code_create(
                &user,
                "irc:libera.chat",
                "AAAA2222",
                [3; doozers_store::LINK_CODE_SALT_LEN],
                now,
                Timestamp::from_second(now.as_second() + 600).unwrap(),
            )
            .await
            .unwrap();
        let channel = format!("{who}:libera");
        env.store
            .user_link_code_redeem(
                "irc:libera.chat",
                sender,
                "AAAA2222",
                now,
                5,
                Some(&channel),
            )
            .await
            .unwrap();
    }

    // The page lists hers, with a button for each, and not his.
    let (status, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    for expected in [
        "Accounts linked through this channel",
        "<code>irc:libera.chat:boss</code>",
        "<code>irc:libera.chat:pal</code>",
        r#"action="/channels/libera/links/remove""#,
        r#"name="identity" value="irc:libera.chat:pal""#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    let remove = [("identity", "irc:libera.chat:pal")];

    // Another user and the admin's pages can't revoke it, and nothing is removed.
    let (status, _, _) = t
        .send(
            bob.clone(),
            Method::POST,
            "/channels/nope/links/remove",
            Some(&remove),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = t
        .send(
            owner(),
            Method::POST,
            "/admin/channels/libera/links/remove",
            Some(&remove),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = t
        .send(
            ann.clone(),
            Method::POST,
            "/admin/channels/libera/links/remove",
            Some(&remove),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(env.store.user_channel_identities().await.unwrap().len(), 3);
    // Bob's identically named channel is his own: posting Ann's identity there removes nothing
    // of hers.
    let (status, _, _) = t
        .send(
            bob.clone(),
            Method::POST,
            "/channels/libera/links/remove",
            Some(&remove),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(env.store.user_channel_identities().await.unwrap().len(), 3);

    // She revokes one.
    let (status, _, location) = t
        .send(
            ann.clone(),
            Method::POST,
            "/channels/libera/links/remove",
            Some(&remove),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/channels/libera"));
    let left: Vec<_> = env
        .store
        .user_channel_identities()
        .await
        .unwrap()
        .into_iter()
        .map(|link| (link.channel, link.identity))
        .collect();
    assert_eq!(
        left,
        [
            ("ann:libera".to_owned(), "irc:libera.chat:boss".to_owned()),
            ("bob:libera".to_owned(), "irc:libera.chat:boss".to_owned()),
        ]
    );
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    assert!(!html.contains("irc:libera.chat:pal"), "{html}");
}

#[tokio::test]
async fn an_admin_lists_members_channels_without_what_only_the_owner_sees() {
    let env = env().await;
    with_users(&env);
    let t = env.channels().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for who in [&ann, &bob] {
        t.send(who.clone(), Method::POST, "/channels", Some(MINE))
            .await;
    }
    t.add("irc", "global").await;
    // Ann's channel needs linking, and shows the owner a pair code and its server.
    t.statuses.0.lock().unwrap().insert(
        InstanceName::owned(&ann.user, &InstanceName::new("libera").unwrap()),
        ChannelStatusRecord {
            status: ChannelStatus::NeedsAuth {
                challenge: doozers_types::AuthChallenge::PairCode {
                    code: "ABCD-EFGH".to_owned(),
                },
                expires_at: None,
            },
            at: Timestamp::now(),
        },
    );
    let (_, html, _) = t
        .send(ann.clone(), Method::GET, "/channels/libera", None)
        .await;
    assert!(html.contains("ABCD-EFGH"), "{html}");

    let (status, html) = t.get("/admin/channels").await;
    assert_eq!(status, StatusCode::OK);
    let (global, users) = html.split_once("Users' channels").expect(&html);
    assert!(global.contains(r#"id="channel-global""#), "{html}");
    assert!(!global.contains(r#"id="channel-libera""#), "{html}");
    for expected in [
        "Ann Example (ann)",
        r#"id="user-instance-ann-libera""#,
        r#"id="user-instance-bob-libera""#,
        "/admin/channels/users/ann/libera/disable",
        "/admin/channels/users/bob/libera/remove",
    ] {
        assert!(users.contains(expected), "{expected}\n{html}");
    }
    // Not a pairing challenge, a secret, or the server the owner connects to.
    for page in ["/admin/channels", "/admin/channels/users/ann/libera/remove"] {
        let (_, html) = t.get(page).await;
        for hidden in [
            "ABCD-EFGH",
            "tok-secret",
            "irc.libera.chat",
            "Link this channel",
        ] {
            assert!(!html.contains(hidden), "{hidden} on {page}\n{html}");
        }
    }
    // The owner's own pages are still the only ones with it, and the admin has no detail page of
    // a member's channel: that address is the global channel of the name, which doesn't exist.
    let (status, _, _) = t
        .send(owner(), Method::GET, "/admin/channels/libera", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, html, _) = t.send(ann.clone(), Method::GET, "/channels", None).await;
    assert!(!html.contains("Users' channels"), "{html}");
}

#[tokio::test]
async fn an_admin_disables_enables_and_deletes_a_members_channel_as_the_owner_would() {
    let env = env().await;
    with_users(&env);
    let t = env.channels().await;
    let (ann, bob) = (member("ann"), member("bob"));
    for who in [&ann, &bob] {
        t.send(who.clone(), Method::POST, "/channels", Some(MINE))
            .await;
    }
    let view = t.manager.owned_by(&ann.user).get("libera").await.unwrap();
    t.host.clear_calls();

    // Only an admin, with the token.
    for (method, action) in [
        (Method::GET, "remove"),
        (Method::POST, "disable"),
        (Method::POST, "enable"),
        (Method::POST, "remove"),
    ] {
        let path = format!("/admin/channels/users/ann/libera/{action}");
        for who in [ann.clone(), bob.clone()] {
            let pairs: Option<&[(&str, &str)]> = (method == Method::POST).then_some(&[]);
            let (status, _, _) = t.send(who, method.clone(), &path, pairs).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
        if method == Method::POST {
            let status = t.send_forged(&owner(), &path, &[]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
    }
    assert_eq!(t.host.calls(), Vec::<String>::new());

    // Disabled: the host stops it and is told why, and Ann's page says an admin did it. Her
    // restart doesn't start it.
    let (status, _, location) = t
        .post("/admin/channels/users/ann/libera/disable", &[])
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels#user-instances"));
    assert!(t.host.calls().contains(&"disabled:ann/libera".to_owned()));
    for path in ["/channels", "/channels/libera"] {
        let (_, html, _) = t.send(ann.clone(), Method::GET, path, None).await;
        assert!(
            html.contains(crate::instances::ADMIN_DISABLED),
            "{path}\n{html}"
        );
    }
    t.host.clear_calls();
    let (status, _, _) = t
        .send(
            ann.clone(),
            Method::POST,
            "/channels/libera/restart",
            Some(&[]),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(t.host.calls(), ["retry:irc", "disabled:ann/libera"]);
    assert!(
        !t.manager
            .owned_by(&bob.user)
            .get("libera")
            .await
            .unwrap()
            .admin_disabled
    );
    let (_, html) = t.get("/admin/channels").await;
    assert!(
        html.contains("/admin/channels/users/ann/libera/enable"),
        "{html}"
    );

    // Enabled: it starts.
    t.host.clear_calls();
    let (status, _, _) = t.post("/admin/channels/users/ann/libera/enable", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(
        t.host.calls().contains(&"start:ann/libera".to_owned()),
        "{:?}",
        t.host.calls()
    );
    assert_eq!(
        t.manager
            .owned_by(&ann.user)
            .get("libera")
            .await
            .unwrap()
            .status,
        InstanceStatus::Running
    );

    // Deleted after a question: stopped and gone, with its secret.
    let (status, html) = t.get("/admin/channels/users/ann/libera/remove").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("Delete Ann Example (ann)'s libera?"),
        "{html}"
    );
    assert!(t.manager.owned_by(&ann.user).get("libera").await.is_ok());
    t.host.clear_calls();
    let (status, _, location) = t.post("/admin/channels/users/ann/libera/remove", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/admin/channels#user-instances"));
    assert!(
        t.host.calls().contains(&"stop:ann/libera".to_owned()),
        "{:?}",
        t.host.calls()
    );
    assert!(
        t.manager
            .owned_by(&ann.user)
            .list()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(user_secret(&env, "ann", view.id, "token").await, None);
    assert_eq!(t.manager.list_user_instances().await.unwrap().len(), 1);

    let (status, _, _) = t
        .post("/admin/channels/users/ann/libera/disable", &[])
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The web channel is global: it is never found through an owner.
    let (status, _, _) = t.post("/admin/channels/users/ann/web/disable", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

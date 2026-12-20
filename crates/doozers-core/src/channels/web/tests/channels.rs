//! Router-level tests of the Channels pages over the test configuration, a real
//! [`InstanceManager`] over a recording host (`instances::fake`), and the secret store of the test
//! root. The host has the plugins `irc` and `discord`, which declare a server and a secret token
//! and get the `core.*` settings, and the built-in `web`, whose one channel is locked.
use crate::instances::InstanceView;
use doozers_types::InstanceField;

use super::agents::guest;
use super::*;
use crate::channels::core_fields;
use crate::instances::fake::FakeHost;
use crate::instances::{InstanceManager, InstanceManagerOptions, InstanceStatus, Settings};
use crate::secrets::SecretPath;

type Manager = InstanceManager<FakeHost>;

const XSS: &str = "<script>alert(1)</script>";

fn encode(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// The channel pages over this environment's store and secret store.
struct Channels {
    app: WebApp,
    manager: Arc<Manager>,
    host: Arc<FakeHost>,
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
        }
    }
}

impl Channels {
    fn router(&self, user: Option<WebUser>) -> axum::Router {
        let app = self
            .app
            .install_channels(RouterBuilder::new(), self.manager.clone())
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

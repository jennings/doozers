//! Router-level tests of the admin pages over a fake admin service.

use std::sync::Mutex;

use doozers_proto::admin::v1 as pb;
use doozers_proto::admin::v1::admin_service_server::AdminService as AdminRpc;
use doozers_proto::channel::v1::channel_status::State;
use doozers_proto::channel::v1::needs_auth::Challenge;
use doozers_proto::channel::v1::{ChannelStatus as PbStatus, Connected, NeedsAuth};
use doozers_store::{NewIdentity, NewUser, Role as UserRole, UserState, Verification};
use tonic::{Request, Response as RpcResponse, Status};

use super::*;
use crate::users::{UserError, Users};

/// The admin service's answers, from a state the test sets. `RestartPlugin` records the kind and
/// instance as `<kind>/<instance>` (`NOT_FOUND` for one `Status` doesn't list, and
/// `INVALID_ARGUMENT` for no kind).
#[derive(Default)]
pub(super) struct FakeAdmin {
    pub(super) status: Mutex<pb::StatusResponse>,
    pub(super) restarted: Mutex<Vec<String>>,
}

impl FakeAdmin {
    fn set_channel_status(&self, instance: &str, state: State) {
        let mut status = self.status.lock().unwrap();
        let channel = status
            .channels
            .iter_mut()
            .find(|c| c.instance == instance)
            .unwrap();
        channel.status = Some(PbStatus { state: Some(state) });
    }

    pub(super) fn restarted(&self) -> Vec<String> {
        self.restarted.lock().unwrap().clone()
    }
}

#[tonic::async_trait]
impl AdminRpc for FakeAdmin {
    async fn status(
        &self,
        _: Request<pb::StatusRequest>,
    ) -> Result<RpcResponse<pb::StatusResponse>, Status> {
        Ok(RpcResponse::new(self.status.lock().unwrap().clone()))
    }

    async fn list_plugins(
        &self,
        _: Request<pb::ListPluginsRequest>,
    ) -> Result<RpcResponse<pb::ListPluginsResponse>, Status> {
        let plugins = self.status.lock().unwrap().plugins.clone();
        Ok(RpcResponse::new(pb::ListPluginsResponse { plugins }))
    }

    async fn restart_plugin(
        &self,
        request: Request<pb::RestartPluginRequest>,
    ) -> Result<RpcResponse<pb::RestartPluginResponse>, Status> {
        let request = request.into_inner();
        let kind = match request.kind() {
            pb::InstanceKind::Unspecified => {
                return Err(Status::invalid_argument("kind: name the kind"));
            }
            pb::InstanceKind::Provider => "provider",
            pb::InstanceKind::Channel => "channel",
            pb::InstanceKind::Toolset => "toolset",
            pb::InstanceKind::Environment => "environment",
        };
        let wanted = request.kind();
        let instance = request.instance;
        let listed = self
            .status
            .lock()
            .unwrap()
            .plugins
            .iter()
            .any(|p| p.kind() == wanted && p.instance == instance);
        if !listed {
            return Err(Status::not_found(format!(
                "there is no plugin instance `{instance}`"
            )));
        }
        self.restarted
            .lock()
            .unwrap()
            .push(format!("{kind}/{instance}"));
        Ok(RpcResponse::new(pb::RestartPluginResponse {}))
    }

    async fn list_sessions(
        &self,
        _: Request<pb::ListSessionsRequest>,
    ) -> Result<RpcResponse<pb::ListSessionsResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn reset_session(
        &self,
        _: Request<pb::ResetSessionRequest>,
    ) -> Result<RpcResponse<pb::ResetSessionResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn create_login_link(
        &self,
        _: Request<pb::CreateLoginLinkRequest>,
    ) -> Result<RpcResponse<pb::CreateLoginLinkResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn usage_report(
        &self,
        _: Request<pb::UsageReportRequest>,
    ) -> Result<RpcResponse<pb::UsageReportResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn backup(
        &self,
        _: Request<pb::BackupRequest>,
    ) -> Result<RpcResponse<pb::BackupResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn list_toolsets(
        &self,
        _: Request<pb::ListToolsetsRequest>,
    ) -> Result<RpcResponse<pb::ListToolsetsResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn get_toolset(
        &self,
        _: Request<pb::GetToolsetRequest>,
    ) -> Result<RpcResponse<pb::GetToolsetResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn set_toolset(
        &self,
        _: Request<pb::SetToolsetRequest>,
    ) -> Result<RpcResponse<pb::SetToolsetResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn remove_toolset(
        &self,
        _: Request<pb::RemoveToolsetRequest>,
    ) -> Result<RpcResponse<pb::RemoveToolsetResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }

    async fn rename_toolset(
        &self,
        _: Request<pb::RenameToolsetRequest>,
    ) -> Result<RpcResponse<pb::RenameToolsetResponse>, Status> {
        Err(Status::unimplemented("not in this fake"))
    }
}

const XSS: &str = "<script>alert(1)</script>";

fn at(seconds: i64) -> Option<prost_types::Timestamp> {
    Some(prost_types::Timestamp { seconds, nanos: 0 })
}

/// A daemon with the web channel, an IRC plugin channel in error (with markup in its messages),
/// a WhatsApp plugin channel, and an MCP toolset supervision doesn't report.
fn state() -> pb::StatusResponse {
    let channel =
        |instance: &str, component: &str, runtime: pb::ChannelRuntime, state| pb::ChannelInstance {
            instance: instance.into(),
            component: component.into(),
            runtime: runtime.into(),
            status: Some(PbStatus { state: Some(state) }),
            status_at: at(1_792_540_800),
        };
    pb::StatusResponse {
        version: "1.2.3".into(),
        started_at: at(1_792_540_000),
        config_error: None,
        sandbox_host: Some(pb::SandboxHost {
            available: true,
            description: "Seatbelt (sandbox-exec)".into(),
            landlock_abi: None,
        }),
        channels: vec![
            channel(
                "libera",
                "irc",
                pb::ChannelRuntime::Plugin,
                State::Error(format!("nick in use {XSS}")),
            ),
            channel(
                "web",
                "web",
                pb::ChannelRuntime::BuiltIn,
                State::Connected(Connected {}),
            ),
            channel(
                "whatsapp",
                "whatsapp",
                pb::ChannelRuntime::Plugin,
                State::Connected(Connected {}),
            ),
        ],
        plugins: vec![
            pb::PluginInstance {
                instance: "libera".into(),
                kind: pb::InstanceKind::Channel.into(),
                component: "irc".into(),
                location: "/opt/doozers/plugins/doozers-channel-irc".into(),
                state: pb::PluginState::Backoff.into(),
                retry_at: at(1_792_540_860),
                restarts: 3,
                last_error: Some(format!("connection refused {XSS}")),
                version: Some(format!("0.1.0 {XSS}")),
                channel_status: Some(PbStatus {
                    state: Some(State::Error(format!("nick in use {XSS}"))),
                }),
                sandbox: Some(pb::SandboxStatus {
                    enabled: true,
                    landlock_abi: None,
                    missing: vec![],
                }),
                ..pb::PluginInstance::default()
            },
            pb::PluginInstance {
                instance: "files".into(),
                kind: pb::InstanceKind::Toolset.into(),
                location: "/usr/local/bin/mcp-files".into(),
                state: pb::PluginState::Running.into(),
                started_at: at(1_792_540_900),
                restarts: 1,
                version: Some("2.1.0".into()),
                tool_count: Some(4),
                sandbox: Some(pb::SandboxStatus {
                    enabled: true,
                    landlock_abi: None,
                    missing: vec![],
                }),
                ..pb::PluginInstance::default()
            },
            pb::PluginInstance {
                instance: "broken".into(),
                kind: pb::InstanceKind::Toolset.into(),
                location: "https://mcp.example.com/broken".into(),
                state: pb::PluginState::Failed.into(),
                last_error: Some(format!("HTTP 401 {XSS}")),
                tool_count: Some(0),
                ..pb::PluginInstance::default()
            },
            pb::PluginInstance {
                instance: "search".into(),
                kind: pb::InstanceKind::Toolset.into(),
                location: "https://mcp.example.com/".into(),
                ..pb::PluginInstance::default()
            },
        ],
    }
}

fn guest() -> WebUser {
    WebUser {
        user: UserId::new("guest").unwrap(),
        role: doozers_store::Role::Member,
        sender: NativeId::new("guest").unwrap(),
        csrf: CSRF.into(),
        display_name: "Test user".into(),
        login: auth::Login::Test,
    }
}

impl Env {
    /// The whole application with the admin pages over `admin`, as `user`.
    fn admin_router(&self, admin: &Arc<FakeAdmin>, user: Option<WebUser>) -> axum::Router {
        let app = self
            .app
            .install_admin(
                self.app.install(RouterBuilder::new()),
                admin.clone(),
                self.plugins.clone(),
            )
            .build();
        match user {
            Some(user) => app.layer(Extension(user)),
            None => app,
        }
    }

    async fn admin_page(&self, admin: &Arc<FakeAdmin>, path: &str) -> (StatusCode, String) {
        let response = call(
            self.admin_router(admin, Some(owner())),
            Method::GET,
            path,
            &[],
            None,
        )
        .await;
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let status = response.status();
        (status, body_text(response).await)
    }
}

#[tokio::test]
async fn only_an_admin_gets_the_admin_pages() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let cases = [
        (Method::GET, "/admin"),
        (Method::GET, "/admin/plugins"),
        (Method::POST, "/admin/plugins/channel/libera/restart"),
        (Method::GET, "/admin/plugins/channel/mail/credentials"),
        (Method::POST, "/admin/plugins/channel/mail/credentials"),
    ];
    for (method, path) in cases {
        for (user, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(guest()), StatusCode::FORBIDDEN),
        ] {
            let response = call(
                env.admin_router(&admin, user),
                method.clone(),
                path,
                &[("x-csrf-token", CSRF)],
                Some(&format!("csrf={CSRF}")),
            )
            .await;
            assert_eq!(response.status(), expected, "{method} {path}");
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
            let html = body_text(response).await;
            assert!(!html.contains("libera"), "{html}");
        }
    }
    assert!(admin.restarted().is_empty());
}

/// Opens the stored users of `env`, which imports the owner of the test configuration (an admin)
/// the first time. The channel's user list follows them.
pub(super) async fn open_users(env: &Env) -> Users {
    Users::open(
        env.store.clone(),
        env.channel.users().clone(),
        &env.registry.config(),
        &env._dir.path().join("doozers.toml"),
    )
    .await
    .unwrap()
}

/// The stored users of `env` ([`open_users`]), and a second admin `root` and a member `mia`, each
/// with the `web:<id>` identity a login signs in as.
pub(super) async fn stored_users(env: &Env) -> Arc<Users> {
    let users = open_users(env).await;
    for (id, role) in [("root", UserRole::Admin), ("mia", UserRole::Member)] {
        let new = NewUser {
            id: UserId::new(id).unwrap(),
            username: id.to_owned(),
            display_name: id.to_uppercase(),
            role,
            timezone: None,
            default_identity: Some(format!("web:{id}")),
        };
        let web = NewIdentity {
            namespace: "web".to_owned(),
            native_id: id.to_owned(),
            verification: Verification::Admin,
        };
        users
            .create(new, vec![web], Timestamp::now())
            .await
            .unwrap();
    }
    Arc::new(users)
}

/// Logs `user` in with a recovery link on the main listener; the session token.
pub(super) async fn session_of(env: &Env, user: &str) -> String {
    let token = invite_token(env, &UserId::new(user).unwrap(), InviteKind::Recovery).await;
    let response = redeem(env.main_app(), &token, &[]).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{user}");
    cookie_token(set_cookie(&response))
}

impl Env {
    /// `method path` with the session `token`, a CSRF token for a post, and no injected user: the
    /// request is authenticated as a browser's is, so the user's role is read from the stored
    /// users.
    async fn as_session(
        &self,
        admin: &Arc<FakeAdmin>,
        token: &str,
        method: Method,
        path: &str,
    ) -> StatusCode {
        let csrf = auth::cookie_csrf(token);
        let cookie = session(token);
        let form = format!("csrf={csrf}");
        let response = call(
            self.admin_router(admin, None),
            method.clone(),
            path,
            &[("cookie", &cookie), ("x-csrf-token", &csrf)],
            (method == Method::POST).then_some(form.as_str()),
        )
        .await;
        response.status()
    }
}

#[tokio::test]
async fn the_admin_role_decides_who_gets_the_admin_pages() {
    let env = env().await;
    let users = stored_users(&env).await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let owner_session = session_of(&env, "owner").await;
    let root = session_of(&env, "root").await;
    let mia = session_of(&env, "mia").await;
    let cases = [
        (Method::GET, "/admin"),
        (Method::GET, "/admin/plugins"),
        (Method::POST, "/admin/plugins/channel/libera/restart"),
    ];
    let try_all = async |token: &str| {
        let mut statuses = Vec::new();
        for (method, path) in &cases {
            statuses.push(env.as_session(&admin, token, method.clone(), path).await);
        }
        statuses
    };
    let allowed = [StatusCode::OK, StatusCode::OK, StatusCode::SEE_OTHER];
    let refused = [StatusCode::FORBIDDEN; 3];

    // The imported owner and a second admin can do the same, and a member can do none of it.
    assert_eq!(try_all(&owner_session).await, allowed);
    assert_eq!(try_all(&root).await, allowed);
    assert_eq!(admin.restarted().len(), 2);
    assert_eq!(try_all(&mia).await, refused);
    assert_eq!(admin.restarted().len(), 2, "the member restarted nothing");

    // A change of role applies to the next request on the same session.
    let now = Timestamp::now();
    users
        .set_role(&UserId::new("root").unwrap(), UserRole::Member, now)
        .await
        .unwrap();
    users
        .set_role(&UserId::new("mia").unwrap(), UserRole::Admin, now)
        .await
        .unwrap();
    assert_eq!(try_all(&root).await, refused);
    assert_eq!(try_all(&mia).await, allowed);

    // A disabled admin is signed out. The last active admin can't be demoted, so the pages stay
    // reachable.
    users
        .set_state(&UserId::new("mia").unwrap(), UserState::Disabled, now)
        .await
        .unwrap();
    assert_eq!(try_all(&mia).await, [StatusCode::UNAUTHORIZED; 3]);
    let err = users
        .set_role(&UserId::new("owner").unwrap(), UserRole::Member, now)
        .await
        .unwrap_err();
    assert!(matches!(err, UserError::LastAdmin), "{err}");
    assert_eq!(try_all(&owner_session).await, allowed);
}

#[tokio::test]
async fn the_status_page_shows_the_admin_state_with_plugin_strings_escaped() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let (status, html) = env.admin_page(&admin, "/admin").await;
    let html = without_now(&html);
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "doozers 1.2.3",
        "Seatbelt (sandbox-exec)",
        r#"<section class="card" id="channel-libera">"#,
        "irc, plugin",
        "web, built in",
        r#"<span class="pill pill-bad">Error</span>"#,
        r#"<p class="warn-text">nick in use &#60;script&#62;alert(1)&#60;/script&#62;</p>"#,
        "updated <time datetime=\"2026-10-21T00:00:00Z\" title=\"2026-10-21 00:00:00 UTC\" \
         data-absolute=\"21 Oct 26 12:00 am\">21 Oct 26 12:00 am</time>",
        r##"<a href="/admin/plugins#plugin-channel-libera">libera</a>"##,
        r#"<td data-label="State" class="m-aside"><span class="pill pill-bad">down</span></td>"#,
        r#"<td data-label="State" class="m-aside"><span class="pill pill-unknown">unknown</span></td>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains(XSS), "{html}");
    // Nothing needs linking, so the page doesn't reload itself.
    assert!(!html.contains("http-equiv=\"refresh\""), "{html}");
    assert!(!html.contains(r#"<svg class="qr""#), "{html}");
}

#[tokio::test]
async fn a_channel_that_needs_linking_shows_its_qr_code_until_it_connects() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let payload = "2@QRPAYLOADref,noisekey,identitykey,advsecret";
    admin.set_channel_status(
        "whatsapp",
        State::NeedsAuth(NeedsAuth {
            challenge: Some(Challenge::QrCode(payload.into())),
            expires_at: at(1_792_540_820),
        }),
    );
    let (status, html) = env.admin_page(&admin, "/admin").await;
    assert_eq!(status, StatusCode::OK);
    let refresh = format!(r#"<meta http-equiv="refresh" content="{ADMIN_REFRESH_SECS}">"#);
    assert!(html.contains(&refresh), "{html}");
    let section = html.split(r#"id="channel-whatsapp""#).nth(1).unwrap();
    assert!(section.contains("Needs linking"), "{section}");
    assert!(section.contains(r#"<svg class="qr""#), "{section}");
    assert!(
        section.contains(r#"aria-label="Show QR code for whatsapp">Show QR code</summary>"#),
        "{section}"
    );
    assert!(
        section.contains(r#"title="2026-10-21 00:00:20 UTC""#),
        "{section}"
    );
    // The payload is drawn, never printed.
    assert!(!html.contains("QRPAYLOAD"), "{html}");
    assert_eq!(html.matches(r#"<svg class="qr""#).count(), 1);

    // The plugin replaced its code: the next load shows the new one.
    admin.set_channel_status(
        "whatsapp",
        State::NeedsAuth(NeedsAuth {
            challenge: Some(Challenge::QrCode("2@another,code".into())),
            expires_at: None,
        }),
    );
    let (_, next) = env.admin_page(&admin, "/admin").await;
    let svg = |page: &str| {
        let start = page.find(r#"<svg class="qr""#).unwrap();
        let end = start + page[start..].find("</svg>").unwrap();
        page[start..end].to_owned()
    };
    assert_ne!(svg(&html), svg(&next));

    // A pair code and a login URL are shown as text; only an http(s) URL is a link.
    admin.set_channel_status(
        "whatsapp",
        State::NeedsAuth(NeedsAuth {
            challenge: Some(Challenge::PairCode(format!("ABCD-1234{XSS}"))),
            expires_at: None,
        }),
    );
    let (_, html) = env.admin_page(&admin, "/admin").await;
    for expected in [
        r#"id="pair-code-whatsapp" class="mono" readonly value="ABCD-1234&#60;script&#62;"#,
        r#"data-copy-from="pair-code-whatsapp""#,
        crate::http::assets::copy_script_path(),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains(XSS), "{html}");
    admin.set_channel_status(
        "whatsapp",
        State::NeedsAuth(NeedsAuth {
            challenge: Some(Challenge::Url("javascript:alert(1)".into())),
            expires_at: None,
        }),
    );
    let (_, html) = env.admin_page(&admin, "/admin").await;
    assert!(
        html.contains(
            r#"id="login-url-whatsapp" class="mono" readonly value="javascript:alert(1)""#
        ) && html.contains(r#"data-copy-from="login-url-whatsapp""#),
        "{html}"
    );
    assert!(!html.contains("href=\"javascript:"), "{html}");

    // Once linked, no code and no reload.
    admin.set_channel_status("whatsapp", State::Connected(Connected {}));
    let (_, html) = env.admin_page(&admin, "/admin").await;
    assert!(!html.contains(r#"<svg class="qr""#), "{html}");
    assert!(!html.contains("http-equiv=\"refresh\""), "{html}");
}

#[tokio::test]
async fn the_plugins_page_shows_each_plugin_and_restart_buttons_for_supervised_ones() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let (status, html) = env.admin_page(&admin, "/admin/plugins").await;
    let html = without_now(&html);
    assert_eq!(status, StatusCode::OK);
    let (libera, search) = html.split_once(r#"id="plugin-toolset-search""#).unwrap();
    for expected in [
        r#"id="plugin-channel-libera""#,
        r#"<span class="pill pill-bad">down</span> <span class="muted">(retrying <time datetime="2026-10-21T00:01:00Z" title="2026-10-21 00:01:00 UTC" data-absolute="21 Oct 26 12:01 am">21 Oct 26 12:01 am</time>; 3 restarts)</span>"#,
        "connection refused &#60;script&#62;",
        "0.1.0 &#60;script&#62;",
        "/opt/doozers/plugins/doozers-channel-irc",
        "<dd>error: nick in use",
        r#"<form method="post" action="/admin/plugins/channel/libera/restart">"#,
        &format!(r#"<input type="hidden" name="csrf" value="{CSRF}">"#),
        r#"aria-label="Restart channel libera">Restart</button>"#,
    ] {
        assert!(libera.contains(expected), "{expected}\n{libera}");
    }
    assert!(search.contains("MCP server"), "{search}");
    assert!(search.contains("none (remote)"), "{search}");
    assert!(!search.contains("<form"), "{search}");
    assert!(!html.contains(XSS), "{html}");
}

#[tokio::test]
async fn the_plugins_page_lists_the_built_ins_and_the_plugins_of_doozers_toml() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let (status, html) = env.admin_page(&admin, "/admin/plugins").await;
    let html = without_now(&html);
    assert_eq!(status, StatusCode::OK);
    let row = |kind: &str, name: &str| {
        let (_, rest) = html
            .split_once(&format!(r#"<tr id="def-{kind}-{name}">"#))
            .unwrap_or_else(|| panic!("no row for {kind} {name}\n{html}"));
        rest.split_once("</tr>").unwrap().0.to_owned()
    };
    // The built-ins are listed with no table, the same for a build's providers and the web channel
    // and for the MCP server plugin.
    for (kind, name) in [
        ("provider", "anthropic"),
        ("provider", "openai"),
        ("toolset", "mcp"),
    ] {
        let row = row(kind, name);
        assert!(row.contains("built in"), "{row}");
        assert!(
            row.contains(r#"<span class="pill pill-ok">built in</span>"#),
            "{row}"
        );
    }
    // A table that reuses a built-in under another name is defined in doozers.toml.
    let fake = row("provider", "fake");
    assert!(fake.contains("openai"), "{fake}");
    assert!(fake.contains("doozers.toml"), "{fake}");
    // A stdio server shows its command and what supervision reports for the instance of its name.
    let files = row("toolset", "files");
    assert!(files.contains("MCP server"), "{files}");
    assert!(files.contains("<code>/x</code>"), "{files}");
    assert!(
        files.contains(r#"<span class="pill pill-ok">running</span>"#),
        "{files}"
    );
    // Stored toolsets are instances, not plugins: only the instances section has them.
    assert!(!html.contains(r#"id="def-toolset-search""#), "{html}");
    assert!(html.contains(r#"id="plugin-toolset-search""#), "{html}");
}

#[tokio::test]
async fn the_plugins_page_shows_a_toolsets_state_and_a_restart_form() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    let (status, html) = env.admin_page(&admin, "/admin/plugins").await;
    let html = without_now(&html);
    assert_eq!(status, StatusCode::OK);
    let (_, rest) = html.split_once(r#"id="plugin-toolset-files""#).unwrap();
    let (files, rest) = rest.split_once(r#"id="plugin-toolset-broken""#).unwrap();
    let (broken, _) = rest.split_once(r#"id="plugin-toolset-search""#).unwrap();

    // A running toolset: state with its restarts, the binary found, the version, the tools it
    // offers, and no pid (stdio servers run under the sandbox trampoline).
    for expected in [
        "MCP server",
        r#"<span class="pill pill-ok">running</span> <span class="muted">(started <time datetime="2026-10-21T00:01:40Z" title="2026-10-21 00:01:40 UTC" data-absolute="21 Oct 26 12:01 am">21 Oct 26 12:01 am</time>; 1 restart)</span>"#,
        "/usr/local/bin/mcp-files",
        "<dd>2.1.0</dd>",
        "<dt>Tools</dt>",
        "<dd>4</dd>",
        r#"<form method="post" action="/admin/plugins/toolset/files/restart">"#,
        &format!(r#"<input type="hidden" name="csrf" value="{CSRF}">"#),
        r#"aria-label="Restart MCP server files">Restart</button>"#,
    ] {
        assert!(files.contains(expected), "{expected}\n{files}");
    }
    assert!(!files.contains("pid"), "{files}");

    // A failed one: why, that only a restart retries it, and the same restart form.
    for expected in [
        "(not retried until it",
        "HTTP 401 &#60;script&#62;",
        r#"<form method="post" action="/admin/plugins/toolset/broken/restart">"#,
        r#"aria-label="Restart MCP server broken">Restart</button>"#,
    ] {
        assert!(broken.contains(expected), "{expected}\n{broken}");
    }
    assert!(!broken.contains("binary changes"), "{broken}");
    assert!(!html.contains(XSS), "{html}");

    // The status page's summary has the state word and the tool count.
    let (_, html) = env.admin_page(&admin, "/admin").await;
    for expected in [
        r##"<a href="/admin/plugins#plugin-toolset-files">files</a>"##,
        r#"<span class="pill pill-ok">running</span></td><td data-label="Tools" class="secondary m-meta m-label">4</td>"#,
        r#"<span class="pill pill-bad">failed</span></td><td data-label="Tools" class="secondary m-meta m-label">0</td>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
}

#[tokio::test]
async fn restarting_a_plugin_needs_the_csrf_token() {
    let env = env().await;
    let admin = Arc::new(FakeAdmin {
        status: Mutex::new(state()),
        ..FakeAdmin::default()
    });
    // Every answer, refusals and redirects included, is `no-store`.
    let restart = async |path: &str, headers: &[(&str, &str)], form: &str| {
        let response = call(
            env.admin_router(&admin, Some(owner())),
            Method::POST,
            path,
            headers,
            Some(form),
        )
        .await;
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        response
    };
    let libera = "/admin/plugins/channel/libera/restart";
    for (headers, form) in [
        (&[][..], ""),
        (&[][..], "csrf=wrong"),
        (&[("x-csrf-token", "wrong")][..], ""),
    ] {
        let response = restart(libera, headers, form).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{headers:?} {form}"
        );
    }
    assert!(admin.restarted().is_empty());

    let form = format!("csrf={CSRF}");
    let response = restart(libera, &[], &form).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/admin/plugins");
    let response = restart(libera, &[("x-csrf-token", CSRF)], "").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(admin.restarted(), ["channel/libera", "channel/libera"]);

    // The service's refusal is shown (escaped).
    let response = restart("/admin/plugins/channel/%3Cb%3Enope/restart", &[], &form).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let html = body_text(response).await;
    assert!(
        html.contains("there is no plugin instance `&#60;b&#62;nope`"),
        "{html}"
    );
    assert_eq!(admin.restarted(), ["channel/libera", "channel/libera"]);

    // A toolset's Restart goes to the same RPC, with its own kind.
    let response = restart("/admin/plugins/toolset/files/restart", &[], &form).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/admin/plugins");
    assert_eq!(
        admin.restarted(),
        ["channel/libera", "channel/libera", "toolset/files"]
    );

    // The kind is part of the route: `libera` is not a toolset, and there is no kind `plugin`.
    let response = restart("/admin/plugins/toolset/libera/restart", &[], &form).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = restart("/admin/plugins/plugin/libera/restart", &[], &form).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let html = body_text(response).await;
    assert!(
        html.contains("there is no kind of plugin called `plugin`"),
        "{html}"
    );
    assert_eq!(admin.restarted().len(), 3);
    // The old route, without a kind, is gone.
    let response = call(
        env.admin_router(&admin, Some(owner())),
        Method::POST,
        "/admin/plugins/libera/restart",
        &[],
        Some(&form),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(admin.restarted().len(), 3);
}

/// A remote channel `mail` and the credentials of it.
const MAIL: &str = "[channel.mail]\ncomponent = \"email\"\n\
                    address = \"https://mail.example.com:7443\"\n";

/// Remembers the plugins it is asked to restart, as the plugin host does for a credential change.
#[derive(Default)]
struct Reconnects(Mutex<Vec<String>>);

impl crate::admin::PluginControl for Reconnects {
    fn plugins(&self) -> Vec<crate::admin::PluginRuntime> {
        Vec::new()
    }

    fn restart(&self, kind: crate::config::Kind, instance: &str) -> bool {
        self.0.lock().unwrap().push(format!("{kind}/{instance}"));
        true
    }
}

impl Env {
    /// Posts `form` (with the CSRF token) to the credentials form of `mail` as the owner.
    async fn post_credentials(&self, admin: &Arc<FakeAdmin>, form: &str) -> Response {
        let response = call(
            self.admin_router(admin, Some(owner())),
            Method::POST,
            "/admin/plugins/channel/mail/credentials",
            &[("x-csrf-token", CSRF)],
            Some(&format!("csrf={CSRF}&{form}")),
        )
        .await;
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        response
    }
}

#[tokio::test]
async fn a_remote_plugin_without_credentials_says_it_needs_them() {
    let env = env_with_toml(WebConfig::default(), &["web:owner"], MAIL).await;
    let admin = Arc::new(FakeAdmin::default());
    let (status, html) = env.admin_page(&admin, "/admin/plugins").await;
    let html = without_now(&html);
    assert_eq!(status, StatusCode::OK);
    let (_, mail) = html.split_once(r#"<tr id="def-channel-mail">"#).unwrap();
    let mail = mail.split_once("</tr>").unwrap().0;
    for expected in [
        "email",
        "<code>https://mail.example.com:7443/</code>",
        "not set",
        r#"<a href="/admin/plugins/channel/mail/credentials""#,
        r#"<span class="pill pill-warn">needs connection credentials</span>"#,
    ] {
        assert!(mail.contains(expected), "{expected}\n{mail}");
    }
    // Only a remote plugin has credentials.
    let (_, web) = html.split_once(r#"<tr id="def-channel-web">"#).unwrap();
    assert!(!web.split_once("</tr>").unwrap().0.contains("/credentials"));

    // The form starts at a bearer token and says nothing is stored.
    let (status, html) = env
        .admin_page(&admin, "/admin/plugins/channel/mail/credentials")
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "Connection credentials of mail",
        "Doozers doesn't connect to this plugin until you save its credentials.",
        r#"<option value="bearer" selected>"#,
        r#"<input type="password" id="bearer_token" name="bearer_token" autocomplete="off" >"#,
        r#"action="/admin/plugins/channel/mail/credentials""#,
        &format!(r#"<input type="hidden" name="csrf" value="{CSRF}">"#),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(!html.contains("stored; leave blank"), "{html}");
}

/// A remote provider plugin `far`.
const FAR: &str = "[provider.far]\ncomponent = \"echo\"\n\
                   address = \"https://far.example.com:7443\"\n";

#[tokio::test]
async fn a_remote_provider_plugin_has_credentials_set_on_the_page_of_its_kind() {
    let env = env_with_toml(WebConfig::default(), &["web:owner"], FAR).await;
    let admin = Arc::new(FakeAdmin::default());
    let host = Arc::new(Reconnects::default());
    env.plugins.reconnect_through(
        Arc::downgrade(&host) as std::sync::Weak<dyn crate::admin::PluginControl>
    );

    // The plugins page lists it with the link to its credentials, as it does a channel.
    let (status, html) = env.admin_page(&admin, "/admin/plugins").await;
    let html = without_now(&html);
    assert_eq!(status, StatusCode::OK);
    let (_, far) = html.split_once(r#"<tr id="def-provider-far">"#).unwrap();
    let far = far.split_once("</tr>").unwrap().0;
    for expected in [
        "<code>https://far.example.com:7443/</code>",
        r#"<a href="/admin/plugins/provider/far/credentials""#,
        r#"<span class="pill pill-warn">needs connection credentials</span>"#,
    ] {
        assert!(far.contains(expected), "{expected}\n{far}");
    }
    // A provider that is built into Doozers has none.
    let (_, fake) = html.split_once(r#"<tr id="def-provider-fake">"#).unwrap();
    assert!(!fake.split_once("</tr>").unwrap().0.contains("/credentials"));

    let (status, form) = env
        .admin_page(&admin, "/admin/plugins/provider/far/credentials")
        .await;
    assert_eq!(status, StatusCode::OK);
    for expected in [
        "Connection credentials of far",
        r#"action="/admin/plugins/provider/far/credentials""#,
    ] {
        assert!(form.contains(expected), "{expected}\n{form}");
    }

    // Saving stores the token under the provider kind's path and reconnects the plugin.
    let response = call(
        env.admin_router(&admin, Some(owner())),
        Method::POST,
        "/admin/plugins/provider/far/credentials",
        &[("x-csrf-token", CSRF)],
        Some(&format!(
            "csrf={CSRF}&auth=bearer&bearer_token=s3cret-t0ken"
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/admin/plugins");
    let path = crate::secrets::SecretPath::new("plugins/provider/far/bearer-token").unwrap();
    assert_eq!(
        env.secrets.get(&path).await.unwrap().unwrap().expose(),
        "s3cret-t0ken"
    );
    assert_eq!(*host.0.lock().unwrap(), ["provider/far"]);
}

#[tokio::test]
async fn saving_a_bearer_token_stores_it_write_only_and_reconnects_the_plugin() {
    let env = env_with_toml(WebConfig::default(), &["web:owner"], MAIL).await;
    let admin = Arc::new(FakeAdmin::default());
    let host = Arc::new(Reconnects::default());
    env.plugins.reconnect_through(
        Arc::downgrade(&host) as std::sync::Weak<dyn crate::admin::PluginControl>
    );

    let response = env
        .post_credentials(&admin, "auth=bearer&bearer_token=s3cret-t0ken")
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/admin/plugins");
    let path = crate::secrets::SecretPath::new("plugins/channel/mail/bearer-token").unwrap();
    let stored = env.secrets.get(&path).await.unwrap().unwrap();
    assert_eq!(stored.expose(), "s3cret-t0ken");
    assert_eq!(*host.0.lock().unwrap(), ["channel/mail"]);
    // Who set it is recorded.
    let meta = env.secrets.metadata(&path).await.unwrap().unwrap();
    assert_eq!(meta.updated_by, Some(identity::owner()));

    // Neither page shows the token again, and both say that a token is stored.
    let (_, plugins) = env.admin_page(&admin, "/admin/plugins").await;
    assert!(plugins.contains("bearer token"), "{plugins}");
    assert!(
        !plugins.contains("needs connection credentials"),
        "{plugins}"
    );
    let (_, form) = env
        .admin_page(&admin, "/admin/plugins/channel/mail/credentials")
        .await;
    assert!(
        form.contains(r#"placeholder="stored; leave blank to keep it""#),
        "{form}"
    );
    assert!(
        form.contains(r#"<option value="bearer" selected>"#),
        "{form}"
    );
    for html in [&plugins, &form] {
        assert!(!html.contains("s3cret-t0ken"), "{html}");
        assert!(!html.contains("<script>alert"), "{html}");
    }

    // A blank token keeps the stored one, and the plugin reconnects.
    let response = env
        .post_credentials(&admin, "auth=bearer&bearer_token=")
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        env.secrets.get(&path).await.unwrap().unwrap().expose(),
        "s3cret-t0ken"
    );
    assert_eq!(host.0.lock().unwrap().len(), 2);

    // OAuth client credentials replace the token. The secret isn't shown, and the other settings
    // are.
    let response = env
        .post_credentials(
            &admin,
            "auth=oauth&oauth_token_url=https%3A%2F%2Fauth.example.com%2Ftoken\
             &oauth_client_id=doozers&oauth_client_secret=cl13nt-s3cret&oauth_scopes=chat+admin",
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        env.secrets.get(&path).await.unwrap().is_none(),
        "the old token is deleted"
    );
    let (_, form) = env
        .admin_page(&admin, "/admin/plugins/channel/mail/credentials")
        .await;
    for expected in [
        r#"<option value="oauth" selected>"#,
        r#"value="https://auth.example.com/token""#,
        r#"name="oauth_client_id" value="doozers""#,
        r#"name="oauth_scopes" value="chat admin""#,
        r#"placeholder="stored; leave blank to keep it""#,
    ] {
        assert!(form.contains(expected), "{expected}\n{form}");
    }
    assert!(!form.contains("cl13nt-s3cret"), "{form}");
    let (_, plugins) = env.admin_page(&admin, "/admin/plugins").await;
    assert!(plugins.contains("OAuth client credentials"), "{plugins}");
}

#[tokio::test]
async fn a_form_that_is_not_valid_is_shown_again_and_stores_nothing() {
    let env = env_with_toml(WebConfig::default(), &["web:owner"], MAIL).await;
    let admin = Arc::new(FakeAdmin::default());
    let host = Arc::new(Reconnects::default());
    env.plugins.reconnect_through(
        Arc::downgrade(&host) as std::sync::Weak<dyn crate::admin::PluginControl>
    );

    let cases = [
        (
            "auth=bearer&bearer_token=",
            "Bearer token: enter the bearer token",
        ),
        (
            "auth=oauth&oauth_client_id=c&oauth_client_secret=x",
            "Token URL: enter the token URL",
        ),
        (
            "auth=oauth&oauth_token_url=http%3A%2F%2Fauth.example.com%2Ft&oauth_client_id=c&oauth_client_secret=x",
            "Token URL: plain-text http",
        ),
        (
            "auth=oauth&oauth_token_url=https%3A%2F%2Fa%2Ft&oauth_client_secret=x",
            "Client ID: enter the client id",
        ),
        (
            "auth=oauth&oauth_token_url=https%3A%2F%2Fa%2Ft&oauth_client_id=c",
            "Client secret: enter the client secret",
        ),
        ("auth=sideways", "choose how Doozers authenticates"),
        ("", "choose how Doozers authenticates"),
    ];
    for (form, message) in cases {
        let response = env.post_credentials(&admin, form).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{form}");
        let html = body_text(response).await;
        assert!(html.contains(message), "{message}\n{html}");
        assert!(html.contains(r#"class="banner banner-error""#), "{html}");
        assert!(!html.contains("x</"), "{html}");
    }
    // What was typed (but no secret) is shown again.
    let response = env
        .post_credentials(
            &admin,
            "auth=oauth&oauth_token_url=ftp%3A%2F%2Fx&oauth_client_id=my-client\
             &oauth_client_secret=typed-secret&oauth_scopes=a+b",
        )
        .await;
    let html = body_text(response).await;
    assert!(
        html.contains(r#"name="oauth_client_id" value="my-client""#),
        "{html}"
    );
    assert!(
        html.contains(r#"name="oauth_scopes" value="a b""#),
        "{html}"
    );
    assert!(!html.contains("typed-secret"), "{html}");

    assert!(env.store.plugins().await.unwrap().is_empty());
    assert!(host.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_credentials_form_needs_the_csrf_token_and_a_remote_plugin() {
    let env = env_with_toml(WebConfig::default(), &["web:owner"], MAIL).await;
    let admin = Arc::new(FakeAdmin::default());
    let post = async |path: &str, headers: &[(&str, &str)], form: &str| {
        let response = call(
            env.admin_router(&admin, Some(owner())),
            Method::POST,
            path,
            headers,
            Some(form),
        )
        .await;
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        response.status()
    };
    let mail = "/admin/plugins/channel/mail/credentials";
    let form = format!("csrf={CSRF}&auth=none");
    let header = [("x-csrf-token", CSRF)];
    assert_eq!(post(mail, &[], "auth=none").await, StatusCode::FORBIDDEN);
    assert_eq!(
        post(mail, &[], "csrf=wrong&auth=none").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(mail, &[("x-csrf-token", "wrong")], &form).await,
        StatusCode::FORBIDDEN
    );
    assert!(env.store.plugins().await.unwrap().is_empty());

    // A plugin that isn't a remote one of `doozers.toml` has no credentials to set, or to see.
    for path in [
        "/admin/plugins/channel/web/credentials",
        "/admin/plugins/channel/nope/credentials",
        "/admin/plugins/environment/mail/credentials",
        "/admin/plugins/provider/fake/credentials",
        "/admin/plugins/toolset/files/credentials",
        "/admin/plugins/channel/%3Cb%3E/credentials",
    ] {
        assert_eq!(
            post(path, &header, &form).await,
            StatusCode::NOT_FOUND,
            "{path}"
        );
        let (status, html) = env.admin_page(&admin, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert!(!html.contains("<b>"), "{html}");
    }
    assert!(env.store.plugins().await.unwrap().is_empty());

    // The name is matched ignoring case, as it is in `doozers.toml`.
    assert_eq!(
        post("/admin/plugins/channel/MAIL/credentials", &header, &form).await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(env.store.plugins().await.unwrap().len(), 1);
}

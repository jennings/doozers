//! The web admin pages (PLAN sections 8.7 and 10): the daemon's status with every channel (and the
//! QR code, pair code, or URL of one that needs linking), and the plugins with a restart button.
//!
//! The pages are clients of the admin service, like `doozers status`: they call the same
//! [`AdminService`](crate::admin::AdminService) in-process through its RPC trait, so they show
//! exactly what the CLI shows. Only an admin may see them, and the restart button is a CSRF-checked
//! form post.
//! Everything a plugin reports (errors, versions, codes, URLs) is escaped by the templates; a QR
//! payload is only ever encoded into the code ([`qr`](super::qr)).

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_plugin_sdk::convert::timestamp_from_proto;
use doozers_proto::admin::v1 as pb;
use doozers_proto::admin::v1::admin_service_server::AdminService as AdminRpc;
use doozers_proto::channel::v1::channel_status::State as ChannelState;
use doozers_proto::channel::v1::needs_auth::Challenge;
use doozers_proto::channel::v1::{ChannelStatus, NeedsAuth};
use doozers_proto::plugin::v1::SandboxGrants;
use doozers_store::Role;
use doozers_types::Kind;
use serde::Deserialize;
use tonic::{Code, Request};
use tracing::error;

use super::auth::{WebUser, check_csrf};
use super::pages::{WebApp, error_page, no_store};
use super::plugin_credentials;
use super::qr;
use super::shell::{Nav, Shell};
use super::times::{Sentence, TimeView, Times};
use crate::config::{LiveConfig, Plugin, PluginLocation, PluginSource};
use crate::http::{self, RouterBuilder};
use crate::plugins::{AuthMethod, ConnectionView, Plugins};

/// How often the status page reloads itself while a channel needs linking, in seconds, so it
/// shows the newest QR code (WhatsApp replaces its code about every 20 seconds).
pub const ADMIN_REFRESH_SECS: u32 = 5;

/// The admin pages' state: the admin service, the running configuration, which says what plugins
/// there are, and the remote plugins' credentials.
#[derive(Clone)]
pub(super) struct AdminPages {
    pub(super) admin: Arc<dyn AdminRpc>,
    pub(super) config: LiveConfig,
    pub(super) plugins: Plugins,
    app: WebApp,
}

impl WebApp {
    /// Adds the admin pages over `admin` (in `doozers serve`, the [`AdminService`] the admin socket
    /// serves) to `builder`, behind the same authentication middleware as the chat pages. The
    /// forms that set a remote plugin's credentials change them through `plugins`. Every answer on
    /// these routes (pages, errors, redirects, the login page) is `no-store`: they show live state.
    ///
    /// [`AdminService`]: crate::admin::AdminService
    pub fn install_admin(
        &self,
        builder: RouterBuilder,
        admin: Arc<dyn AdminRpc>,
        plugins: Plugins,
    ) -> RouterBuilder {
        let auth = from_fn_with_state(self.clone(), super::login::authenticate);
        builder.merge(
            Router::new()
                .route("/admin", get(status_page))
                .route("/admin/plugins", get(plugins_page))
                .route("/admin/plugins/{kind}/{instance}/restart", post(restart))
                .route(
                    "/admin/plugins/{kind}/{name}/credentials",
                    get(plugin_credentials::credentials_page)
                        .post(plugin_credentials::set_credentials),
                )
                .with_state(AdminPages {
                    admin,
                    config: self.inner.agents.clone(),
                    plugins,
                    app: self.clone(),
                })
                .route_layer(auth)
                .route_layer(map_response(async |response: Response| no_store(response))),
        )
    }
}

/// Whether `user` may see the admin pages (the agent pages too) and use their buttons: admins
/// only. The role is the one the request was authenticated with ([`WebUser::role`]), so a change
/// of role applies to the next request.
pub(super) fn may_administer(user: &WebUser) -> bool {
    user.role == Role::Admin
}

pub(super) fn forbidden() -> Response {
    error_page(
        StatusCode::FORBIDDEN,
        "Not allowed",
        "Only an admin can see the admin pages.",
    )
}

/// The answer to a failed admin call: the service's message for what the operator can act on, a
/// logged 500 for anything else.
pub(super) fn call_failed(rpc: &str, title: &str, status: &tonic::Status) -> Response {
    let code = match status.code() {
        Code::NotFound => StatusCode::NOT_FOUND,
        Code::FailedPrecondition => StatusCode::CONFLICT,
        Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Code::InvalidArgument => StatusCode::BAD_REQUEST,
        _ => {
            error!(rpc, error = %status, "admin call from the web admin pages failed");
            return error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "Doozers couldn't do that. The error is in its log.",
            );
        }
    };
    error_page(code, title, status.message())
}

/// `at` for the pages; `None` if unset or out of range.
fn time(times: &Times, at: Option<prost_types::Timestamp>) -> Option<TimeView> {
    let at = timestamp_from_proto(at?).ok()?;
    Some(times.show(at))
}

/// How to link a channel that reported `NeedsAuth`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Linking {
    /// The QR code as an `<svg>` element.
    pub(super) qr: Option<String>,
    /// Set if the QR payload can't be drawn.
    pub(super) qr_error: Option<String>,
    /// A code to enter on the device.
    pub(super) pair_code: Option<String>,
    /// A URL to open, as reported.
    pub(super) url: Option<String>,
    /// The URL again if it's `http` or `https`, so the page can link it.
    pub(super) url_href: Option<String>,
    /// When the challenge stops working.
    pub(super) expires: Option<TimeView>,
}

/// A channel's last status: a short text, the same as a word for its pill and the details, a CSS
/// class, and the linking challenge if any.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusView {
    text: String,
    word: &'static str,
    detail: Option<String>,
    class: &'static str,
    linking: Option<Linking>,
}

fn status_view(status: Option<&ChannelStatus>, times: &Times) -> StatusView {
    let view = |text: &str, word, class| StatusView {
        text: text.to_owned(),
        word,
        detail: None,
        class,
        linking: None,
    };
    match status.and_then(|s| s.state.as_ref()) {
        None => view("no status yet", "No status yet", "unknown"),
        Some(ChannelState::Connected(_)) => view("connected", "Connected", "ok"),
        Some(ChannelState::Error(message)) => StatusView {
            detail: Some(message.clone()),
            ..view(&format!("error: {message}"), "Error", "bad")
        },
        Some(ChannelState::NeedsAuth(NeedsAuth {
            challenge,
            expires_at,
        })) => {
            let mut linking = Linking {
                qr: None,
                qr_error: None,
                pair_code: None,
                url: None,
                url_href: None,
                expires: time(times, *expires_at),
            };
            let text = match challenge {
                Some(Challenge::QrCode(payload)) => {
                    match qr::svg(payload) {
                        Ok(svg) => linking.qr = Some(svg),
                        Err(err) => {
                            linking.qr_error = Some(format!(
                                "The QR code can't be shown ({err}); `doozers status` prints its \
                                 payload."
                            ));
                        }
                    }
                    "needs linking"
                }
                Some(Challenge::PairCode(code)) => {
                    linking.pair_code = Some(code.clone());
                    "needs linking"
                }
                Some(Challenge::Url(url)) => {
                    linking.url_href = url::Url::parse(url)
                        .ok()
                        .filter(|u| matches!(u.scheme(), "http" | "https"))
                        .map(|_| url.clone());
                    linking.url = Some(url.clone());
                    "needs login"
                }
                None => "needs login",
            };
            StatusView {
                text: text.to_owned(),
                word: if text == "needs linking" {
                    "Needs linking"
                } else {
                    "Needs login"
                },
                detail: None,
                class: "warn",
                linking: Some(linking),
            }
        }
    }
}

/// How to link the channel whose last status is `status`, if it needs linking or a login.
pub(super) fn linking_of(status: Option<&ChannelStatus>, times: &Times) -> Option<Linking> {
    status_view(status, times).linking
}

/// A configured channel on the status page.
#[derive(Debug)]
struct ChannelRow {
    instance: String,
    component: String,
    runtime: &'static str,
    status: StatusView,
    since: Option<TimeView>,
}

fn channel_row(channel: &pb::ChannelInstance, times: &Times) -> ChannelRow {
    let runtime = match channel.runtime() {
        pb::ChannelRuntime::BuiltIn => "built in",
        pb::ChannelRuntime::Plugin => "plugin",
        pb::ChannelRuntime::Remote => "remote",
        pb::ChannelRuntime::Unspecified => "unknown",
    };
    ChannelRow {
        instance: channel.instance.clone(),
        component: channel.component.clone(),
        runtime,
        status: status_view(channel.status.as_ref(), times),
        since: time(times, channel.status_at),
    }
}

/// A plugin instance, as the plugins page (and the summary on the status page) shows it.
#[derive(Debug)]
pub(super) struct PluginRow {
    pub(super) instance: String,
    pub(super) kind: &'static str,
    pub(super) component: String,
    /// One word for the summary table.
    pub(super) state_word: &'static str,
    /// What the page adds after the state word, which it shows in parentheses: pid, start time,
    /// retry time, restarts. Empty when there is nothing to add.
    pub(super) detail: Sentence,
    pub(super) class: &'static str,
    pub(super) error: Option<String>,
    /// A channel plugin's last status.
    pub(super) channel: Option<String>,
    pub(super) location: String,
    pub(super) version: Option<String>,
    /// How many tools a toolset offers to new sessions.
    pub(super) tools: Option<u32>,
    pub(super) sandbox: String,
    pub(super) lacking: Vec<String>,
    pub(super) requests: Option<String>,
    /// The kind as the restart route spells it.
    pub(super) route_kind: &'static str,
    /// Whether plugin supervision knows the instance, so `RestartPlugin` can restart it.
    pub(super) restartable: bool,
}

/// The kinds of plugin the restart route takes, as it spells them.
const ROUTE_KINDS: [(&str, pb::InstanceKind); 4] = [
    ("provider", pb::InstanceKind::Provider),
    ("channel", pb::InstanceKind::Channel),
    ("environment", pb::InstanceKind::Environment),
    ("toolset", pb::InstanceKind::Toolset),
];

/// How the restart route spells `kind`; empty for one it has no spelling for.
fn route_kind(kind: pb::InstanceKind) -> &'static str {
    ROUTE_KINDS
        .iter()
        .find(|(_, k)| *k == kind)
        .map_or("", |(name, _)| name)
}

pub(super) fn plugin_row(plugin: &pb::PluginInstance, times: &Times) -> PluginRow {
    let kind = match plugin.kind() {
        pb::InstanceKind::Provider => "provider",
        pb::InstanceKind::Channel => "channel",
        pb::InstanceKind::Toolset => "MCP server",
        pb::InstanceKind::Environment => "environment",
        pb::InstanceKind::Unspecified => "unknown kind",
    };
    let (state_word, class, mut detail) = match plugin.state() {
        pb::PluginState::Unspecified => (
            "unknown",
            "unknown",
            Sentence::new().text("plugin supervision doesn't report it"),
        ),
        pb::PluginState::Starting => ("starting", "warn", Sentence::new()),
        pb::PluginState::Running => {
            let mut detail = Sentence::new();
            if let Some(pid) = plugin.pid {
                detail = detail.text(&format!("pid {pid}"));
            }
            if let Some(since) = time(times, plugin.started_at) {
                if !detail.is_empty() {
                    detail = detail.text(", ");
                }
                detail = detail.text("started ").time(&since);
            }
            ("running", "ok", detail)
        }
        pb::PluginState::Idle => (
            "idle",
            "ok",
            Sentence::new().text("starts on the next call"),
        ),
        pb::PluginState::Backoff => (
            "down",
            "bad",
            match time(times, plugin.retry_at) {
                Some(at) => Sentence::new().text("retrying ").time(&at),
                None => Sentence::new().text("retrying"),
            },
        ),
        pb::PluginState::Failed => (
            "failed",
            "bad",
            Sentence::new().text(if plugin.kind() == pb::InstanceKind::Toolset {
                "not retried until it's restarted"
            } else if plugin.sandbox.is_none() {
                // A remote plugin fails for good only while it waits for its connection
                // credentials, and saving them restarts it.
                "waiting for connection credentials"
            } else {
                "not retried until its binary changes or it's restarted"
            }),
        ),
        pb::PluginState::Stopped => ("stopped", "unknown", Sentence::new()),
    };
    if plugin.restarts > 0 {
        if !detail.is_empty() {
            detail = detail.text("; ");
        }
        let s = if plugin.restarts == 1 { "" } else { "s" };
        detail = detail.text(&format!("{} restart{s}", plugin.restarts));
    }
    let route_kind = route_kind(plugin.kind());
    let channel = (plugin.kind() == pb::InstanceKind::Channel)
        .then(|| status_view(plugin.channel_status.as_ref(), times).text);
    let mut lacking = Vec::new();
    let sandbox = match &plugin.sandbox {
        None => "none (remote)".to_owned(),
        Some(sandbox) if !sandbox.enabled => "off (unsandboxed)".to_owned(),
        Some(sandbox) => {
            lacking.clone_from(&sandbox.missing);
            match sandbox.landlock_abi {
                Some(abi) => format!("on, Landlock ABI {abi}"),
                None => "on".to_owned(),
            }
        }
    };
    PluginRow {
        instance: plugin.instance.clone(),
        kind,
        component: plugin.component.clone(),
        state_word,
        detail,
        class,
        error: plugin.last_error.clone(),
        channel,
        location: plugin.location.clone(),
        version: plugin.version.clone(),
        tools: plugin.tool_count,
        sandbox,
        lacking,
        requests: plugin.requested_grants.as_ref().map(requested_grants),
        route_kind,
        restartable: plugin.state() != pb::PluginState::Unspecified && !route_kind.is_empty(),
    }
}

/// The grants a plugin asked for in `Describe`.
fn requested_grants(grants: &SandboxGrants) -> String {
    let mut parts = Vec::new();
    if grants.network_all {
        parts.push("network: all".to_owned());
    } else if !grants.network_ports.is_empty() {
        parts.push(format!("network: {}", grants.network_ports.join(", ")));
    }
    for (name, paths) in [("read", &grants.read), ("write", &grants.write)] {
        if !paths.is_empty() {
            parts.push(format!("{name}: {}", paths.join(", ")));
        }
    }
    if parts.is_empty() {
        "nothing".to_owned()
    } else {
        parts.join("; ")
    }
}

#[derive(Template)]
#[template(path = "web/admin_status.html")]
struct StatusPage {
    shell: Shell,
    version: String,
    started: Option<TimeView>,
    sandbox: String,
    sandbox_ok: bool,
    config_error: Option<String>,
    channels: Vec<ChannelRow>,
    plugins: Vec<PluginRow>,
    /// Some channel needs linking: reload every [`ADMIN_REFRESH_SECS`].
    refresh: bool,
    refresh_secs: u32,
}

impl StatusPage {
    fn new(shell: Shell, status: &pb::StatusResponse, times: &Times) -> Self {
        let channels: Vec<ChannelRow> = status
            .channels
            .iter()
            .map(|channel| channel_row(channel, times))
            .collect();
        let (sandbox_ok, sandbox) = match &status.sandbox_host {
            Some(host) if host.available => (true, host.description.clone()),
            Some(host) => (false, format!("unavailable: {}", host.description)),
            None => (false, "unknown".to_owned()),
        };
        Self {
            shell,
            version: status.version.clone(),
            started: time(times, status.started_at),
            sandbox,
            sandbox_ok,
            config_error: status.config_error.clone(),
            refresh: channels.iter().any(|c| c.status.linking.is_some()),
            channels,
            plugins: status
                .plugins
                .iter()
                .map(|plugin| plugin_row(plugin, times))
                .collect(),
            refresh_secs: ADMIN_REFRESH_SECS,
        }
    }
}

/// `GET /admin`: the daemon, every channel with its status (and how to link one that needs it),
/// and a summary of the plugins. Reloads itself while a channel needs linking.
async fn status_page(State(pages): State<AdminPages>, user: WebUser) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    match pages.admin.status(Request::new(pb::StatusRequest {})).await {
        Ok(status) => http::render(&StatusPage::new(
            Shell::new(&user, Nav::Status),
            status.get_ref(),
            &pages.app.times(&user.user),
        )),
        Err(status) => call_failed("Status", "Status unavailable", &status),
    }
}

/// A plugin, as the plugins page lists it: what defines it, where it runs, and how it is doing.
#[derive(Debug)]
struct PluginDefRow {
    name: String,
    /// The kind, as the page says it.
    kind: &'static str,
    /// The kind as the routes spell it.
    route_kind: &'static str,
    /// A built-in's name, a binary's component, or a stdio toolset's command.
    component: String,
    /// `built in`, or `doozers.toml` for a plugin a table defines.
    source: &'static str,
    /// What the component is, and where it runs: `built in`, the binary, the command, or the
    /// address.
    location: String,
    state_word: &'static str,
    class: &'static str,
    detail: Sentence,
    /// The connection credentials of a remote plugin.
    connection: Option<ConnectionRow>,
}

/// A remote plugin's connection credentials, as the plugins page shows them.
#[derive(Debug)]
struct ConnectionRow {
    /// Which method is set, or that none is.
    summary: &'static str,
    /// The form that changes them.
    href: String,
}

impl ConnectionRow {
    fn new(plugin: &Plugin, view: &ConnectionView) -> Self {
        let summary = match view.method {
            None => "not set",
            Some(AuthMethod::None) => "no authentication",
            Some(AuthMethod::Bearer) if view.bearer_token_set => "bearer token",
            Some(AuthMethod::Bearer) => "bearer token missing",
            Some(AuthMethod::OAuth) if view.client_secret_set => "OAuth client credentials",
            Some(AuthMethod::OAuth) => "OAuth client secret missing",
        };
        Self {
            summary,
            href: format!(
                "/admin/plugins/{}/{}/credentials",
                plugin.kind.as_str(),
                plugin.name
            ),
        }
    }
}

/// The kind as the page says it.
fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Provider => "provider",
        Kind::Channel => "channel",
        Kind::Toolset => "MCP server",
        Kind::Environment => "environment",
    }
}

impl PluginDefRow {
    /// `plugin`, with the state of its instance in `instances` (the page's rows of what
    /// supervision reports), if supervision has one, and for a remote plugin its credentials as
    /// `credentials` has them. A remote plugin that lacks them isn't connected, whatever
    /// supervision last saw.
    fn new(plugin: &Plugin, instances: &[PluginRow], credentials: Option<&ConnectionView>) -> Self {
        let route = plugin.kind.as_str();
        let instance = instances
            .iter()
            .find(|row| row.route_kind == route && row.instance == plugin.name.as_str());
        let (state_word, class, detail) = match (&plugin.location, instance, credentials) {
            (PluginLocation::BuiltIn, _, _) => ("built in", "ok", Sentence::new()),
            (_, _, Some(view)) if view.needs_credentials() => {
                ("needs connection credentials", "warn", Sentence::new())
            }
            (_, Some(row), _) => (row.state_word, row.class, row.detail.clone()),
            (_, None, _) => ("unknown", "unknown", Sentence::new()),
        };
        Self {
            name: plugin.name.to_string(),
            kind: kind_label(plugin.kind),
            route_kind: route,
            component: plugin.component.clone(),
            source: match plugin.source {
                PluginSource::BuiltIn => "built in",
                PluginSource::Table => "doozers.toml",
            },
            location: match &plugin.location {
                PluginLocation::BuiltIn => "built in".to_owned(),
                PluginLocation::Binary(binary) => binary.clone(),
                PluginLocation::Command(command) => command.clone(),
                PluginLocation::Remote(url) => url.to_string(),
            },
            state_word,
            class,
            detail,
            connection: credentials.map(|view| ConnectionRow::new(plugin, view)),
        }
    }
}

#[derive(Template)]
#[template(path = "web/admin_plugins.html")]
struct PluginsPage {
    shell: Shell,
    definitions: Vec<PluginDefRow>,
    plugins: Vec<PluginRow>,
    csrf: String,
}

/// `GET /admin/plugins`: every plugin, built in or defined in `doozers.toml`, with where it runs
/// and how it is doing, and below it every plugin instance with what supervision knows and a
/// restart button for each supervised one.
async fn plugins_page(State(pages): State<AdminPages>, user: WebUser) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    match pages
        .admin
        .list_plugins(Request::new(pb::ListPluginsRequest {}))
        .await
    {
        Ok(listed) => {
            let times = pages.app.times(&user.user);
            let plugins: Vec<PluginRow> = listed
                .get_ref()
                .plugins
                .iter()
                .map(|plugin| plugin_row(plugin, &times))
                .collect();
            let mut definitions = Vec::new();
            for plugin in pages.config.get().plugins() {
                let credentials = if plugin.is_remote() {
                    match pages.plugins.view(plugin.kind, plugin.name.as_str()).await {
                        Ok(view) => Some(view),
                        Err(err) => {
                            error!(error = %err, plugin = %plugin.name, "cannot read a plugin's credentials");
                            return error_page(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Something went wrong",
                                "Doozers couldn't read the plugins' credentials. The error is in its log.",
                            );
                        }
                    }
                } else {
                    None
                };
                definitions.push(PluginDefRow::new(&plugin, &plugins, credentials.as_ref()));
            }
            http::render(&PluginsPage {
                shell: Shell::new(&user, Nav::Plugins),
                definitions,
                plugins,
                csrf: user.csrf,
            })
        }
        Err(status) => call_failed("ListPlugins", "Plugins unavailable", &status),
    }
}

#[derive(Debug, Deserialize)]
struct RestartForm {
    csrf: Option<String>,
}

/// `POST /admin/plugins/<kind>/<instance>/restart` (CSRF-checked): `RestartPlugin` for that kind
/// of instance, then 303 back to the plugins page. A kind the route doesn't spell is a 404.
async fn restart(
    State(pages): State<AdminPages>,
    user: WebUser,
    Path((kind, instance)): Path<(String, String)>,
    headers: HeaderMap,
    Form(form): Form<RestartForm>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let Some((_, kind)) = ROUTE_KINDS.iter().find(|(name, _)| *name == kind) else {
        return error_page(
            StatusCode::NOT_FOUND,
            "Restart failed",
            &format!("there is no kind of plugin called `{kind}`"),
        );
    };
    match pages
        .admin
        .restart_plugin(Request::new(pb::RestartPluginRequest {
            instance,
            kind: (*kind).into(),
        }))
        .await
    {
        Ok(_) => Redirect::to("/admin/plugins").into_response(),
        Err(status) => call_failed("RestartPlugin", "Restart failed", &status),
    }
}

#[cfg(test)]
mod tests {
    use doozers_proto::channel::v1::Connected;

    use super::*;
    use crate::time_format::{DateFormat, TimeFormat, TimeStyle};

    /// Times in UTC, 21 hours before the expiry [`needs_auth`] sets.
    fn times() -> Times {
        Times::new(
            TimeStyle::new(
                jiff::tz::TimeZone::UTC,
                DateFormat::default(),
                TimeFormat::default(),
            ),
            "2026-10-20T03:00:00Z".parse().unwrap(),
        )
    }

    fn needs_auth(challenge: Challenge) -> ChannelStatus {
        ChannelStatus {
            state: Some(ChannelState::NeedsAuth(NeedsAuth {
                challenge: Some(challenge),
                expires_at: Some(prost_types::Timestamp {
                    seconds: 1_792_540_800,
                    nanos: 0,
                }),
            })),
        }
    }

    #[test]
    fn statuses_in_words() {
        assert_eq!(status_view(None, &times()).text, "no status yet");
        let connected = ChannelStatus {
            state: Some(ChannelState::Connected(Connected {})),
        };
        assert_eq!(status_view(Some(&connected), &times()).class, "ok");
        assert_eq!(status_view(Some(&connected), &times()).linking, None);
        let error = ChannelStatus {
            state: Some(ChannelState::Error("bad password".into())),
        };
        assert_eq!(
            status_view(Some(&error), &times()).text,
            "error: bad password"
        );
    }

    #[test]
    fn a_qr_challenge_becomes_a_code_with_its_expiry() {
        let view = status_view(
            Some(&needs_auth(Challenge::QrCode("2@abc,def".into()))),
            &times(),
        );
        assert_eq!(view.text, "needs linking");
        let linking = view.linking.unwrap();
        assert!(linking.qr.unwrap().starts_with("<svg"));
        assert_eq!(
            linking.expires.unwrap().to_string(),
            "<time datetime=\"2026-10-21T00:00:00Z\" title=\"2026-10-21 00:00:00 UTC\" \
             data-absolute=\"21 Oct 26 12:00 am\" data-now=\"2026-10-20T03:00:00Z\">in 21 hours</time>"
        );

        let view = status_view(
            Some(&needs_auth(Challenge::QrCode("x".repeat(4000)))),
            &times(),
        );
        let linking = view.linking.unwrap();
        assert_eq!(linking.qr, None);
        assert!(linking.qr_error.unwrap().contains("doozers status"));
    }

    #[test]
    fn only_http_urls_are_linked() {
        for (url, linked) in [
            ("https://example.com/link?c=1", true),
            ("http://127.0.0.1:9/x", true),
            ("javascript:alert(1)", false),
            ("data:text/html,<b>x</b>", false),
            ("not a url", false),
        ] {
            let linking = status_view(Some(&needs_auth(Challenge::Url(url.into()))), &times())
                .linking
                .unwrap();
            assert_eq!(linking.url.as_deref(), Some(url));
            assert_eq!(linking.url_href.is_some(), linked, "{url}");
        }
    }

    #[test]
    fn plugin_states_and_restartability() {
        let mut plugin = pb::PluginInstance {
            instance: "libera".into(),
            kind: pb::InstanceKind::Channel.into(),
            component: "irc".into(),
            state: pb::PluginState::Running.into(),
            pid: Some(42),
            restarts: 2,
            sandbox: Some(pb::SandboxStatus {
                enabled: true,
                landlock_abi: Some(6),
                missing: vec!["no TCP port restrictions".into()],
            }),
            requested_grants: Some(SandboxGrants {
                network_ports: vec!["tcp:6697".into()],
                ..SandboxGrants::default()
            }),
            ..pb::PluginInstance::default()
        };
        let row = plugin_row(&plugin, &times());
        assert_eq!(row.state_word, "running");
        assert_eq!(row.detail.as_html(), "pid 42; 2 restarts");
        assert_eq!(row.channel.as_deref(), Some("no status yet"));
        assert_eq!(row.sandbox, "on, Landlock ABI 6");
        assert_eq!(row.lacking, ["no TCP port restrictions"]);
        assert_eq!(row.requests.as_deref(), Some("network: tcp:6697"));
        assert!(row.restartable);

        plugin.kind = pb::InstanceKind::Toolset.into();
        plugin.state = pb::PluginState::Unspecified.into();
        plugin.sandbox = None;
        let row = plugin_row(&plugin, &times());
        assert_eq!(row.channel, None);
        assert_eq!(row.sandbox, "none (remote)");
        assert!(!row.restartable);

        // A supervised toolset: its state, the tools it offers, and a restart for a failed one.
        plugin.state = pb::PluginState::Failed.into();
        plugin.tool_count = Some(0);
        let row = plugin_row(&plugin, &times());
        assert_eq!(
            row.detail.as_html(),
            "not retried until it&#39;s restarted; 2 restarts"
        );
        assert_eq!(row.tools, Some(0));
        assert!(row.restartable);
        plugin.kind = pb::InstanceKind::Channel.into();
        plugin.sandbox = Some(pb::SandboxStatus {
            enabled: true,
            ..pb::SandboxStatus::default()
        });
        assert_eq!(
            plugin_row(&plugin, &times()).detail.as_html(),
            "not retried until its binary changes or it&#39;s restarted; 2 restarts"
        );
        // A remote plugin (no sandbox) that failed for good is waiting for its credentials.
        plugin.sandbox = None;
        assert_eq!(
            plugin_row(&plugin, &times()).detail.as_html(),
            "waiting for connection credentials; 2 restarts"
        );

        // With no note of its own the detail is the restarts alone, without a leading "; ".
        plugin.state = pb::PluginState::Starting.into();
        assert_eq!(plugin_row(&plugin, &times()).detail.as_html(), "2 restarts");
        plugin.restarts = 1;
        assert_eq!(plugin_row(&plugin, &times()).detail.as_html(), "1 restart");
        // A stopped plugin that never restarted has no detail.
        plugin.state = pb::PluginState::Stopped.into();
        plugin.restarts = 0;
        assert!(plugin_row(&plugin, &times()).detail.is_empty());
    }

    #[test]
    fn only_an_unavailable_sandbox_is_marked_in_the_status_cards() {
        use doozers_types::{NativeId, UserId};

        use super::super::auth::Login;

        let owner = WebUser {
            user: UserId::new("owner").unwrap(),
            role: Role::Admin,
            sender: NativeId::new("owner").unwrap(),
            csrf: "token".into(),
            display_name: "Owner".into(),
            login: Login::Test,
        };
        let page = |host: Option<pb::SandboxHost>| {
            StatusPage::new(
                Shell::new(&owner, Nav::Status),
                &pb::StatusResponse {
                    sandbox_host: host,
                    ..pb::StatusResponse::default()
                },
                &times(),
            )
            .render()
            .unwrap()
        };
        let host = |available| pb::SandboxHost {
            available,
            description: "Landlock ABI 4 and seccomp filters".into(),
            ..pb::SandboxHost::default()
        };

        // Like the version, an available sandbox's value is plain text: no link-colored style.
        let html = page(Some(host(true)));
        assert!(
            html.contains("<span class=\"stat-value\">Landlock ABI 4 and seccomp filters</span>")
        );
        assert!(page(Some(host(false))).contains("<span class=\"stat-value warn\">unavailable:"));
        assert!(page(None).contains("<span class=\"stat-value warn\">unknown</span>"));
    }
}

//! The form that sets how the core authenticates to a remote plugin (`/admin/plugins/<kind>/<name>/
//! credentials`), next to the plugins page (`admin.rs`) and like it: admins only, `no-store`, and
//! every change a CSRF-checked form post.
//!
//! The credentials are the method (none, a bearer token, or OAuth client credentials) and what the
//! method needs. They are kept by [`Plugins`], which stores each secret in the secret store and
//! reconnects the plugin when they change. No page shows a secret: the token and the client secret
//! are typed into write-only fields, the page only says whether one is stored, and a blank field
//! keeps what is stored.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use doozers_types::Kind;
use tracing::error;

use super::admin::{AdminPages, forbidden, may_administer};
use super::auth::{WebUser, check_csrf};
use super::pages::error_page;
use super::shell::{Nav, Shell};
use crate::config::PluginLocation;
use crate::http;
use crate::plugins::{AuthMethod, ConnectionUpdate, ConnectionView, OAuthUpdate, PluginsError};

/// The kinds of plugin that have credentials, as the routes spell them.
const KINDS: [(&str, Kind); 3] = [
    ("provider", Kind::Provider),
    ("channel", Kind::Channel),
    ("environment", Kind::Environment),
];

/// The kind a route spells, with the words the page says it with.
fn kind_of(route: &str) -> Option<(&'static str, Kind)> {
    KINDS.iter().copied().find(|(name, _)| *name == route)
}

/// The form's fields: what is shown, and what is posted. Never a secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CredentialsForm {
    /// `none`, `bearer`, or `oauth`.
    auth: String,
    /// Whether a bearer token is stored, which a blank field keeps.
    bearer_stored: bool,
    token_url: String,
    client_id: String,
    /// Whether an OAuth client secret is stored, which a blank field keeps.
    client_secret_stored: bool,
    /// The scopes, separated by spaces.
    scopes: String,
}

impl CredentialsForm {
    /// The form that shows `view`. A plugin with no method yet starts at a bearer token, the common
    /// case, rather than at "no authentication".
    fn of(view: &ConnectionView) -> Self {
        Self {
            auth: view
                .method
                .unwrap_or(AuthMethod::Bearer)
                .as_str()
                .to_owned(),
            bearer_stored: view.bearer_token_set,
            token_url: view.token_url.clone(),
            client_id: view.client_id.clone(),
            client_secret_stored: view.client_secret_set,
            scopes: view.scopes.join(" "),
        }
    }

    /// `form` as posted, with the stored flags of `view`.
    fn posted(fields: &HashMap<String, String>, view: &ConnectionView) -> Self {
        let text = |name: &str| {
            fields
                .get(name)
                .map(|v| v.trim().to_owned())
                .unwrap_or_default()
        };
        Self {
            auth: text("auth"),
            bearer_stored: view.bearer_token_set,
            token_url: text("oauth_token_url"),
            client_id: text("oauth_client_id"),
            client_secret_stored: view.client_secret_set,
            scopes: text("oauth_scopes"),
        }
    }
}

/// The posted secret `name`, or `None` if it is blank (keep what is stored). Not trimmed: a secret
/// may start or end with a space.
fn secret(fields: &HashMap<String, String>, name: &str) -> Option<String> {
    fields.get(name).filter(|value| !value.is_empty()).cloned()
}

/// The change a posted form asks for, or why it can't be read.
fn update(fields: &HashMap<String, String>) -> Result<ConnectionUpdate, String> {
    let method = fields.get("auth").map(String::as_str).unwrap_or_default();
    let Some(method) = AuthMethod::parse(method) else {
        return Err("choose how Doozers authenticates to the plugin".to_owned());
    };
    let text = |name: &str| {
        fields
            .get(name)
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    Ok(ConnectionUpdate {
        method,
        bearer_token: secret(fields, "bearer_token"),
        oauth: Some(OAuthUpdate {
            token_url: text("oauth_token_url"),
            client_id: text("oauth_client_id"),
            client_secret: secret(fields, "oauth_client_secret"),
            scopes: text("oauth_scopes")
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        }),
    })
}

/// What the page calls each field in an error.
fn field_label(field: &str) -> Option<&'static str> {
    match field {
        "bearer_token" => Some("Bearer token"),
        "token_url" => Some("Token URL"),
        "client_id" => Some("Client ID"),
        "client_secret" => Some("Client secret"),
        _ => None,
    }
}

#[derive(Template)]
#[template(path = "web/admin_plugin_credentials.html")]
struct CredentialsPage<'a> {
    shell: Shell,
    csrf: &'a str,
    /// The kind as the page says it, and as the route spells it.
    kind: &'static str,
    route_kind: &'static str,
    name: &'a str,
    location: String,
    /// No credentials are set yet.
    unset: bool,
    error: Option<String>,
    form: &'a CredentialsForm,
}

/// Where a plugin runs, for the page: its address.
fn location(pages: &AdminPages, kind: Kind, name: &str) -> String {
    pages
        .config
        .get()
        .plugins()
        .into_iter()
        .find(|plugin| plugin.kind == kind && plugin.name.as_str().eq_ignore_ascii_case(name))
        .and_then(|plugin| match plugin.location {
            PluginLocation::Remote(url) => Some(url.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

/// The page for a failed call: 404 for a plugin that isn't a remote one of `doozers.toml`, a logged
/// 500 for anything else.
fn failed(err: &PluginsError, title: &str) -> Response {
    match err {
        PluginsError::NotRemote { .. } => {
            error_page(StatusCode::NOT_FOUND, title, &err.to_string())
        }
        _ => {
            error!(error = %err, "changing a plugin's credentials failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "Doozers couldn't do that. The error is in its log.",
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render(
    pages: &AdminPages,
    user: &WebUser,
    route_kind: &'static str,
    kind: Kind,
    name: &str,
    view: &ConnectionView,
    form: &CredentialsForm,
    problem: Option<(StatusCode, String)>,
) -> Response {
    let status = problem.as_ref().map(|(status, _)| *status);
    let mut response = http::render(&CredentialsPage {
        shell: Shell::new(user, Nav::Plugins),
        csrf: &user.csrf,
        kind: route_kind,
        route_kind,
        name,
        location: location(pages, kind, name),
        unset: view.method.is_none(),
        error: problem.map(|(_, message)| message),
        form,
    });
    if let Some(status) = status
        && response.status().is_success()
    {
        *response.status_mut() = status;
    }
    response
}

/// `GET /admin/plugins/<kind>/<name>/credentials`: the form, with the method and settings the plugin
/// has now, and which secrets are stored.
pub(super) async fn credentials_page(
    State(pages): State<AdminPages>,
    user: WebUser,
    Path((route_kind, name)): Path<(String, String)>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let Some((route_kind, kind)) = kind_of(&route_kind) else {
        return error_page(
            StatusCode::NOT_FOUND,
            "No such plugin",
            &format!("there is no kind of remote plugin called `{route_kind}`"),
        );
    };
    match pages.plugins.view(kind, &name).await {
        Ok(view) => render(
            &pages,
            &user,
            route_kind,
            kind,
            &name,
            &view,
            &CredentialsForm::of(&view),
            None,
        ),
        Err(err) => failed(&err, "No such plugin"),
    }
}

/// `POST /admin/plugins/<kind>/<name>/credentials` (CSRF-checked): stores the credentials and
/// reconnects the plugin with them, then 303 to the plugins page. A form that isn't valid is shown
/// again with the reason; nothing is stored.
pub(super) async fn set_credentials(
    State(pages): State<AdminPages>,
    user: WebUser,
    Path((route_kind, name)): Path<(String, String)>,
    headers: HeaderMap,
    Form(fields): Form<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, fields.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let Some((route_kind, kind)) = kind_of(&route_kind) else {
        return error_page(
            StatusCode::NOT_FOUND,
            "No such plugin",
            &format!("there is no kind of remote plugin called `{route_kind}`"),
        );
    };
    let view = match pages.plugins.view(kind, &name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Credentials not changed"),
    };
    let form = CredentialsForm::posted(&fields, &view);
    let again = |message: String| {
        render(
            &pages,
            &user,
            route_kind,
            kind,
            &name,
            &view,
            &form,
            Some((StatusCode::BAD_REQUEST, message)),
        )
    };
    let change = match update(&fields) {
        Ok(change) => change,
        Err(message) => return again(message),
    };
    match pages
        .plugins
        .set(kind, &name, change, Some(&user.user))
        .await
    {
        Ok(()) => Redirect::to("/admin/plugins").into_response(),
        Err(PluginsError::Invalid { field, reason }) => again(match field_label(field) {
            Some(label) => format!("{label}: {reason}"),
            None => reason,
        }),
        Err(err) => failed(&err, "Credentials not changed"),
    }
}

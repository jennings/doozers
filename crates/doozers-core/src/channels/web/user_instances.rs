//! What an admin does with the instances that users own: a section on each admin page of a kind of
//! instance (`/admin/providers`, `/admin/mcp-servers`, `/admin/channels`) that lists every user's
//! instances of the kind with their owner, and the forms that disable, enable, and delete one.
//! Behind the login and admin-only like the rest of the admin pages, every answer `no-store`, every
//! change a CSRF-checked form post.
//!
//! The section shows an instance's owner, plugin, and state, and nothing else. An instance's
//! settings, secrets, and a channel's pairing challenge, QR code, and address are its owner's:
//! there is no page of an admin's that shows one, so none of it can reach an admin.
//!
//! A change goes through [`AdminInstances`], which runs the owner's own operations on the owner's
//! behalf, so a disabled instance is a state its owner sees on their own page and can't undo, and a
//! deleted one is removed as its owner would remove it. The three kinds share these handlers: each
//! page mounts [`routes`] with its manager.

use std::collections::HashMap;
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_types::UserId;
use tracing::{error, info};

use super::admin::{forbidden, may_administer};
use super::agents::owner_label;
use super::auth::{WebUser, check_csrf};
use super::pages::{WebApp, error_page, no_store};
use super::shell::{Nav, Shell};
use crate::http::{self};
use crate::instances::{AdminInstances, InstanceError, InstanceStatus, InstanceView};
use crate::users::UserDirectory;

/// The id of the section on the list page, which a change redirects back to.
const SECTION_ID: &str = "user-instances";

/// A kind of instance as the section names it.
pub(super) struct UserKind {
    /// What one is called in a sentence: `provider`.
    noun: &'static str,
    /// What they are called: `providers`.
    plural: &'static str,
    /// The address of the admin's list page; the section's forms are under `<base>/users/`.
    base: &'static str,
    /// The admin page it is on.
    nav: Nav,
    /// What deleting one also deletes, beyond what every kind deletes.
    extra_removal: Option<&'static str>,
}

/// The model providers.
pub(super) const PROVIDERS: UserKind = UserKind {
    noun: "provider",
    plural: "providers",
    base: "/admin/providers",
    nav: Nav::Providers,
    extra_removal: None,
};

/// The MCP servers.
pub(super) const MCP_SERVERS: UserKind = UserKind {
    noun: "MCP server",
    plural: "MCP servers",
    base: "/admin/mcp-servers",
    nav: Nav::McpServers,
    extra_removal: Some("Deletes the tokens its owner's users signed in with, if it has any."),
};

/// The channels.
pub(super) const CHANNELS: UserKind = UserKind {
    noun: "channel",
    plural: "channels",
    base: "/admin/channels",
    nav: Nav::Channels,
    extra_removal: Some(
        "Deletes the routes its owner made for it and the accounts they linked through it. It \
         disconnects from the chat service, and the account there isn't touched.",
    ),
};

impl UserKind {
    /// The address of the instance `name` of `owner` in the section's forms.
    fn path(&self, owner: &str, name: &str) -> String {
        format!("{}/users/{owner}/{name}", self.base)
    }
}

/// An instance in the section.
pub(super) struct Row {
    /// How the pages name the owner.
    pub(super) owner: String,
    pub(super) name: String,
    pub(super) plugin: String,
    pub(super) state: &'static str,
    pub(super) class: &'static str,
    pub(super) reason: Option<String>,
    /// Whether an admin disabled it, which the button then undoes.
    pub(super) admin_disabled: bool,
    /// The address its forms are under.
    pub(super) path: String,
    /// What links to the row.
    pub(super) anchor: String,
}

/// The section of an admin's list page: every user's instances of a kind.
pub(super) struct Section {
    pub(super) noun: &'static str,
    pub(super) plural: &'static str,
    pub(super) rows: Vec<Row>,
}

/// The state of an instance as a pill says it, and why it isn't running if the core has a reason
/// of its own: the plugin is missing, its owner is disabled, an admin disabled it. What a program
/// or a server said when it failed is left out, because an address in it can carry its owner's
/// token. The owner's page and the log have it.
fn state_of(status: &InstanceStatus) -> (&'static str, &'static str, Option<String>) {
    match status {
        InstanceStatus::Running => ("running", "ok", None),
        InstanceStatus::Starting => ("starting", "neutral", None),
        InstanceStatus::BackingOff { .. } => ("retrying", "warn", None),
        InstanceStatus::Failed(_) => ("failed", "warn", None),
        InstanceStatus::Disabled(why) => (
            "disabled",
            "warn",
            Some(why.clone()).filter(|why| !why.is_empty()),
        ),
    }
}

impl Section {
    /// A section with no instances, for a page that doesn't show it.
    pub(super) fn none(kind: &UserKind) -> Self {
        Self {
            noun: kind.noun,
            plural: kind.plural,
            rows: Vec::new(),
        }
    }

    /// The section for `views`, the instances users own, with owners named as `directory` has
    /// them.
    pub(super) fn of(kind: &UserKind, views: Vec<InstanceView>, directory: &UserDirectory) -> Self {
        let rows = views
            .into_iter()
            .filter_map(|view| {
                let owner = view.owner.as_ref()?;
                let (state, class, reason) = state_of(&view.status);
                Some(Row {
                    owner: owner_label(directory, Some(owner)),
                    path: kind.path(owner.as_str(), &view.name),
                    anchor: format!("user-instance-{owner}-{}", view.name),
                    name: view.name,
                    plugin: view.plugin,
                    state,
                    class,
                    reason,
                    admin_disabled: view.admin_disabled,
                })
            })
            .collect();
        Self {
            noun: kind.noun,
            plural: kind.plural,
            rows,
        }
    }
}

/// The state of the pages of one kind.
#[derive(Clone)]
struct Pages {
    app: WebApp,
    instances: Arc<dyn AdminInstances>,
    kind: &'static UserKind,
}

/// The routes of the section's forms for `instances`, to be nested under `/admin`. They are not
/// reachable except through an admin's session: every handler checks it.
pub(super) fn routes(
    app: &WebApp,
    instances: Arc<dyn AdminInstances>,
    kind: &'static UserKind,
) -> Router {
    let prefix = kind.base.trim_start_matches("/admin");
    let one = format!("{prefix}/users/{{owner}}/{{name}}");
    Router::new()
        .route(&format!("{one}/disable"), post(disable))
        .route(&format!("{one}/enable"), post(enable))
        .route(&format!("{one}/remove"), get(remove_page).post(remove))
        .with_state(Pages {
            app: app.clone(),
            instances,
            kind,
        })
        .route_layer(from_fn_with_state(app.clone(), super::login::authenticate))
        .route_layer(map_response(async |response: Response| no_store(response)))
}

/// The answer for a change that went wrong: 404 for an instance that is gone, the reason as a 409
/// for what the admin can act on, a logged 500 for anything else.
fn failed(kind: &UserKind, err: &InstanceError, title: &str) -> Response {
    match err {
        InstanceError::NotFound => error_page(
            StatusCode::NOT_FOUND,
            &format!("No such {}", kind.noun),
            &format!(
                "That {} no longer exists. Its owner may have removed it. Go back to the list of {}.",
                kind.noun, kind.plural
            ),
        ),
        InstanceError::Refused { reason } => error_page(StatusCode::CONFLICT, title, reason),
        err if err.is_invalid_input() => error_page(StatusCode::CONFLICT, title, &err.to_string()),
        err => {
            error!(error = %err, kind = kind.plural, "an admin's change to a user's instance failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                &format!(
                    "Doozers couldn't change the {}. The error is in its log.",
                    kind.noun
                ),
            )
        }
    }
}

/// The owner a path names, or the page that says there is none.
fn owner_of(kind: &UserKind, owner: &str) -> Result<UserId, Box<Response>> {
    UserId::new(owner).map_err(|_| Box::new(failed(kind, &InstanceError::NotFound, "")))
}

/// What a POST needs before it changes anything: an admin, and the CSRF token.
fn guard(
    user: &WebUser,
    headers: &HeaderMap,
    posted: &HashMap<String, String>,
) -> Result<(), Box<Response>> {
    if !may_administer(user) {
        return Err(Box::new(forbidden()));
    }
    check_csrf(user, headers, posted.get("csrf").map(String::as_str))
        .map_err(|rejected| Box::new(rejected.into_response()))
}

/// `POST /admin/<kind>/users/<owner>/<name>/disable` (CSRF-checked): stops the instance and keeps
/// it stopped, then 303 to the list. Its owner sees why, and can't start it again.
async fn disable(
    State(pages): State<Pages>,
    user: WebUser,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    change(&pages, &user, &headers, &owner, &name, &posted, true).await
}

/// `POST /admin/<kind>/users/<owner>/<name>/enable` (CSRF-checked): lets the instance start again,
/// and starts it, then 303 to the list.
async fn enable(
    State(pages): State<Pages>,
    user: WebUser,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    change(&pages, &user, &headers, &owner, &name, &posted, false).await
}

async fn change(
    pages: &Pages,
    user: &WebUser,
    headers: &HeaderMap,
    owner: &str,
    name: &str,
    posted: &HashMap<String, String>,
    disabled: bool,
) -> Response {
    if let Err(denied) = guard(user, headers, posted) {
        return *denied;
    }
    let owner = match owner_of(pages.kind, owner) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let title = if disabled {
        "Not disabled"
    } else {
        "Not enabled"
    };
    match pages
        .instances
        .set_admin_disabled(&owner, name, disabled)
        .await
    {
        Ok(_) => {
            info!(
                admin = %user.user, kind = pages.kind.plural, %owner, instance = name, disabled,
                "an admin changed whether a user's instance runs"
            );
            Redirect::to(&format!("{}#{SECTION_ID}", pages.kind.base)).into_response()
        }
        Err(err) => failed(pages.kind, &err, title),
    }
}

#[derive(Template)]
#[template(path = "web/admin_user_instance_remove.html")]
struct RemovePage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    noun: &'static str,
    plural: &'static str,
    /// Where the form posts.
    path: String,
    owner: String,
    name: String,
    plugin: String,
    extra: Option<&'static str>,
}

/// `GET /admin/<kind>/users/<owner>/<name>/remove`: what deleting does, and the button. Nothing
/// happens until the form is posted.
async fn remove_page(
    State(pages): State<Pages>,
    user: WebUser,
    Path((owner, name)): Path<(String, String)>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let owner = match owner_of(pages.kind, &owner) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let view = match pages.instances.get_user_instance(&owner, &name).await {
        Ok(view) => view,
        Err(err) => return failed(pages.kind, &err, "Not removed"),
    };
    let directory = pages.app.inner.channel.users().get();
    http::render(&RemovePage {
        shell: Shell::new(&user, pages.kind.nav),
        csrf: &user.csrf,
        base: pages.kind.base,
        noun: pages.kind.noun,
        plural: pages.kind.plural,
        path: pages.kind.path(owner.as_str(), &view.name),
        owner: owner_label(&directory, Some(&owner)),
        plugin: view.plugin,
        name: view.name,
        extra: pages.kind.extra_removal,
    })
}

/// `POST /admin/<kind>/users/<owner>/<name>/remove` (CSRF-checked): removes the instance as its
/// owner's Remove does, then 303 to the list.
async fn remove(
    State(pages): State<Pages>,
    user: WebUser,
    headers: HeaderMap,
    Path((owner, name)): Path<(String, String)>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = guard(&user, &headers, &posted) {
        return *denied;
    }
    let owner = match owner_of(pages.kind, &owner) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    match pages.instances.remove_user_instance(&owner, &name).await {
        Ok(()) => {
            info!(
                admin = %user.user, kind = pages.kind.plural, %owner, instance = name,
                "an admin removed a user's instance"
            );
            Redirect::to(&format!("{}#{SECTION_ID}", pages.kind.base)).into_response()
        }
        Err(err) => failed(pages.kind, &err, "Not removed"),
    }
}

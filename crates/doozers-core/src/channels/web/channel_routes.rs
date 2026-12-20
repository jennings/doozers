//! The route pages of a user's own channel: the owner's ordered routes for it, and the forms that
//! add, edit, remove, and move them while the core runs. Next to the Channels pages
//! (`channel_instances.rs`) and the admin's route pages (`routes.rs`), and like them: behind the
//! login, every answer `no-store`, every change a CSRF-checked form post. A change is made by
//! [`Routes::of`], which validates it, stores it, and gives the router the new list, so it applies
//! to the next inbound message.
//!
//! The routes of a channel are the owner's alone: the channel is found through
//! [`InstanceManager::owned_by`], so another user's channel is a 404 here, and [`Routes::of`] only
//! ever reads and changes the routes that name that one channel. A route here names a global agent
//! or one of the owner's own agents, and no channel: it is for the channel of the page.
//!
//! Nothing here is secret: a route holds a conversation id and an agent id, all escaped by the
//! templates.

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_store::RouteId;
use serde::Deserialize;
use tracing::error;

use super::auth::{WebUser, check_csrf};
use super::pages::{WebApp, agent_label, error_page, no_store};
use super::shell::{Nav, Shell};
use crate::config::InstanceName;
use crate::http::{self, RouterBuilder};
use crate::instances::{InstanceError, InstanceHost, InstanceManager};
use crate::routes::{RouteError, RouteSpec, RouteView, Routes};

/// The route pages' state.
struct RoutePages<H: InstanceHost> {
    app: WebApp,
    manager: Arc<InstanceManager<H>>,
    routes: Arc<Routes>,
}

impl<H: InstanceHost> Clone for RoutePages<H> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            manager: self.manager.clone(),
            routes: self.routes.clone(),
        }
    }
}

/// Adds the route pages of a user's channels to `builder`: `/channels/<name>/routes` and the pages
/// below it.
pub(super) fn install<H: InstanceHost>(
    app: &WebApp,
    builder: RouterBuilder,
    manager: Arc<InstanceManager<H>>,
    routes: Arc<Routes>,
) -> RouterBuilder {
    let auth = from_fn_with_state(app.clone(), super::login::authenticate);
    builder.merge(
        Router::new()
            .route(
                "/channels/{name}/routes",
                get(list_page::<H>).post(create::<H>),
            )
            .route("/channels/{name}/routes/new", get(new_page::<H>))
            .route("/channels/{name}/routes/{id}", post(update::<H>))
            .route("/channels/{name}/routes/{id}/edit", get(edit_page::<H>))
            .route("/channels/{name}/routes/{id}/remove", post(remove::<H>))
            .route("/channels/{name}/routes/{id}/move", post(move_route::<H>))
            .with_state(RoutePages {
                app: app.clone(),
                manager,
                routes,
            })
            .route_layer(auth)
            .route_layer(map_response(async |response: Response| no_store(response))),
    )
}

/// The user's channel a page is about, and what its routes are called in the core.
struct Mine {
    name: String,
    key: InstanceName,
}

/// The channel `name` of `user`, or the page for why there is none: a 404 for a channel that
/// doesn't exist or isn't theirs.
async fn channel_of<H: InstanceHost>(
    pages: &RoutePages<H>,
    user: &WebUser,
    name: &str,
) -> Result<Mine, Box<Response>> {
    let view = match pages.manager.owned_by(&user.user).get(name).await {
        Ok(view) => view,
        Err(InstanceError::NotFound) => {
            return Err(Box::new(error_page(
                StatusCode::NOT_FOUND,
                "No such channel",
                "That channel no longer exists. It may have been removed on another page. Go back to the list of channels.",
            )));
        }
        Err(err) => {
            error!(error = %err, "reading a user's channel failed");
            return Err(Box::new(internal()));
        }
    };
    match InstanceName::new(view.name.clone()) {
        Ok(own) => Ok(Mine {
            key: InstanceName::owned(&user.user, &own),
            name: view.name,
        }),
        Err(reason) => {
            error!(%reason, "a user's channel has a name that isn't valid");
            Err(Box::new(internal()))
        }
    }
}

fn internal() -> Response {
    error_page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong",
        "Doozers couldn't use its routes. The error is in its log.",
    )
}

/// The answer to a failed change, or read: the message for what the owner can fix, a logged 500
/// for anything else.
fn failed(err: &RouteError, title: &str) -> Response {
    match err {
        RouteError::NotFound => error_page(
            StatusCode::NOT_FOUND,
            "No such route",
            "That route no longer exists. It may have been removed on another page. Reload the list.",
        ),
        err if err.is_invalid_input() => error_page(StatusCode::CONFLICT, title, &err.to_string()),
        err => {
            error!(error = %err, "changing a user's routes failed");
            internal()
        }
    }
}

/// A route in the list.
struct RouteRow {
    id: i64,
    position: usize,
    kind: Option<&'static str>,
    conversation: Option<String>,
    agent_label: String,
    /// The page of the agent, if it is one of the user's own: they can't open a global agent's.
    agent_href: Option<String>,
    problems: Vec<String>,
    first: bool,
    last: bool,
}

#[derive(Template)]
#[template(path = "web/channel_routes.html")]
struct RoutesPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: String,
    name: &'a str,
    routes: Vec<RouteRow>,
}

fn rows(
    views: Vec<RouteView>,
    pages: &RoutePages<impl InstanceHost>,
    user: &WebUser,
) -> Vec<RouteRow> {
    let config = pages.routes.config().get();
    let last = views.len().saturating_sub(1);
    views
        .into_iter()
        .enumerate()
        .map(|(i, view)| {
            let own = config
                .agents
                .get(&view.route.agent)
                .is_some_and(|agent| agent.owner.as_ref() == Some(&user.user));
            RouteRow {
                id: view.id.get(),
                position: view.position,
                kind: view.route.kind.map(crate::routes::kind_name),
                conversation: view.route.conversation.clone(),
                agent_label: agent_label(&config, &view.route.agent),
                agent_href: own.then(|| format!("/agents/{}", view.route.agent)),
                problems: view.problems,
                first: i == 0,
                last: i == last,
            }
        })
        .collect()
}

fn base_of(channel: &Mine) -> String {
    format!("/channels/{}/routes", channel.name)
}

/// `GET /channels/<name>/routes`: the channel's routes in order with their actions, and what's
/// wrong with any of them.
async fn list_page<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    let views = match pages.routes.of(&channel.key).view().await {
        Ok(views) => views,
        Err(err) => return failed(&err, "Routes unavailable"),
    };
    http::render(&RoutesPage {
        shell: Shell::new(&user, Nav::MyChannels),
        csrf: &user.csrf,
        base: base_of(&channel),
        name: &channel.name,
        routes: rows(views, &pages, &user),
    })
}

/// One `<option>`.
struct Choice {
    value: String,
    label: String,
    selected: bool,
}

#[derive(Template)]
#[template(path = "web/channel_route_form.html")]
struct RouteFormPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: String,
    name: &'a str,
    title: &'a str,
    action: String,
    submit: &'a str,
    error: Option<String>,
    conversation: &'a str,
    kinds: Vec<Choice>,
    agents: Vec<Choice>,
    /// Where to put a new route; empty when editing.
    befores: Vec<Choice>,
}

/// The form's fields, as posted (and shown again after an error).
#[derive(Debug, Default, Deserialize)]
struct RouteForm {
    #[serde(default)]
    csrf: Option<String>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    conversation: String,
    #[serde(default)]
    agent: String,
    /// The route to insert before, by id; empty for the end.
    #[serde(default)]
    before: String,
}

impl RouteForm {
    /// The rule the form says. The channel is the page's, whatever is posted.
    fn spec(&self) -> RouteSpec {
        RouteSpec {
            channel: String::new(),
            kind: self.kind.clone(),
            conversation: self.conversation.clone(),
            agent: self.agent.clone(),
        }
    }
}

/// `value` among `known`, plus `value` itself if it isn't there (a route whose agent is gone keeps
/// showing it), as the selected one.
fn choices(known: Vec<(String, String)>, value: &str, extra_label: &str) -> Vec<Choice> {
    let mut out: Vec<Choice> = known
        .into_iter()
        .map(|(v, label)| Choice {
            selected: v == value,
            value: v,
            label,
        })
        .collect();
    if !value.is_empty() && !out.iter().any(|c| c.value == value) {
        out.push(Choice {
            value: value.to_owned(),
            label: format!("{value} ({extra_label})"),
            selected: true,
        });
    }
    out
}

/// The form for `form`. `editing` is the route being edited, if any; otherwise the form adds one,
/// and offers positions.
async fn render_form<H: InstanceHost>(
    pages: &RoutePages<H>,
    user: &WebUser,
    channel: &Mine,
    form: &RouteForm,
    editing: Option<RouteId>,
    error: Option<String>,
) -> Response {
    let config = pages.routes.config().get();
    let kinds = vec![
        ("".to_owned(), "Any kind".to_owned()),
        ("direct".to_owned(), "Direct".to_owned()),
        ("group".to_owned(), "Group".to_owned()),
    ];
    let mut agents = Vec::new();
    if form.agent.is_empty() {
        agents.push((String::new(), "Choose an agent".to_owned()));
    }
    // A user's channel serves its owner alone: any global agent, and the owner's own.
    agents.extend(
        config
            .agents
            .values()
            .filter(|agent| agent.usable_by(&user.user))
            .map(|agent| {
                let label = agent_label(&config, &agent.id);
                let label = if agent.is_global() {
                    label
                } else {
                    format!("{label} (yours)")
                };
                (agent.id.to_string(), label)
            }),
    );
    let befores = if editing.is_some() {
        Vec::new()
    } else {
        let mut befores = vec![Choice {
            value: String::new(),
            label: "At the end, after every route".to_owned(),
            selected: form.before.is_empty(),
        }];
        match pages.routes.of(&channel.key).view().await {
            Ok(views) => befores.extend(views.iter().map(|view| Choice {
                value: view.id.to_string(),
                label: format!("Before route {} ({})", view.position, view.route.criteria()),
                selected: view.id.to_string() == form.before,
            })),
            Err(err) => return failed(&err, "Routes unavailable"),
        }
        befores
    };
    let base = base_of(channel);
    let (title, action, submit) = match editing {
        Some(id) => ("Edit route", format!("{base}/{id}"), "Save"),
        None => ("New route", base.clone(), "Add"),
    };
    http::render(&RouteFormPage {
        shell: Shell::new(user, Nav::MyChannels),
        csrf: &user.csrf,
        base,
        name: &channel.name,
        title,
        action,
        submit,
        error,
        conversation: &form.conversation,
        kinds: choices(kinds, &form.kind, "unknown"),
        agents: choices(agents, &form.agent, "no such agent"),
        befores,
    })
}

/// `GET /channels/<name>/routes/new`: the form.
async fn new_page<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    render_form(&pages, &user, &channel, &RouteForm::default(), None, None).await
}

/// The route id in a path or a form, if it is one.
fn route_id(id: &str) -> Option<RouteId> {
    id.parse().ok().map(RouteId::new)
}

/// The 404 page for a path that isn't a route id.
fn no_such_route() -> Response {
    error_page(
        StatusCode::NOT_FOUND,
        "No such route",
        "That route doesn't exist. Go back to the list.",
    )
}

/// `GET /channels/<name>/routes/<id>/edit`: the form, filled in with the route.
async fn edit_page<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    Path((name, id)): Path<(String, String)>,
) -> Response {
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    let Some(id) = route_id(&id) else {
        return no_such_route();
    };
    let views = match pages.routes.of(&channel.key).view().await {
        Ok(views) => views,
        Err(err) => return failed(&err, "Routes unavailable"),
    };
    let Some(view) = views.iter().find(|view| view.id == id) else {
        return failed(&RouteError::NotFound, "");
    };
    let spec = RouteSpec::of(&view.route);
    let form = RouteForm {
        kind: spec.kind,
        conversation: spec.conversation,
        agent: spec.agent,
        ..RouteForm::default()
    };
    render_form(&pages, &user, &channel, &form, Some(id), None).await
}

/// Shows `form` again with the problem: 400 for an invalid value, 409 for a route that couldn't
/// be used or would hide one. Anything else is [`failed`].
async fn form_error<H: InstanceHost>(
    pages: &RoutePages<H>,
    user: &WebUser,
    channel: &Mine,
    form: &RouteForm,
    editing: Option<RouteId>,
    err: RouteError,
) -> Response {
    if !err.is_invalid_input() {
        return failed(&err, "");
    }
    let status = match err {
        RouteError::Invalid { .. } => StatusCode::BAD_REQUEST,
        _ => StatusCode::CONFLICT,
    };
    let mut response =
        render_form(pages, user, channel, form, editing, Some(err.to_string())).await;
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

/// `POST /channels/<name>/routes` (CSRF-checked): adds the route, then 303 to the list. An invalid
/// form is shown again with the problem; nothing is stored.
async fn create<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(form): Form<RouteForm>,
) -> Response {
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    let before = match form.before.trim() {
        "" => None,
        id => match route_id(id) {
            Some(id) => Some(id),
            None => return failed(&RouteError::NotFound, ""),
        },
    };
    match pages
        .routes
        .of(&channel.key)
        .add(&form.spec(), before)
        .await
    {
        Ok(id) => Redirect::to(&format!("{}#route-{id}", base_of(&channel))).into_response(),
        Err(err) => form_error(&pages, &user, &channel, &form, None, err).await,
    }
}

/// `POST /channels/<name>/routes/<id>` (CSRF-checked): replaces the route's rule, keeping its
/// place.
async fn update<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    headers: HeaderMap,
    Path((name, id)): Path<(String, String)>,
    Form(form): Form<RouteForm>,
) -> Response {
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    let Some(id) = route_id(&id) else {
        return no_such_route();
    };
    match pages.routes.of(&channel.key).update(id, &form.spec()).await {
        Ok(()) => Redirect::to(&format!("{}#route-{id}", base_of(&channel))).into_response(),
        Err(err) => form_error(&pages, &user, &channel, &form, Some(id), err).await,
    }
}

/// The fields of the one-button forms.
#[derive(Debug, Default, Deserialize)]
struct ActionForm {
    #[serde(default)]
    csrf: Option<String>,
    #[serde(default)]
    direction: String,
}

/// `POST /channels/<name>/routes/<id>/remove` (CSRF-checked): removes the route, then 303 to the
/// list.
async fn remove<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    headers: HeaderMap,
    Path((name, id)): Path<(String, String)>,
    Form(form): Form<ActionForm>,
) -> Response {
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    let Some(id) = route_id(&id) else {
        return no_such_route();
    };
    match pages.routes.of(&channel.key).remove(id).await {
        Ok(()) => Redirect::to(&base_of(&channel)).into_response(),
        Err(err) => failed(&err, "Route not removed"),
    }
}

/// `POST /channels/<name>/routes/<id>/move` (CSRF-checked, `direction` is `up` or `down`): moves
/// the route one place, then 303 to the list. A move that would hide a route is refused with the
/// reason.
async fn move_route<H: InstanceHost>(
    State(pages): State<RoutePages<H>>,
    user: WebUser,
    headers: HeaderMap,
    Path((name, id)): Path<(String, String)>,
    Form(form): Form<ActionForm>,
) -> Response {
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let channel = match channel_of(&pages, &user, &name).await {
        Ok(channel) => channel,
        Err(response) => return *response,
    };
    let Some(id) = route_id(&id) else {
        return no_such_route();
    };
    let up = match form.direction.as_str() {
        "up" => true,
        "down" => false,
        _ => {
            return error_page(
                StatusCode::BAD_REQUEST,
                "Route not moved",
                "Say whether to move the route up or down.",
            );
        }
    };
    match pages.routes.of(&channel.key).move_route(id, up).await {
        Ok(()) => Redirect::to(&format!("{}#route-{id}", base_of(&channel))).into_response(),
        Err(err) => failed(&err, "Route not moved"),
    }
}

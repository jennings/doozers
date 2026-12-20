//! The MCP server pages: every toolset instance, one instance's settings and tools, and the forms
//! that add, edit, rename, restart, and remove one while the core runs. Next to the Providers pages
//! (`providers.rs`), and like them: behind the login, admins only, every answer `no-store`, every
//! change a CSRF-checked form post.
//!
//! A toolset is an instance of a plugin of the toolset kind: the built-in `mcp` (a remote MCP
//! server) or a stdio `[toolset.<name>]` table of `doozers.toml`. A change is made by the
//! [`InstanceManager`] over the [`ToolsetInstanceHost`], which validates it, stores it, and
//! starts, replaces, or stops the server. The forms are built from the plugin's settings fields by
//! [`instance_form`](super::instance_form): each instance of a stdio plugin has the plugin's
//! fields (its environment variables) filled in on its own. What the pages say about an instance's
//! state and tool count comes from the admin service, as it does on the plugins page. The tools
//! listed on an instance's page are the ones new conversations get now.
//!
//! No page shows a secret value. A bearer token, a basic authentication password, an OAuth client
//! secret, or a secret field of a stdio plugin is typed into a write-only box, which the manager
//! stores in the secret store; the pages only say whether one is stored, and an edit that leaves
//! the box blank keeps it. A server with OAuth signs each user in on the Connections page
//! (`connections.rs`); its page shows the callback URL to register with the server.
//!
//! An instance that doesn't run (its plugin was removed from `doozers.toml`, or its settings
//! stopped validating) is listed as disabled with the reason, keeps its values, and can be
//! restarted, renamed, or removed. It can't be edited while its plugin is missing, because there
//! are no fields to build the form from.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_proto::admin::v1 as pb;
use doozers_proto::admin::v1::admin_service_server::AdminService as AdminRpc;
use doozers_types::{Timestamp, UserId};
use serde_json::Value;
use tonic::Request;
use tracing::error;

use super::WebChannel;
use super::admin::{PluginRow, call_failed, forbidden, may_administer, plugin_row};
use super::auth::{WebUser, check_csrf};
use super::connections::callback_path;
use super::instance_form::{self, FieldError, FormView, KindLabels};
use super::pages::{WebApp, agent_label, error_page, no_store};
use super::providers::{Setting, settings_of};
use super::shell::{Nav, Shell};
use super::times::{TimeView, Times};
use crate::config::{Config, LiveConfig, MCP_TOOLSET};
use crate::http::{self, RouterBuilder};
use crate::instances::{
    AgentRewritten, InstanceError, InstanceManager, InstanceStatus, InstanceView, Settings,
};
use crate::registry::{Registry, ToolTarget};
use crate::toolsets::{NotImported, ToolsetInstanceHost};

type Manager = InstanceManager<ToolsetInstanceHost>;

/// The MCP server pages' state.
#[derive(Clone)]
struct ToolsetPages {
    app: WebApp,
    manager: Arc<Manager>,
    admin: Arc<dyn AdminRpc>,
    registry: Arc<Registry>,
    config: LiveConfig,
    channel: Arc<WebChannel>,
    /// The stored servers this start couldn't import, and why.
    not_imported: Arc<Vec<NotImported>>,
}

impl ToolsetPages {
    /// The toolsets the admin service reports, by instance name.
    async fn plugins(&self, times: &Times) -> Result<HashMap<String, PluginRow>, Box<Response>> {
        match self
            .admin
            .list_plugins(Request::new(pb::ListPluginsRequest {}))
            .await
        {
            Ok(listed) => Ok(listed
                .get_ref()
                .plugins
                .iter()
                .filter(|plugin| plugin.kind() == pb::InstanceKind::Toolset)
                .map(|plugin| (plugin.instance.clone(), plugin_row(plugin, times)))
                .collect()),
            Err(status) => Err(Box::new(call_failed(
                "ListPlugins",
                "MCP servers unavailable",
                &status,
            ))),
        }
    }
}

impl WebApp {
    /// Adds the MCP server pages to `builder`, changing toolset instances with `manager`, behind
    /// the same authentication middleware as the chat pages. `admin` (in `doozers serve`, the
    /// [`AdminService`](crate::admin::AdminService)) says how each instance is doing, and
    /// `registry` holds the tools new conversations get. The pages read this app's running
    /// configuration, which should be the one `manager` renames the agents' tool globs in. Every
    /// answer on these routes is `no-store`. `not_imported` are the stored MCP servers that the
    /// start couldn't turn into instances: the list page shows each with why.
    pub fn install_toolsets(
        &self,
        builder: RouterBuilder,
        manager: Arc<InstanceManager<ToolsetInstanceHost>>,
        admin: Arc<dyn AdminRpc>,
        registry: Arc<Registry>,
        not_imported: Vec<NotImported>,
    ) -> RouterBuilder {
        let auth = from_fn_with_state(self.clone(), super::login::authenticate);
        let pages = ToolsetPages {
            app: self.clone(),
            manager,
            admin,
            registry,
            config: self.inner.agents.clone(),
            channel: self.inner.channel.clone(),
            not_imported: Arc::new(not_imported),
        };
        builder.merge(
            Router::new()
                .route("/admin/mcp-servers", get(list_page).post(create))
                .route("/admin/mcp-servers/new", get(new_page))
                .route("/admin/mcp-servers/{name}", get(detail_page))
                .route(
                    "/admin/mcp-servers/{name}/edit",
                    get(edit_page).post(update),
                )
                .route(
                    "/admin/mcp-servers/{name}/rename",
                    get(rename_page).post(rename),
                )
                .route(
                    "/admin/mcp-servers/{name}/remove",
                    get(remove_page).post(remove),
                )
                .route("/admin/mcp-servers/{name}/restart", post(restart))
                .with_state(pages)
                .route_layer(auth)
                .route_layer(map_response(async |response: Response| no_store(response))),
        )
    }
}

/// The page for a failed read, or a change that has no form to show: 404 for an instance that is
/// gone, the reason as a 409 for what the admin can act on, a logged 500 for anything else.
fn failed(err: &InstanceError, title: &str) -> Response {
    match err {
        InstanceError::NotFound => error_page(
            StatusCode::NOT_FOUND,
            "No such MCP server",
            "That MCP server no longer exists. It may have been removed on another page. Go back to the list of MCP servers.",
        ),
        err if err.is_invalid_input() => error_page(StatusCode::CONFLICT, title, &err.to_string()),
        err => {
            error!(error = %err, "changing the toolsets failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "Doozers couldn't use its MCP servers. The error is in its log.",
            )
        }
    }
}

/// How an instance is doing: the word and the pill's class, what the admin service says about
/// its supervision, and its last error. A disabled instance isn't supervised, so the reason it
/// was disabled is what is shown.
struct Standing {
    state: String,
    class: &'static str,
    plugin: Option<PluginRow>,
    error: Option<String>,
}

fn standing(status: &InstanceStatus, plugin: Option<PluginRow>) -> Standing {
    if let InstanceStatus::Disabled(reason) = status {
        return Standing {
            state: "disabled".to_owned(),
            class: "warn",
            plugin: None,
            error: Some(reason.clone()),
        };
    }
    match plugin {
        Some(plugin) => Standing {
            state: plugin.state_word.to_owned(),
            class: plugin.class,
            error: plugin.error.clone(),
            plugin: Some(plugin),
        },
        None => Standing {
            state: "unknown".to_owned(),
            class: "unknown",
            plugin: None,
            error: None,
        },
    }
}

/// An instance in the list.
struct ToolsetRow {
    name: String,
    plugin: String,
    state: String,
    class: &'static str,
    tools: Option<u32>,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "web/admin_toolsets.html")]
struct ToolsetsPage {
    shell: Shell,
    toolsets: Vec<ToolsetRow>,
    not_imported: Vec<NotImported>,
}

/// `GET /admin/mcp-servers`: every instance with its plugin, its state, its tool count, and its
/// last error or the reason it is disabled.
async fn list_page(State(pages): State<ToolsetPages>, user: WebUser) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let views = match pages.manager.list().await {
        Ok(views) => views,
        Err(err) => return failed(&err, "MCP servers unavailable"),
    };
    let times = pages.app.times(&user.user);
    let mut plugins = match pages.plugins(&times).await {
        Ok(plugins) => plugins,
        Err(response) => return *response,
    };
    let toolsets = views
        .into_iter()
        .map(|view| {
            let standing = standing(&view.status, plugins.remove(&view.name));
            ToolsetRow {
                tools: standing.plugin.as_ref().and_then(|plugin| plugin.tools),
                name: view.name,
                plugin: view.plugin,
                state: standing.state,
                class: standing.class,
                error: standing.error,
            }
        })
        .collect();
    http::render(&ToolsetsPage {
        shell: Shell::new(&user, Nav::McpServers),
        toolsets,
        not_imported: pages.not_imported.as_ref().clone(),
    })
}

/// A tool in the instance's tool list.
struct ToolRow {
    name: String,
    description: String,
}

/// The tools `user`'s new conversations get from the instance `name`, by name.
async fn tools_of(registry: &Registry, user: &UserId, name: &str) -> Vec<ToolRow> {
    registry
        .tools_for(Some(user))
        .await
        .tools()
        .iter()
        .filter(|tool| {
            matches!(&tool.target, ToolTarget::Toolset { instance, .. } if instance.as_str() == name)
        })
        .map(|tool| ToolRow {
            name: tool.spec.name.clone(),
            description: tool.spec.description.clone(),
        })
        .collect()
}

/// Whether the instance signs each user in: it is of the `mcp` plugin and its authentication is
/// OAuth.
fn signs_in(view: &InstanceView) -> bool {
    view.plugin.eq_ignore_ascii_case(MCP_TOOLSET)
        && view.settings.get("auth_method").and_then(Value::as_str) == Some("oauth")
}

#[derive(Template)]
#[template(path = "web/admin_toolset.html")]
struct ToolsetPage<'a> {
    shell: Shell,
    csrf: &'a str,
    name: String,
    plugin: String,
    created: TimeView,
    updated: TimeView,
    state: String,
    class: &'static str,
    running: Option<PluginRow>,
    error: Option<String>,
    disabled: Option<String>,
    settings: Vec<Setting>,
    /// The sign-in callback URL to register with the server, if it signs users in.
    callback: Option<String>,
    tools: Vec<ToolRow>,
}

/// `GET /admin/mcp-servers/<name>`: the settings (a secret only as stored or not), how it is
/// doing, the tools it offers now with their descriptions, and the buttons.
async fn detail_page(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let view = match pages.manager.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "MCP server unavailable"),
    };
    let times = pages.app.times(&user.user);
    let mut plugins = match pages.plugins(&times).await {
        Ok(plugins) => plugins,
        Err(response) => return *response,
    };
    let standing = standing(&view.status, plugins.remove(&view.name));
    let callback = signs_in(&view)
        .then(|| format!("{}{}", pages.channel.link_base(), callback_path(&view.name)));
    let tools = tools_of(&pages.registry, &user.user, &view.name).await;
    http::render(&ToolsetPage {
        shell: Shell::new(&user, Nav::McpServers),
        csrf: &user.csrf,
        settings: settings_of(&view),
        created: times.show(view.created_at),
        updated: times.show(view.updated_at),
        disabled: match &view.status {
            InstanceStatus::Disabled(reason) => Some(reason.clone()),
            InstanceStatus::Running => None,
        },
        tools,
        name: view.name,
        plugin: view.plugin,
        state: standing.state,
        class: standing.class,
        running: standing.plugin,
        error: standing.error,
        callback,
    })
}

/// A plugin to pick on the page that adds an instance.
struct PluginChoice {
    name: String,
    selected: bool,
    /// Why it can't be used, if it can't.
    unavailable: Option<String>,
}

#[derive(Template)]
#[template(path = "web/admin_toolset_new.html")]
struct PickPage {
    shell: Shell,
    plugins: Vec<PluginChoice>,
}

/// What is wrong with a posted form, and the status that says so.
struct Problem {
    status: StatusCode,
    message: String,
    stale: bool,
}

impl Problem {
    fn invalid(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message,
            stale: false,
        }
    }

    /// What the manager refused, if the form can show it. `None` for the rest, which [`failed`]
    /// answers.
    fn of(err: &InstanceError) -> Option<Self> {
        let status = match err {
            InstanceError::Invalid { .. } => StatusCode::BAD_REQUEST,
            InstanceError::Exists | InstanceError::Stale => StatusCode::CONFLICT,
            _ => return None,
        };
        Some(Self {
            status,
            message: err.to_string(),
            stale: matches!(err, InstanceError::Stale),
        })
    }
}

/// What the MCP server pages say on the form that adds or edits an instance.
const KIND: KindLabels = KindLabels {
    nav: Nav::McpServers,
    plural: "MCP servers",
    path: "/admin/mcp-servers",
    noun: "MCP server",
    new_title: "New MCP server",
    name_help_new: "Letters, digits, and <code>-</code>, such as <code>search</code>. It is the prefix of the server's tools (<code>search__query</code>). It can't be <code>new</code>.",
    name_help_edit: "The name can't be changed here. It is the prefix of the MCP server's tools (<code>{name}__&lt;tool&gt;</code>).",
};

/// What the form is shown as: the values, and what is wrong with them.
struct FormState {
    name: String,
    plugin: String,
    updated_at: String,
    fields: Vec<instance_form::FieldView>,
    problem: Option<Problem>,
    notice: Option<String>,
}

/// The authentication method that uses the setting `key` of an `mcp` instance, if one does.
fn method_of(key: &str) -> Option<&'static str> {
    match key {
        "bearer_token" => Some("bearer"),
        _ if key.starts_with("basic.") => Some("basic"),
        _ if key.starts_with("oauth.") => Some("oauth"),
        _ => None,
    }
}

fn render_form(user: &WebUser, editing: bool, state: FormState) -> Response {
    let mut fields = state.fields;
    if state.plugin.eq_ignore_ascii_case(MCP_TOOLSET) {
        // Only the chosen authentication method's settings are shown, and submitted.
        for field in &mut fields {
            field.show_when =
                method_of(&field.key).map(|method| format!("field-auth_method={method}"));
        }
    }
    instance_form::render(
        user,
        &KIND,
        editing,
        FormView {
            name: state.name,
            plugin: state.plugin,
            updated_at: state.updated_at,
            fields,
            extra: None,
            stale: state.problem.as_ref().is_some_and(|problem| problem.stale),
            problem: state
                .problem
                .map(|problem| (problem.status, problem.message)),
            notice: state.notice,
        },
    )
}

/// `GET /admin/mcp-servers/new`: the plugin to choose, or with `?plugin=` the form for one, blank.
async fn new_page(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let manager = &pages.manager;
    if let Some(plugin) = query.get("plugin") {
        return match manager.fields(plugin) {
            Ok(fields) => render_form(
                &user,
                false,
                FormState {
                    name: String::new(),
                    plugin: plugin.clone(),
                    updated_at: String::new(),
                    fields: instance_form::from_settings(&fields, &Value::Null, &BTreeSet::new()),
                    problem: None,
                    notice: None,
                },
            ),
            Err(reason) => error_page(StatusCode::BAD_REQUEST, "No such plugin", &reason),
        };
    }
    let plugins = manager
        .plugins()
        .into_iter()
        .map(|name| PluginChoice {
            selected: name == MCP_TOOLSET,
            unavailable: manager.fields(&name).err(),
            name,
        })
        .collect();
    http::render(&PickPage {
        shell: Shell::new(&user, Nav::McpServers),
        plugins,
    })
}

/// What a posted form makes of the settings of an instance of `plugin`, or the form shown again
/// with the problems.
fn read_form(
    pages: &ToolsetPages,
    plugin: &str,
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
) -> Result<Settings, Box<FormState>> {
    let fields = match pages.manager.fields(plugin) {
        Ok(fields) => fields,
        Err(reason) => {
            return Err(Box::new(FormState {
                name: String::new(),
                plugin: plugin.to_owned(),
                updated_at: String::new(),
                fields: Vec::new(),
                problem: Some(Problem::invalid(reason)),
                notice: None,
            }));
        }
    };
    match instance_form::parse(&fields, posted) {
        Ok(values) => Ok(Settings {
            values,
            clear: instance_form::cleared(&fields, posted),
        }),
        Err(errors) => {
            let message = errors
                .iter()
                .map(|error| format!("{}: {}", error.key, error.reason))
                .collect::<Vec<_>>()
                .join("; ");
            Err(Box::new(FormState {
                name: posted.get("name").cloned().unwrap_or_default(),
                plugin: plugin.to_owned(),
                updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
                fields: instance_form::from_posted(&fields, posted, stored, &errors),
                problem: Some(Problem::invalid(message)),
                notice: None,
            }))
        }
    }
}

/// The form shown again after the manager refused `err`, with what was posted.
fn refused(
    pages: &ToolsetPages,
    plugin: &str,
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
    err: &InstanceError,
) -> Option<FormState> {
    let problem = Problem::of(err)?;
    let fields = pages.manager.fields(plugin).unwrap_or_default();
    let key_errors: Vec<FieldError> = match err {
        InstanceError::Invalid { key, reason } => instance_form::error_of(key, reason),
        _ => Vec::new(),
    };
    Some(FormState {
        name: posted.get("name").cloned().unwrap_or_default(),
        plugin: plugin.to_owned(),
        updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
        fields: instance_form::from_posted(&fields, posted, stored, &key_errors),
        problem: Some(problem),
        notice: None,
    })
}

/// `POST /admin/mcp-servers` (CSRF-checked): adds the instance, then 303 to its page. A form that
/// isn't valid is shown again with the key and the reason; nothing is stored.
async fn create(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    headers: HeaderMap,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let plugin = posted
        .get("plugin")
        .map_or("", |plugin| plugin.trim())
        .to_owned();
    let name = posted.get("name").map_or("", |name| name.trim()).to_owned();
    let settings = match read_form(&pages, &plugin, &posted, &BTreeSet::new()) {
        Ok(read) => read,
        Err(state) => return render_form(&user, false, *state),
    };
    match pages.manager.add(&plugin, &name, settings).await {
        Ok(view) => Redirect::to(&format!("/admin/mcp-servers/{}", view.name)).into_response(),
        Err(err) => match refused(&pages, &plugin, &posted, &BTreeSet::new(), &err) {
            Some(state) => render_form(&user, false, state),
            None => failed(&err, "MCP server not added"),
        },
    }
}

/// `GET /admin/mcp-servers/<name>/edit`: the form, filled in from the stored settings (a secret
/// only as stored), with the `updated_at` it was read at.
async fn edit_page(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let view = match pages.manager.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "MCP server not changed"),
    };
    if let InstanceStatus::Disabled(reason) = &view.status
        && view.fields.is_empty()
    {
        return error_page(
            StatusCode::CONFLICT,
            "MCP server not changed",
            &format!("It can't be edited until its plugin is back: {reason}"),
        );
    }
    let notice = match &view.status {
        InstanceStatus::Disabled(reason) => Some(format!(
            "This MCP server is disabled: {reason}. Saving starts it if the settings are valid."
        )),
        InstanceStatus::Running => None,
    };
    render_form(
        &user,
        true,
        FormState {
            fields: instance_form::from_settings(&view.fields, &view.settings, &view.secrets_set),
            name: view.name,
            plugin: view.plugin,
            updated_at: view.updated_at.to_string(),
            problem: None,
            notice,
        },
    )
}

/// `POST /admin/mcp-servers/<name>/edit` (CSRF-checked): replaces the settings and restarts the
/// instance with them, then 303 to its page. A form that isn't valid is shown again with the key
/// and the reason; one for an instance that changed since the form was loaded is a 409 with a
/// link to reload it.
async fn update(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(mut posted): Form<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let view = match pages.manager.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "MCP server not changed"),
    };
    posted.insert("name".to_owned(), view.name.clone());
    let expected = match posted.get("updated_at").map(|at| at.trim()) {
        None | Some("") => None,
        Some(at) => match at.parse::<Timestamp>() {
            Ok(at) => Some(at),
            Err(_) => {
                let state = FormState {
                    name: view.name.clone(),
                    plugin: view.plugin.clone(),
                    updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
                    fields: instance_form::from_posted(
                        &view.fields,
                        &posted,
                        &view.secrets_set,
                        &[],
                    ),
                    problem: Some(Problem::invalid(
                        "the form's updated_at isn't a time: reload the form".to_owned(),
                    )),
                    notice: None,
                };
                return render_form(&user, true, state);
            }
        },
    };
    let settings = match read_form(&pages, &view.plugin, &posted, &view.secrets_set) {
        Ok(read) => read,
        Err(mut state) => {
            state.name.clone_from(&view.name);
            return render_form(&user, true, *state);
        }
    };
    match pages.manager.update(&view.name, settings, expected).await {
        Ok(updated) => {
            Redirect::to(&format!("/admin/mcp-servers/{}", updated.name)).into_response()
        }
        Err(err) => match refused(&pages, &view.plugin, &posted, &view.secrets_set, &err) {
            Some(state) => render_form(&user, true, state),
            None => failed(&err, "MCP server not changed"),
        },
    }
}

/// An agent that mentions the instance's tools.
struct Mention {
    id: String,
    label: String,
    /// The `tools` and `ask` entries that start with `<instance>__`.
    entries: Vec<String>,
}

/// The agents whose `tools` or `ask` mention tools of the instance `name` (entries that start with
/// `<name>__`), by id.
fn mentions(config: &Config, name: &str) -> Vec<Mention> {
    let prefix = format!("{name}__");
    config
        .agents
        .values()
        .filter_map(|agent| {
            let entries: Vec<String> = agent
                .tools
                .iter()
                .chain(&agent.ask)
                .filter(|entry| entry.starts_with(&prefix))
                .cloned()
                .collect();
            (!entries.is_empty()).then(|| Mention {
                id: agent.id.to_string(),
                label: agent_label(config, &agent.id),
                entries,
            })
        })
        .collect()
}

#[derive(Template)]
#[template(path = "web/admin_toolset_remove.html")]
struct RemovePage<'a> {
    shell: Shell,
    csrf: &'a str,
    name: String,
    agents: Vec<Mention>,
}

/// `GET /admin/mcp-servers/<name>/remove`: what removing does, the agents that mention the
/// instance's tools, and the button. Nothing happens until the form is posted.
async fn remove_page(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let view = match pages.manager.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "MCP server not removed"),
    };
    http::render(&RemovePage {
        shell: Shell::new(&user, Nav::McpServers),
        csrf: &user.csrf,
        agents: mentions(&pages.config.get(), &view.name),
        name: view.name,
    })
}

/// `POST /admin/mcp-servers/<name>/remove` (CSRF-checked): removes the instance and its secrets,
/// then 303 to the list.
async fn remove(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    match pages.manager.remove(&name).await {
        Ok(()) => Redirect::to("/admin/mcp-servers").into_response(),
        Err(err) => failed(&err, "MCP server not removed"),
    }
}

/// A tool glob an agent has, before and after a rename.
struct GlobRow {
    key: String,
    from: String,
    to: String,
}

/// An agent whose globs a rename rewrites.
struct AgentRow {
    id: String,
    label: String,
    globs: Vec<GlobRow>,
}

/// A rename that went wrong on the server's side: the step, why, and what couldn't be undone.
struct RenameFailure {
    step: String,
    error: String,
    undo_errors: Vec<String>,
}

/// What the rename page shows besides the form.
enum RenameState {
    /// Only the form.
    Form,
    /// The agents that change, and the button to confirm.
    Preview(Vec<AgentRow>),
    /// The reason the name was refused, with the status that says so.
    Refused(StatusCode, String),
    /// A step of the rename failed.
    Failed(RenameFailure),
}

#[derive(Template)]
#[template(path = "web/admin_toolset_rename.html")]
struct RenamePage<'a> {
    shell: Shell,
    csrf: &'a str,
    name: String,
    /// What the admin typed as the new name.
    new: String,
    error: Option<String>,
    failure: Option<RenameFailure>,
    preview: Option<Vec<AgentRow>>,
}

/// The agents of a rename's change list, labeled as the other pages label them.
fn agent_rows(config: &Config, changes: &[AgentRewritten]) -> Vec<AgentRow> {
    changes
        .iter()
        .map(|change| AgentRow {
            id: change.agent.to_string(),
            label: agent_label(config, &change.agent),
            globs: change
                .details
                .iter()
                .map(|glob| GlobRow {
                    key: glob.key.clone(),
                    from: glob.from.clone(),
                    to: glob.to.clone(),
                })
                .collect(),
        })
        .collect()
}

/// The rename page for the instance `name` and the new name `new`, in `state`.
fn render_rename(user: &WebUser, name: &str, new: &str, state: RenameState) -> Response {
    let (status, error, failure, preview) = match state {
        RenameState::Form => (StatusCode::OK, None, None, None),
        RenameState::Preview(agents) => (StatusCode::OK, None, None, Some(agents)),
        RenameState::Refused(status, reason) => (status, Some(reason), None, None),
        RenameState::Failed(failure) => {
            (StatusCode::INTERNAL_SERVER_ERROR, None, Some(failure), None)
        }
    };
    let mut response = http::render(&RenamePage {
        shell: Shell::new(user, Nav::McpServers),
        csrf: &user.csrf,
        name: name.to_owned(),
        new: new.to_owned(),
        error,
        failure,
        preview,
    });
    if status != StatusCode::OK && response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

/// The answer to a rename the manager refused or that failed: the form again with the typed name
/// and the reason (400 for a name or a glob that isn't valid, 409 for a name that is taken, 500
/// for a failed step), or [`failed`]'s page for an instance that is gone.
fn rename_problem(user: &WebUser, name: &str, new: &str, err: &InstanceError) -> Response {
    let state = match err {
        InstanceError::Refused { reason } => {
            RenameState::Refused(StatusCode::BAD_REQUEST, reason.clone())
        }
        // The manager logs a failed rename, and the page tells the admin why a check couldn't run.
        InstanceError::Failed {
            step,
            error,
            undo_errors,
        } => RenameState::Failed(RenameFailure {
            step: step.clone(),
            error: error.clone(),
            undo_errors: undo_errors.clone(),
        }),
        err => match Problem::of(err) {
            Some(problem) => RenameState::Refused(problem.status, problem.message),
            None => return failed(err, "MCP server not renamed"),
        },
    };
    render_rename(user, name, new, state)
}

/// `GET /admin/mcp-servers/<name>/rename`: the form for the new name. With `?new=`, the agents
/// whose `tools` and `ask` globs would change, and the button that renames. Nothing is changed.
async fn rename_page(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let view = match pages.manager.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "MCP server not renamed"),
    };
    let new = query.get("new").map_or("", |new| new.trim());
    if new.is_empty() {
        return render_rename(&user, &view.name, "", RenameState::Form);
    }
    match pages.manager.rename_preview(&view.name, new).await {
        Ok(preview) => {
            let agents = agent_rows(&pages.config.get(), &preview.agents);
            render_rename(&user, &view.name, new, RenameState::Preview(agents))
        }
        Err(err) => rename_problem(&user, &view.name, new, &err),
    }
}

/// `POST /admin/mcp-servers/<name>/rename` (CSRF-checked): renames the instance to the form's
/// `new`, then 303 to its page under the new name. A name or glob that is refused is shown on the
/// form again with the typed name; nothing is changed.
async fn rename(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let view = match pages.manager.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "MCP server not renamed"),
    };
    let new = posted.get("new").map_or("", |new| new.trim());
    if new.is_empty() {
        let state = RenameState::Refused(
            StatusCode::BAD_REQUEST,
            "enter the new name of the MCP server".to_owned(),
        );
        return render_rename(&user, &view.name, "", state);
    }
    match pages.manager.rename(&view.name, new).await {
        Ok(renamed) => {
            Redirect::to(&format!("/admin/mcp-servers/{}", renamed.view.name)).into_response()
        }
        Err(err) => rename_problem(&user, &view.name, new, &err),
    }
}

/// `POST /admin/mcp-servers/<name>/restart` (CSRF-checked): validates the instance again and
/// starts it over, then 303 back to its page, which says why if it is still disabled.
async fn restart(
    State(pages): State<ToolsetPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    match pages.manager.restart(&name).await {
        Ok(view) => Redirect::to(&format!("/admin/mcp-servers/{}", view.name)).into_response(),
        Err(err) => failed(&err, "MCP server not restarted"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the rename page says when undoing the earlier steps failed too: the admin is told to
    /// put each thing right by hand, and that the rename is partly done.
    #[tokio::test]
    async fn a_rename_that_could_not_be_undone_lists_what_to_put_right() {
        let user = WebUser {
            user: doozers_types::UserId::new("owner").unwrap(),
            role: doozers_store::Role::Admin,
            sender: doozers_types::NativeId::new("owner").unwrap(),
            csrf: "token".to_owned(),
            display_name: "Test user".into(),
            login: super::super::auth::Login::Test,
        };
        let err = InstanceError::Failed {
            step: "rewriting /agents/zed/agent.toml".to_owned(),
            error: "permission denied".to_owned(),
            undo_errors: vec![
                "put /agents/jeeves/agent.toml back: the file changed while the rename ran"
                    .to_owned(),
                "put the instance's row back: <busy>".to_owned(),
            ],
        };
        let response = rename_problem(&user, "box", "chest", &err);
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        for expected in [
            "rewriting /agents/zed/agent.toml: permission denied",
            "so the rename is partly done",
            "put /agents/jeeves/agent.toml back: the file changed while the rename ran",
            // The reason is escaped.
            "row back: &#60;busy&#62;",
        ] {
            assert!(html.contains(expected), "{expected}\n{html}");
        }
        assert!(!html.contains("Nothing was changed"), "{html}");
    }
}

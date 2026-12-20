//! The agent pages: the agents' list, one agent's configuration and files, and the forms that
//! create and edit an agent and the page that removes one while the core runs. Two sets of the
//! same pages are mounted ([`Section`]): `/admin/agents` for admins, over every agent, next to the
//! admin pages (`admin.rs`), and `/agents` for every user, over the agents they own. Like all
//! pages here they are behind the login, every answer `no-store`, the form post CSRF-checked.
//!
//! The pages call the core's agent management ([`crate::agents`]) in-process. File contents are
//! shown as escaped text in `<pre>`, within the caps of [`list_files`]; `agent.toml` holds no
//! secrets (they live in the secret store, which no page shows).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_types::{AgentId, UserId};
use serde::Deserialize;
use tracing::error;

use super::admin::{forbidden, may_administer};
use super::auth::{WebUser, check_csrf};
use super::memory;
use super::pages::{WebApp, agent_label, error_page, no_store};
use super::shell::{Nav, Shell};
use crate::agents::{
    AdvancedSettings, AgentEdit, AgentFile, AgentForm, AgentManager, Content, CreateError,
    DEFAULT_SOUL, EditError, EnvironmentNotes, EnvironmentPicker, MAX_FILE_BYTES, MAX_FILES,
    MAX_TOTAL_BYTES, NewAgent, ReferenceProblem, RemovalPreview, RemoveError, Removed, ToolPicker,
    agent_id_from_name, environment_picker, list_files, split_list, tool_picker,
};
use crate::config::{AgentConfig, Config};
use crate::http::{self, RouterBuilder};
use crate::users::UserDirectory;

/// Which agent pages: the admin's, over every agent, or the signed-in user's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    /// `/admin/agents`: admins only, every agent.
    Admin,
    /// `/agents`: every user, the agents they own.
    Mine,
}

impl Section {
    /// The address of the section's list; every page of it is under this.
    pub(super) fn base(self) -> &'static str {
        match self {
            Self::Admin => "/admin/agents",
            Self::Mine => "/agents",
        }
    }

    pub(super) fn nav(self) -> Nav {
        match self {
            Self::Admin => Nav::AdminAgents,
            Self::Mine => Nav::Agents,
        }
    }

    pub(super) fn is_mine(self) -> bool {
        self == Self::Mine
    }
}

/// The agent pages' state (shared with the memory page, `memory.rs`).
#[derive(Clone)]
pub(super) struct AgentPages {
    pub(super) manager: Arc<AgentManager>,
    pub(super) app: WebApp,
    pub(super) section: Section,
}

/// The 404 page for an agent that doesn't exist, or that the user may not see.
pub(super) fn no_such_agent() -> Response {
    error_page(
        StatusCode::NOT_FOUND,
        "No such agent",
        "There is no agent with that name.",
    )
}

impl AgentPages {
    /// The answer for a user who may not use this section's pages, if they may not: admins only
    /// for [`Section::Admin`].
    fn gate(&self, user: &WebUser) -> Result<(), Box<Response>> {
        if self.section == Section::Admin && !may_administer(user) {
            return Err(Box::new(forbidden()));
        }
        Ok(())
    }

    /// The configured agent `id` as this section shows it to `user`: any agent in
    /// [`Section::Admin`], their own in [`Section::Mine`]. Another user's agent is as if it didn't
    /// exist there.
    fn agent(&self, user: &WebUser, id: &str) -> Result<AgentConfig, Box<Response>> {
        self.gate(user)?;
        let config = self.manager.config().get();
        AgentId::new(id)
            .ok()
            .and_then(|id| config.agents.get(&id))
            .filter(|agent| !self.section.is_mine() || agent.owner.as_ref() == Some(&user.user))
            .cloned()
            .ok_or_else(|| Box::new(no_such_agent()))
    }
}

/// A tool checkbox's name in a posted form is this, then the entry it stands for
/// (`tool:memory_add`). Browsers send only the ticked boxes.
const CHECK_PREFIX: &str = "tool:";

/// The entries of the tool checkboxes a post ticked.
fn picked(checks: &HashMap<String, String>) -> BTreeSet<String> {
    checks
        .keys()
        .filter_map(|name| name.strip_prefix(CHECK_PREFIX))
        .map(str::to_owned)
        .collect()
}

/// An environment checkbox's name in a posted form is this, then the instance it stands for
/// (`environment:docker`). Browsers send only the ticked boxes.
const ENVIRONMENT_PREFIX: &str = "environment:";

/// The instances of the environment checkboxes a post ticked.
fn picked_environments(checks: &HashMap<String, String>) -> BTreeSet<String> {
    checks
        .keys()
        .filter_map(|name| name.strip_prefix(ENVIRONMENT_PREFIX))
        .map(str::to_owned)
        .collect()
}

/// The posted fields of ticked checkboxes for the tool entries `picked` and the environments
/// `environments`, for a form shown from the files.
fn checks_of(picked: &BTreeSet<String>, environments: &[String]) -> HashMap<String, String> {
    let tools = picked.iter().map(|entry| format!("{CHECK_PREFIX}{entry}"));
    let environments = environments
        .iter()
        .map(|name| format!("{ENVIRONMENT_PREFIX}{name}"));
    tools
        .chain(environments)
        .map(|field| (field, "on".to_owned()))
        .collect()
}

/// The checkboxes of the environments `checks` ticked, and the notes they and `picker` call for.
fn environment_boxes(
    config: &Config,
    checks: &HashMap<String, String>,
    picker: &ToolPicker,
) -> (EnvironmentPicker, EnvironmentNotes) {
    let environments = EnvironmentPicker::new(config, &picked_environments(checks));
    let notes = environments.notes(picker);
    (environments, notes)
}

/// The fields of the forms' collapsed "Advanced" section, as typed (and shown again after an
/// error). Each is empty for unset, so the default applies.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AdvancedForm {
    compaction_model: String,
    max_iterations: String,
    max_iterations_jobs: String,
    busy_mode: String,
    memory_cap: String,
    approval_timeout: String,
    idle_reset: String,
}

impl AdvancedForm {
    /// The fields for `settings`, as the agent's files have them.
    fn of(settings: AdvancedSettings) -> Self {
        let whole = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
        Self {
            compaction_model: settings.compaction_model,
            max_iterations: whole(settings.max_iterations),
            max_iterations_jobs: whole(settings.max_iterations_jobs),
            busy_mode: settings.busy_mode,
            memory_cap: whole(settings.memory_cap),
            approval_timeout: settings.approval_timeout,
            idle_reset: settings.idle_reset,
        }
    }

    /// Whether any field has a value. The section then starts open, so the owner sees what is set
    /// (and, after an error, the field it is about, which can't be empty).
    fn is_set(&self) -> bool {
        [
            &self.compaction_model,
            &self.max_iterations,
            &self.max_iterations_jobs,
            &self.busy_mode,
            &self.memory_cap,
            &self.approval_timeout,
            &self.idle_reset,
        ]
        .iter()
        .any(|text| !text.trim().is_empty())
    }

    /// The settings, or the problem to show if a number field isn't a number. Everything else is
    /// checked with the rest of `agent.toml`.
    fn settings(&self) -> Result<AdvancedSettings, String> {
        let whole = |key: &str, text: &str| match text.trim() {
            "" => Ok(None),
            text => text
                .parse()
                .map(Some)
                .map_err(|_| format!("{key}: must be a number of at least 1")),
        };
        Ok(AdvancedSettings {
            compaction_model: self.compaction_model.clone(),
            max_iterations: whole("max_iterations", &self.max_iterations)?,
            max_iterations_jobs: whole("max_iterations_jobs", &self.max_iterations_jobs)?,
            busy_mode: self.busy_mode.clone(),
            memory_cap: whole("memory_cap", &self.memory_cap)?,
            approval_timeout: self.approval_timeout.clone(),
            idle_reset: self.idle_reset.clone(),
        })
    }
}

/// `response`, a form shown again with a problem, answered with `status` (unless showing it
/// failed).
fn with_status(mut response: Response, status: StatusCode) -> Response {
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

impl WebApp {
    /// Adds the agent pages to `builder`, creating agents with `manager` (whose running
    /// configuration should be this app's, so the chat list offers a new agent at once), behind
    /// the same authentication middleware as the chat pages. The admin's at `/admin/agents` and
    /// each user's own at `/agents`. Every answer on these routes is `no-store`.
    pub fn install_agents(
        &self,
        builder: RouterBuilder,
        manager: Arc<AgentManager>,
    ) -> RouterBuilder {
        let section = |section| {
            agent_routes()
                .with_state(AgentPages {
                    manager: manager.clone(),
                    app: self.clone(),
                    section,
                })
                .route_layer(from_fn_with_state(self.clone(), super::login::authenticate))
                .route_layer(map_response(async |response: Response| no_store(response)))
        };
        builder.merge(
            Router::new()
                .nest("/admin", section(Section::Admin))
                .merge(section(Section::Mine)),
        )
    }
}

/// The routes of a section, under `/agents`; the admin's are nested under `/admin`.
fn agent_routes() -> Router<AgentPages> {
    Router::new()
        .route("/agents", get(agents_page).post(create))
        .route("/agents/new", get(new_agent_page))
        .route("/agents/{agent}", get(agent_page))
        .route("/agents/{agent}/edit", get(edit_page).post(edit))
        .route("/agents/{agent}/remove", get(remove_page).post(remove))
        .route(
            "/agents/{agent}/memory",
            get(memory::page).post(memory::add),
        )
        .route("/agents/{agent}/memory/edit", post(memory::edit))
        .route("/agents/{agent}/memory/forget", post(memory::forget))
}

/// An agent in the list.
struct AgentRow {
    id: String,
    label: String,
    models: String,
    /// Who owns it, for the admin's list.
    owner: String,
    /// Whether the signed-in user may chat with it: not another user's agent.
    can_chat: bool,
    /// Whether an admin disabled the agent.
    disabled: bool,
}

#[derive(Template)]
#[template(path = "web/admin_agents.html")]
struct AgentsPage {
    shell: Shell,
    csrf: String,
    base: &'static str,
    mine: bool,
    agents: Vec<AgentRow>,
}

/// How a page names the owner of an agent: `Global` for none, else the user as `Name (id)`, or
/// the id alone if there is no such user or the name is the id.
pub(super) fn owner_label(users: &UserDirectory, owner: Option<&UserId>) -> String {
    match owner {
        None => "Global".to_owned(),
        Some(id) => match users.user(id) {
            Some(user) if user.display_name != id.as_str() => {
                format!("{} ({id})", user.display_name)
            }
            _ => id.to_string(),
        },
    }
}

/// An option of the Owner menu.
struct OwnerChoice {
    /// The posted value: empty for a global agent, else the user's id.
    id: String,
    label: String,
    selected: bool,
}

/// The Owner menu: a global agent, then every user. `selected` is the owner the agent has or the
/// form posted, which is kept in the menu even if it names no user, so the form never changes it
/// silently.
fn owner_choices(pages: &AgentPages, selected: &str) -> Vec<OwnerChoice> {
    let directory = pages.app.inner.channel.users().get();
    let mut choices = vec![OwnerChoice {
        id: String::new(),
        label: "Global: every user".to_owned(),
        selected: selected.is_empty(),
    }];
    choices.extend(directory.users().iter().map(|user| OwnerChoice {
        id: user.id.to_string(),
        label: owner_label(&directory, Some(&user.id)),
        selected: user.id.as_str() == selected,
    }));
    if !selected.is_empty() && !choices.iter().any(|choice| choice.selected) {
        choices.push(OwnerChoice {
            id: selected.to_owned(),
            label: format!("{selected} (not a user)"),
            selected: true,
        });
    }
    choices
}

/// The owner the posted Owner menu names: none for the global choice, else a user id.
fn parse_owner(posted: &str) -> Result<Option<UserId>, String> {
    match posted.trim() {
        "" => Ok(None),
        id => UserId::new(id)
            .map(Some)
            .map_err(|error| format!("owner: {error}")),
    }
}

/// `GET /admin/agents` or `/agents`: the agents with their models, a link to the page of each,
/// and a button to chat with it. An admin's lists every agent with its owner, a user's the ones
/// they own.
async fn agents_page(State(pages): State<AgentPages>, user: WebUser) -> Response {
    if let Err(response) = pages.gate(&user) {
        return *response;
    }
    let config = pages.manager.config().get();
    let users = pages.app.inner.channel.users().get();
    let agents = config
        .agents
        .values()
        .filter(|agent| !pages.section.is_mine() || agent.owner.as_ref() == Some(&user.user))
        .map(|agent| AgentRow {
            id: agent.id.to_string(),
            label: agent_label(&config, &agent.id),
            models: models(agent),
            owner: owner_label(&users, agent.owner.as_ref()),
            can_chat: agent.usable_by(&user.user),
            disabled: agent.disabled,
        })
        .collect();
    http::render(&AgentsPage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: user.csrf.clone(),
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        agents,
    })
}

fn models(agent: &AgentConfig) -> String {
    agent
        .models
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A file on an agent's page.
struct FileView {
    path: String,
    label: Option<String>,
    /// The text shown, if any.
    text: Option<String>,
    /// What's known about it besides: its size, or why it isn't shown.
    note: String,
}

impl FileView {
    fn new(file: AgentFile) -> Self {
        let (text, note) = match file.content {
            Content::Text {
                text,
                size,
                truncated: false,
            } => (Some(text), bytes(size)),
            Content::Text { text, size, .. } => (
                Some(text),
                format!(
                    "{}; only the first {} KiB are shown",
                    bytes(size),
                    MAX_FILE_BYTES / 1024
                ),
            ),
            Content::Binary { size } => (None, format!("{}, not text: not shown", bytes(size))),
            Content::NotShown { size } => (
                None,
                format!(
                    "{}; not shown: the page already shows {} MiB",
                    bytes(size),
                    MAX_TOTAL_BYTES / (1024 * 1024)
                ),
            ),
            Content::Link => (None, "a symbolic link: not followed".to_owned()),
            Content::Unreadable(error) => (None, format!("cannot be read: {error}")),
            // `Special` and anything added later.
            _ => (None, "not a regular file: not shown".to_owned()),
        };
        Self {
            label: file.kind.label(),
            path: file.path,
            text,
            note,
        }
    }
}

fn bytes(size: u64) -> String {
    if size == 1 {
        "1 byte".to_owned()
    } else {
        format!("{size} bytes")
    }
}

#[derive(Template)]
#[template(path = "web/admin_agent.html")]
struct AgentPage {
    shell: Shell,
    csrf: String,
    base: &'static str,
    mine: bool,
    id: String,
    label: String,
    /// Who owns the agent.
    owner: String,
    /// Whether the signed-in user may chat with the agent and open its memory: not another user's.
    can_use: bool,
    /// Whether an admin disabled the agent.
    disabled: bool,
    models: String,
    tools: String,
    ask: String,
    files: Vec<FileView>,
    /// Why the files couldn't be listed.
    files_error: Option<String>,
    truncated: bool,
    max_files: usize,
    /// What the agent names that it can't use: a model whose provider doesn't run, or something
    /// its owner doesn't allow it.
    problems: Vec<ReferenceProblem>,
}

/// `GET /admin/agents/<agent>` or `/agents/<agent>`: the agent's settings and the files in its
/// directory that the user may see.
async fn agent_page(
    State(pages): State<AgentPages>,
    user: WebUser,
    Path(agent): Path<String>,
) -> Response {
    let agent = match pages.agent(&user, &agent) {
        Ok(agent) => agent,
        Err(response) => return *response,
    };
    let config = pages.manager.config().get();
    let viewer = user.user.clone();
    let listed = {
        let agent = agent.clone();
        tokio::task::spawn_blocking(move || list_files(&agent, &viewer)).await
    };
    let (files, files_error, truncated) = match listed {
        Ok(Ok(listed)) => (
            listed.files.into_iter().map(FileView::new).collect(),
            None,
            listed.truncated,
        ),
        Ok(Err(err)) => (Vec::new(), Some(err.to_string()), false),
        Err(err) => {
            error!(agent = %agent.id, error = %err, "listing an agent's files failed");
            (Vec::new(), Some("listing them failed".to_owned()), false)
        }
    };
    let list = |items: &[String]| {
        if items.is_empty() {
            "none".to_owned()
        } else {
            items.join(", ")
        }
    };
    http::render(&AgentPage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: user.csrf.clone(),
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        id: agent.id.to_string(),
        label: agent_label(&config, &agent.id),
        owner: owner_label(&pages.app.inner.channel.users().get(), agent.owner.as_ref()),
        can_use: agent.usable_by(&user.user),
        disabled: agent.disabled,
        models: models(&agent),
        tools: list(&agent.tools),
        ask: list(&agent.ask),
        files,
        files_error,
        truncated,
        max_files: MAX_FILES,
        problems: pages.manager.reference_problems(&agent),
    })
}

/// The create form's fields, as posted (and shown again after an error). A field the post leaves
/// out is empty, except `soul`, which is then [`DEFAULT_SOUL`]: the first `GET` of the form shows
/// it, and a post of only a name and models still gets it, while a `soul` the owner emptied
/// (posted, but empty) stays empty.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct CreateForm {
    csrf: Option<String>,
    id: String,
    name: String,
    /// The Owner menu: empty for a global agent, else a user's id. Only an admin's form has it.
    owner: String,
    models: String,
    /// The "Other tools" text: the entries that have no checkbox.
    tools: String,
    /// The "Advanced" section.
    #[serde(flatten)]
    advanced: AdvancedForm,
    /// The tool and environment checkboxes that were ticked ([`CHECK_PREFIX`],
    /// [`ENVIRONMENT_PREFIX`]).
    #[serde(flatten)]
    checks: HashMap<String, String>,
    ask: String,
    soul: String,
}

impl Default for CreateForm {
    fn default() -> Self {
        Self {
            csrf: None,
            id: String::new(),
            name: String::new(),
            owner: String::new(),
            models: String::new(),
            tools: String::new(),
            advanced: AdvancedForm::default(),
            checks: HashMap::new(),
            ask: String::new(),
            soul: DEFAULT_SOUL.to_owned(),
        }
    }
}

#[derive(Template)]
#[template(path = "web/admin_agent_new.html")]
struct NewAgentPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    owners: Vec<OwnerChoice>,
    picker: ToolPicker,
    environments: EnvironmentPicker,
    notes: EnvironmentNotes,
    form: &'a CreateForm,
    error: Option<String>,
    /// `<provider>/<model>` the providers list, offered as suggestions.
    known_models: Vec<String>,
}

/// The user whose providers a form's model suggestions list: the signed-in user on their own
/// pages, and on the admin's the owner the form has picked (`owner` is empty for a global agent).
fn model_owner(pages: &AgentPages, user: &WebUser, owner: &str) -> Option<UserId> {
    if pages.section.is_mine() {
        Some(user.user.clone())
    } else {
        UserId::new(owner).ok()
    }
}

/// The user whose own MCP servers get a checkbox on a form: the signed-in user's, in their own
/// section, and in the admin's the owner the form names (`posted`), or else the agent's `current`
/// one. None for a global agent.
fn picker_owner(
    pages: &AgentPages,
    user: &WebUser,
    posted: Option<&str>,
    current: Option<UserId>,
) -> Option<UserId> {
    if pages.section.is_mine() {
        return Some(user.user.clone());
    }
    match posted {
        Some(posted) => parse_owner(posted).ok().flatten(),
        None => current,
    }
}

async fn render_form(
    pages: &AgentPages,
    user: &WebUser,
    form: &CreateForm,
    error: Option<String>,
) -> Response {
    let config = pages.manager.config().get();
    let owner = picker_owner(pages, user, Some(&form.owner), None);
    let picker = ToolPicker::new(
        &config,
        owner.as_ref(),
        &picked(&form.checks),
        &split_list(&form.tools),
    );
    let (environments, notes) = environment_boxes(&config, &form.checks, &picker);
    http::render(&NewAgentPage {
        shell: Shell::new(user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        owners: owner_choices(pages, &form.owner),
        picker,
        environments,
        notes,
        form,
        error,
        known_models: pages
            .manager
            .known_models(model_owner(pages, user, &form.owner).as_ref())
            .await,
    })
}

/// `GET /admin/agents/new` or `/agents/new`: the form.
async fn new_agent_page(State(pages): State<AgentPages>, user: WebUser) -> Response {
    if let Err(response) = pages.gate(&user) {
        return *response;
    }
    render_form(&pages, &user, &CreateForm::default(), None).await
}

/// How many ids `/agents` tries for a name: the name's own, then with `-2`, `-3`, and so on.
const MAX_ID_ATTEMPTS: u32 = 100;

/// Creates `agent` for a user: its id is made from the name (`agent.id` is ignored), with a
/// number added after it ("-2", "-3") if the id is taken or reserved. A name that has no letters
/// or digits gives no id: `Err` with the problem to show.
async fn create_mine(
    manager: &AgentManager,
    agent: &mut NewAgent,
) -> Result<Result<AgentConfig, CreateError>, String> {
    let base = agent_id_from_name(&agent.name);
    if base.is_empty() {
        return Err(
            "Name: give the agent a name with letters or digits. Its id is made from \
                    it."
            .to_owned(),
        );
    }
    let mut attempt = 1;
    loop {
        agent.id = if attempt == 1 {
            base.clone()
        } else {
            format!("{base}-{attempt}")
        };
        match manager.create(agent).await {
            Err(CreateError::Exists(_) | CreateError::Reserved(_)) if attempt < MAX_ID_ATTEMPTS => {
                attempt += 1;
            }
            result => return Ok(result),
        }
    }
}

/// `POST /admin/agents` or `/agents` (CSRF-checked): creates the agent, then 303 to its page. For
/// an admin an empty id is derived from the name ([`agent_id_from_name`]); a user has no id field,
/// the server always derives it, adding a number if it is taken, and the agent is theirs. An
/// invalid form is shown again with the problem (400, or 409 for an id that's taken), with the id
/// that was used; nothing is written.
async fn create(
    State(pages): State<AgentPages>,
    user: WebUser,
    headers: HeaderMap,
    Form(mut form): Form<CreateForm>,
) -> Response {
    if let Err(response) = pages.gate(&user) {
        return *response;
    }
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    form.id = form.id.trim().to_owned();
    if form.id.is_empty() {
        form.id = agent_id_from_name(&form.name);
    }
    let owner = if pages.section.is_mine() {
        Some(user.user.clone())
    } else {
        match parse_owner(&form.owner) {
            Ok(owner) => owner,
            Err(problem) => {
                let response = render_form(&pages, &user, &form, Some(problem)).await;
                return with_status(response, StatusCode::BAD_REQUEST);
            }
        }
    };
    let config = pages.manager.config().get();
    let advanced = match form.advanced.settings() {
        Ok(advanced) => advanced,
        Err(problem) => {
            let response = render_form(&pages, &user, &form, Some(problem)).await;
            return with_status(response, StatusCode::BAD_REQUEST);
        }
    };
    let tools = tool_picker::compose(
        &config,
        owner.as_ref(),
        &picked(&form.checks),
        &split_list(&form.tools),
    );
    let mut agent = NewAgent {
        id: form.id.clone(),
        name: form.name.clone(),
        owner,
        models: split_list(&form.models),
        tools,
        ask: split_list(&form.ask),
        environments: environment_picker::compose(&picked_environments(&form.checks)),
        advanced,
        // Browsers submit a textarea's line breaks as CRLF; the file keeps plain LF.
        soul: form.soul.replace("\r\n", "\n"),
    };
    let created = if pages.section.is_mine() {
        match create_mine(&pages.manager, &mut agent).await {
            Ok(created) => created,
            Err(problem) => {
                let response = render_form(&pages, &user, &form, Some(problem)).await;
                return with_status(response, StatusCode::BAD_REQUEST);
            }
        }
    } else {
        pages.manager.create(&agent).await
    };
    match created {
        Ok(created) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), created.id)).into_response()
        }
        Err(err) if err.is_invalid_input() => {
            let status = match err {
                CreateError::Exists(_) => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            let response = render_form(&pages, &user, &form, Some(err.form_message())).await;
            with_status(response, status)
        }
        Err(err) => {
            error!(agent = %agent.id, error = %err, "creating an agent failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Agent not created",
                "Doozers couldn't write the agent's files. The error is in its log.",
            )
        }
    }
}

/// The edit form's fields, as posted and as shown (again after an error). The lists are the text
/// the owner types, separated by commas.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct EditForm {
    csrf: Option<String>,
    name: String,
    /// The Owner menu: empty for a global agent, else a user's id. A post that leaves it out
    /// keeps the agent's owner, as does any post from a user's own pages.
    owner: Option<String>,
    /// The Disabled checkbox: present when ticked. Only an admin's form has it; a user's own
    /// pages keep the agent's setting.
    disabled: Option<String>,
    models: String,
    /// The "Other tools" text: the entries that have no checkbox.
    tools: String,
    /// The "Advanced" section.
    #[serde(flatten)]
    advanced: AdvancedForm,
    /// The tool and environment checkboxes that were ticked ([`CHECK_PREFIX`],
    /// [`ENVIRONMENT_PREFIX`]).
    #[serde(flatten)]
    checks: HashMap<String, String>,
    ask: String,
    soul: String,
    /// What the form was rendered from ([`AgentForm::version`]), posted back unchanged.
    version: String,
}

impl EditForm {
    /// The form for an agent as its files have it: the tools that have a checkbox ticked, the
    /// rest in the text box, and the environments it names ticked.
    fn of(agent: AgentForm, config: &Config) -> Self {
        let list = |items: &[String]| items.join(", ");
        let (tools, other) = tool_picker::split(config, agent.owner.as_ref(), &agent.tools);
        Self {
            csrf: None,
            models: list(&agent.models),
            tools: list(&other),
            advanced: AdvancedForm::of(agent.advanced),
            checks: checks_of(&tools, &agent.environments),
            ask: list(&agent.ask),
            name: agent.name,
            disabled: agent.disabled.then(|| "on".to_owned()),
            owner: Some(
                agent
                    .owner
                    .map(|owner| owner.to_string())
                    .unwrap_or_default(),
            ),
            soul: agent.soul,
            version: agent.version,
        }
    }
}

#[derive(Template)]
#[template(path = "web/admin_agent_edit.html")]
struct EditAgentPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    owners: Vec<OwnerChoice>,
    id: &'a str,
    label: String,
    picker: ToolPicker,
    environments: EnvironmentPicker,
    notes: EnvironmentNotes,
    form: &'a EditForm,
    error: Option<String>,
    /// The files changed since the form was opened: offer a reload.
    stale: bool,
    /// `<provider>/<model>` the providers list, offered as suggestions.
    known_models: Vec<String>,
}

async fn render_edit_form(
    pages: &AgentPages,
    user: &WebUser,
    id: &str,
    form: &EditForm,
    error: Option<String>,
    stale: bool,
) -> Response {
    let config = pages.manager.config().get();
    let label = AgentId::new(id)
        .map(|agent| agent_label(&config, &agent))
        .unwrap_or_else(|_| id.to_owned());
    let current = AgentId::new(id)
        .ok()
        .and_then(|agent| config.agents.get(&agent))
        .and_then(|agent| agent.owner.clone());
    let owner = picker_owner(pages, user, form.owner.as_deref(), current);
    let picker = ToolPicker::new(
        &config,
        owner.as_ref(),
        &picked(&form.checks),
        &split_list(&form.tools),
    );
    let (environments, notes) = environment_boxes(&config, &form.checks, &picker);
    let owner = form.owner.clone().unwrap_or_else(|| {
        AgentId::new(id)
            .ok()
            .and_then(|agent| config.agents.get(&agent))
            .and_then(|agent| agent.owner.as_ref())
            .map(ToString::to_string)
            .unwrap_or_default()
    });
    http::render(&EditAgentPage {
        shell: Shell::new(user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        owners: owner_choices(pages, &owner),
        id,
        label,
        picker,
        environments,
        notes,
        form,
        error,
        stale,
        known_models: pages
            .manager
            .known_models(model_owner(pages, user, &owner).as_ref())
            .await,
    })
}

/// The page for an agent that can't be edited: gone, or its files can't be edited with the form.
fn edit_failed(error: &EditError, id: &str) -> Response {
    match error {
        EditError::NotFound(_) => error_page(
            StatusCode::NOT_FOUND,
            "No such agent",
            "There is no agent with that name.",
        ),
        EditError::Io { .. } | EditError::Task(_) | EditError::Database(_) => {
            error!(agent = %id, error = %error, "editing an agent failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Agent not changed",
                "Doozers couldn't read or write the agent's files. The error is in its log.",
            )
        }
        other => error_page(
            StatusCode::CONFLICT,
            "Can't edit this agent",
            &other.form_message(),
        ),
    }
}

/// `GET /admin/agents/<agent>/edit` or `/agents/<agent>/edit`: the form, filled in from the
/// agent's files.
async fn edit_page(
    State(pages): State<AgentPages>,
    user: WebUser,
    Path(agent): Path<String>,
) -> Response {
    if let Err(response) = pages.agent(&user, &agent) {
        return *response;
    }
    match pages.manager.edit_form(&agent).await {
        Ok(form) => {
            let config = pages.manager.config().get();
            let form = EditForm::of(form, &config);
            render_edit_form(&pages, &user, &agent, &form, None, false).await
        }
        Err(err) => edit_failed(&err, &agent),
    }
}

/// `POST /admin/agents/<agent>/edit` or `/agents/<agent>/edit` (CSRF-checked): saves the edit,
/// then 303 to the agent's page. A form that can't be saved is shown again with the problem and
/// what was typed (400; 409 if the files changed since the form was opened), and nothing is
/// written.
async fn edit(
    State(pages): State<AgentPages>,
    user: WebUser,
    Path(agent): Path<String>,
    headers: HeaderMap,
    Form(form): Form<EditForm>,
) -> Response {
    let found = match pages.agent(&user, &agent) {
        Ok(found) => found,
        Err(response) => return *response,
    };
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let config = pages.manager.config().get();
    let advanced = match form.advanced.settings() {
        Ok(advanced) => advanced,
        Err(problem) => {
            let response =
                render_edit_form(&pages, &user, &agent, &form, Some(problem), false).await;
            return with_status(response, StatusCode::BAD_REQUEST);
        }
    };
    let owner = match (&form.owner, pages.section.is_mine()) {
        (Some(posted), false) => match parse_owner(posted) {
            Ok(owner) => owner,
            Err(problem) => {
                let response =
                    render_edit_form(&pages, &user, &agent, &form, Some(problem), false).await;
                return with_status(response, StatusCode::BAD_REQUEST);
            }
        },
        _ => found.owner.clone(),
    };
    let tools = tool_picker::compose(
        &config,
        owner.as_ref(),
        &picked(&form.checks),
        &split_list(&form.tools),
    );
    let change = AgentEdit {
        id: agent.clone(),
        name: form.name.clone(),
        owner,
        disabled: if pages.section.is_mine() {
            found.disabled
        } else {
            form.disabled.is_some()
        },
        models: split_list(&form.models),
        tools,
        ask: split_list(&form.ask),
        environments: environment_picker::compose(&picked_environments(&form.checks)),
        advanced,
        // Browsers submit a textarea's line breaks as CRLF; the file keeps plain LF.
        soul: form.soul.replace("\r\n", "\n"),
        version: form.version.clone(),
    };
    match pages.manager.edit(&change).await {
        Ok(edited) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), edited.id)).into_response()
        }
        Err(
            err @ (EditError::NotFound(_)
            | EditError::Io { .. }
            | EditError::Task(_)
            | EditError::Database(_)),
        ) => edit_failed(&err, &agent),
        Err(err) => {
            let stale = matches!(err, EditError::Stale);
            let status = match err {
                EditError::Stale | EditError::Unsupported(_) | EditError::OwnerChange(_) => {
                    StatusCode::CONFLICT
                }
                _ => StatusCode::BAD_REQUEST,
            };
            let response = render_edit_form(
                &pages,
                &user,
                &agent,
                &form,
                Some(err.form_message()),
                stale,
            )
            .await;
            with_status(response, status)
        }
    }
}

/// Where removed agents go, under the data root (shown on the pages).
const TRASH: &str = "trash/agents";

#[derive(Template)]
#[template(path = "web/admin_agent_remove.html")]
struct RemovePage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    id: String,
    label: String,
    routes: Vec<RouteLink>,
    channel_routes: Vec<ChannelRouteLink>,
    /// How many routes on other users' channels name the agent, which a member isn't shown.
    other_channel_routes: usize,
    runtime_jobs: usize,
    config_jobs: usize,
    busy: bool,
    trash: &'static str,
    error: Option<String>,
}

/// A route that keeps an agent from being removed.
struct RouteLink {
    id: String,
    position: usize,
    criteria: String,
}

/// A route of a user's channel that names an agent. It doesn't keep the agent from being removed:
/// it is left pointing nowhere.
struct ChannelRouteLink {
    /// Where its owner changes it: the page of the channel, for the member who owns it. An admin
    /// has none.
    href: Option<String>,
    position: usize,
    /// The channel's name, as its owner calls it.
    channel: String,
    /// Who owns the channel, as the pages name a user. `None` if the name has no owner.
    owner: Option<String>,
    criteria: String,
}

#[derive(Template)]
#[template(path = "web/admin_agent_removed.html")]
struct RemovedPage {
    shell: Shell,
    base: &'static str,
    mine: bool,
    id: String,
    label: String,
    trash: String,
    runtime_jobs: usize,
    config_jobs: usize,
    jobs_error: Option<String>,
}

/// The confirmation page for `preview`'s agent, with `error` if a removal was just refused.
fn confirm_page(
    pages: &AgentPages,
    user: &WebUser,
    preview: RemovalPreview,
    error: Option<String>,
) -> Response {
    let config = pages.manager.config().get();
    let users = pages.app.inner.channel.users().get();
    // A member sees the routes of their own channels, with where to change them, and only how
    // many there are on other users' channels: the channel, its owner and its rules are not
    // theirs to see. An admin sees every one.
    let (channel_routes, others): (Vec<_>, Vec<_>) =
        preview.channel_routes.into_iter().partition(|route| {
            !pages.section.is_mine() || route.channel.owner().as_ref() == Some(&user.user)
        });
    let other_channel_routes = others.len();
    http::render(&RemovePage {
        shell: Shell::new(user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        label: agent_label(&config, &preview.id),
        id: preview.id.to_string(),
        routes: preview
            .routes
            .into_iter()
            .map(|route| RouteLink {
                id: route.id.to_string(),
                position: route.position,
                criteria: route.criteria,
            })
            .collect(),
        channel_routes: channel_routes
            .into_iter()
            .map(|route| ChannelRouteLink {
                // A member's routes are on their own channels, which they can open. The routes
                // of users' channels have no page for an admin.
                href: pages
                    .section
                    .is_mine()
                    .then(|| format!("/channels/{}/routes", route.channel.own_name())),
                position: route.position,
                channel: route.channel.own_name().to_owned(),
                owner: route
                    .channel
                    .owner()
                    .map(|owner| owner_label(&users, Some(&owner))),
                criteria: route.criteria,
            })
            .collect(),
        other_channel_routes,
        runtime_jobs: preview.runtime_jobs,
        config_jobs: preview.config_jobs,
        busy: preview.busy,
        trash: TRASH,
        error,
    })
}

/// The page for a removal that failed for a reason that isn't the owner's to fix.
fn remove_failed(error: &RemoveError, id: &str) -> Response {
    match error {
        RemoveError::NotFound(_) => error_page(
            StatusCode::NOT_FOUND,
            "No such agent",
            "There is no agent with that name.",
        ),
        other => {
            error!(agent = %id, error = %other, "removing an agent failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Agent not removed",
                "Doozers couldn't move the agent's files or read what it needs. Nothing was changed. The error is in its log.",
            )
        }
    }
}

/// `GET /admin/agents/<agent>/remove` or `/agents/<agent>/remove`: what removing the agent would
/// do, and the button.
async fn remove_page(
    State(pages): State<AgentPages>,
    user: WebUser,
    Path(agent): Path<String>,
) -> Response {
    if let Err(response) = pages.agent(&user, &agent) {
        return *response;
    }
    match pages.manager.removal_preview(&agent).await {
        Ok(preview) => confirm_page(&pages, &user, preview, None),
        Err(err) => remove_failed(&err, &agent),
    }
}

/// `POST /admin/agents/<agent>/remove` or `/agents/<agent>/remove` (CSRF-checked): removes the
/// agent and says what happened. A removal that is refused (routes name the agent, or it's busy)
/// shows the confirmation page again with why (409), and nothing changes.
async fn remove(
    State(pages): State<AgentPages>,
    user: WebUser,
    Path(agent): Path<String>,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Response {
    if let Err(response) = pages.agent(&user, &agent) {
        return *response;
    }
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let label = AgentId::new(&agent)
        .map(|id| agent_label(&pages.manager.config().get(), &id))
        .unwrap_or_else(|_| agent.clone());
    let removed = if pages.section.is_mine() {
        pages.manager.remove_owned_by(&agent, &user.user).await
    } else {
        pages.manager.remove(&agent).await
    };
    match removed {
        Ok(Removed {
            trash,
            runtime_jobs,
            config_jobs,
            jobs_error,
        }) => http::render(&RemovedPage {
            shell: Shell::new(&user, pages.section.nav()),
            base: pages.section.base(),
            mine: pages.section.is_mine(),
            id: agent,
            label,
            trash: trash.display().to_string(),
            runtime_jobs,
            config_jobs,
            jobs_error,
        }),
        Err(err) if err.is_blocked() && !matches!(err, RemoveError::NotFound(_)) => {
            let message = err.to_string();
            match pages.manager.removal_preview(&agent).await {
                Ok(preview) => {
                    let mut response = confirm_page(&pages, &user, preview, Some(message));
                    if response.status().is_success() {
                        *response.status_mut() = StatusCode::CONFLICT;
                    }
                    response
                }
                Err(err) => remove_failed(&err, &agent),
            }
        }
        Err(err) => remove_failed(&err, &agent),
    }
}

/// A form with nothing but the CSRF token.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CsrfForm {
    csrf: Option<String>,
}

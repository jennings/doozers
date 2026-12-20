//! The Providers pages: every model provider, one provider's settings, and the forms that add,
//! edit, rename, restart, and remove a provider while the core runs. Next to the toolset pages
//! (`toolsets.rs`), and like them: behind the login, every answer `no-store`, every change a
//! CSRF-checked form post.
//!
//! Two sets of the same pages are mounted ([`Section`]), as for the agents (`agents.rs`):
//! `/admin/providers` for admins, over the global providers every agent may use, and `/providers`
//! for every user, over the providers they own, which only their own agents use (`my:<name>`).
//!
//! A change is made by the [`InstanceManager`] over the [`ProviderHost`], which validates it,
//! stores it, and registers the provider. A user's providers go through
//! [`InstanceManager::owned_by`], so a handler can't reach another owner's. The forms are built
//! from the plugin's settings fields by [`instance_form`](super::instance_form). No page shows a
//! secret value: an API key or a header value goes into a write-only box that the manager stores
//! in the secret store, the pages only say whether one is stored, and an edit that leaves the box
//! blank keeps it.
//!
//! A provider that doesn't run (its plugin was removed from `doozers.toml`, or its settings stopped
//! validating) is listed as disabled with the reason, keeps its values, and can be restarted,
//! renamed, or removed. It can't be edited while its plugin is missing, because there are no
//! fields to build the form from.
//!
//! The OpenAI-compatible provider's `models` setting, a table of model ids to settings of their
//! own, has a Models section on its form: a row for each model, and a blank one to add.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_store::Access;
use doozers_types::{Timestamp, UserId};
use serde_json::{Map, Value};
use tracing::error;

use super::admin::{forbidden, may_administer};
use super::agents::owner_label;
use super::auth::{WebUser, check_csrf};
use super::instance_form::{
    self, Choice, FieldError, FieldView, FormView, KindLabels, Setting, settings_of,
};
use super::pages::{WebApp, agent_label, error_page, no_store};
use super::shell::{Nav, Shell};
use super::times::TimeView;
use super::user_instances::{self, PROVIDERS, Section as UserSection};
use crate::config::{Config, LiveConfig, USER_PREFIX};
use crate::http::{self, RouterBuilder};
use crate::instances::{
    AgentRewritten, InstanceError, InstanceManager, InstanceStatus, InstanceView, OwnedInstances,
    RenamePreview, Renamed, Settings,
};
use crate::providers::ProviderHost;

type Manager = InstanceManager<ProviderHost>;

/// Which provider pages: the admin's, over the global providers, or the signed-in user's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    /// `/admin/providers`: admins only, the global providers.
    Admin,
    /// `/providers`: every user, the providers they own.
    Mine,
}

impl Section {
    /// The address of the section's list; every page of it is under this.
    fn base(self) -> &'static str {
        match self {
            Self::Admin => "/admin/providers",
            Self::Mine => "/providers",
        }
    }

    /// The address of the section's agent pages, where the agents that use a provider are.
    fn agents_base(self) -> &'static str {
        match self {
            Self::Admin => "/admin/agents",
            Self::Mine => "/agents",
        }
    }

    fn nav(self) -> Nav {
        match self {
            Self::Admin => Nav::Providers,
            Self::Mine => Nav::MyProviders,
        }
    }

    fn is_mine(self) -> bool {
        self == Self::Mine
    }

    /// What the section's provider forms say.
    fn labels(self) -> &'static KindLabels {
        match self {
            Self::Admin => &ADMIN_KIND,
            Self::Mine => &MINE_KIND,
        }
    }

    /// What a model of the provider `name` is written after: `name/` for a global provider,
    /// `my:name/` for a user's.
    fn reference_prefix(self, name: &str) -> String {
        match self {
            Self::Admin => format!("{name}/"),
            Self::Mine => format!("{USER_PREFIX}{name}/"),
        }
    }
}

/// The Providers pages' state.
#[derive(Clone)]
struct ProviderPages {
    app: WebApp,
    manager: Arc<Manager>,
    config: LiveConfig,
    section: Section,
}

/// The providers a page works on: the global ones, or the signed-in user's own. Both run the same
/// operations of the manager.
enum Providers<'a> {
    Global(&'a Manager),
    Owned(OwnedInstances<'a, ProviderHost>),
}

impl Providers<'_> {
    async fn list(&self) -> Result<Vec<InstanceView>, InstanceError> {
        match self {
            Self::Global(manager) => manager.list().await,
            Self::Owned(owned) => owned.list().await,
        }
    }

    async fn get(&self, name: &str) -> Result<InstanceView, InstanceError> {
        match self {
            Self::Global(manager) => manager.get(name).await,
            Self::Owned(owned) => owned.get(name).await,
        }
    }

    /// Adds the provider. `access` is who may use a global one, stored with it: a member's own
    /// provider has none.
    async fn add(
        &self,
        plugin: &str,
        name: &str,
        input: Settings,
        access: Option<Access>,
    ) -> Result<InstanceView, InstanceError> {
        match (self, access) {
            (Self::Global(manager), Some(access)) => {
                manager.add_with_access(plugin, name, input, access).await
            }
            (Self::Global(manager), None) => manager.add(plugin, name, input).await,
            (Self::Owned(owned), _) => owned.add(plugin, name, input).await,
        }
    }

    async fn update(
        &self,
        name: &str,
        input: Settings,
        expected: Option<Timestamp>,
    ) -> Result<InstanceView, InstanceError> {
        match self {
            Self::Global(manager) => manager.update(name, input, expected).await,
            Self::Owned(owned) => owned.update(name, input, expected).await,
        }
    }

    async fn remove(&self, name: &str) -> Result<(), InstanceError> {
        match self {
            Self::Global(manager) => manager.remove(name).await,
            Self::Owned(owned) => owned.remove(name).await,
        }
    }

    async fn restart(&self, name: &str) -> Result<InstanceView, InstanceError> {
        match self {
            Self::Global(manager) => manager.restart(name).await,
            Self::Owned(owned) => owned.restart(name).await,
        }
    }

    async fn rename_preview(&self, old: &str, new: &str) -> Result<RenamePreview, InstanceError> {
        match self {
            Self::Global(manager) => manager.rename_preview(old, new).await,
            Self::Owned(owned) => owned.rename_preview(old, new).await,
        }
    }

    async fn rename(&self, old: &str, new: &str) -> Result<Renamed, InstanceError> {
        match self {
            Self::Global(manager) => manager.rename(old, new).await,
            Self::Owned(owned) => owned.rename(old, new).await,
        }
    }
}

impl ProviderPages {
    /// The answer for a user who may not use this section's pages, if they may not: admins only
    /// for [`Section::Admin`].
    fn gate(&self, user: &WebUser) -> Result<(), Box<Response>> {
        if self.section == Section::Admin && !may_administer(user) {
            return Err(Box::new(forbidden()));
        }
        Ok(())
    }

    /// The providers this section shows `user`: the global ones, or their own.
    fn providers<'a>(&'a self, user: &'a WebUser) -> Providers<'a> {
        match self.section {
            Section::Admin => Providers::Global(&self.manager),
            Section::Mine => Providers::Owned(self.manager.owned_by(&user.user)),
        }
    }
}

impl WebApp {
    /// Adds the Providers pages to `builder`, changing providers with `manager`, behind the same
    /// authentication middleware as the chat pages. The admin's are at `/admin/providers` and each
    /// user's own at `/providers`. The pages read this app's running configuration for the agents
    /// that name a provider, which should be the one `manager` renames them in. Every answer on
    /// these routes is `no-store`.
    pub fn install_providers(
        &self,
        builder: RouterBuilder,
        manager: Arc<InstanceManager<ProviderHost>>,
    ) -> RouterBuilder {
        let section = |section| {
            provider_routes()
                .with_state(ProviderPages {
                    app: self.clone(),
                    manager: manager.clone(),
                    config: self.inner.agents.clone(),
                    section,
                })
                .route_layer(from_fn_with_state(self.clone(), super::login::authenticate))
                .route_layer(map_response(async |response: Response| no_store(response)))
        };
        let users_of = user_instances::routes(self, manager.clone(), &PROVIDERS);
        builder.merge(
            Router::new()
                .nest("/admin", section(Section::Admin).merge(users_of))
                .merge(section(Section::Mine)),
        )
    }
}

/// The routes of a section, under `/providers`; the admin's are nested under `/admin`.
fn provider_routes() -> Router<ProviderPages> {
    Router::new()
        .route("/providers", get(list_page).post(create))
        .route("/providers/new", get(new_page))
        .route("/providers/{name}", get(detail_page))
        .route("/providers/{name}/edit", get(edit_page).post(update))
        .route("/providers/{name}/rename", get(rename_page).post(rename))
        .route("/providers/{name}/remove", get(remove_page).post(remove))
        .route("/providers/{name}/restart", post(restart))
}

/// The page for a failed read or a change that has no form to show: 404 for a provider that is
/// gone, the reason as a 409 for what the admin can act on, a logged 500 for anything else.
fn failed(err: &InstanceError, title: &str) -> Response {
    match err {
        InstanceError::NotFound => error_page(
            StatusCode::NOT_FOUND,
            "No such provider",
            "That provider no longer exists. It may have been removed on another page. Go back to the list of providers.",
        ),
        err if err.is_invalid_input() => error_page(StatusCode::CONFLICT, title, &err.to_string()),
        err => {
            error!(error = %err, "changing the providers failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "Doozers couldn't use its providers. The error is in its log.",
            )
        }
    }
}

/// The state of a provider as a pill says it.
fn state_of(status: &InstanceStatus) -> (&'static str, &'static str, Option<String>) {
    match status {
        InstanceStatus::Running => ("running", "ok", None),
        InstanceStatus::Disabled(reason) => ("disabled", "warn", Some(reason.clone())),
        // A provider never starts slowly, backs off, or fails: it is registered or disabled.
        _ => ("running", "ok", None),
    }
}

/// A provider in the list.
struct ProviderRow {
    name: String,
    plugin: String,
    state: &'static str,
    class: &'static str,
    reason: Option<String>,
}

#[derive(Template)]
#[template(path = "web/admin_providers.html")]
struct ProvidersPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    providers: Vec<ProviderRow>,
    /// The providers users own, for an admin.
    user_instances: UserSection,
}

/// `GET /admin/providers` or `/providers`: the providers with their plugin, their state, and why
/// one is disabled. An admin's lists the global providers, then the ones users own with their
/// owners; a user's lists the ones they own.
async fn list_page(State(pages): State<ProviderPages>, user: WebUser) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let views = match pages.providers(&user).list().await {
        Ok(views) => views,
        Err(err) => return failed(&err, "Providers unavailable"),
    };
    let providers = views
        .into_iter()
        .map(|view| {
            let (state, class, reason) = state_of(&view.status);
            ProviderRow {
                name: view.name,
                plugin: view.plugin,
                state,
                class,
                reason,
            }
        })
        .collect();
    let user_instances = match pages.section {
        Section::Admin => match pages.manager.list_user_instances().await {
            Ok(views) => UserSection::of(&PROVIDERS, views, &pages.app.inner.channel.users().get()),
            Err(err) => return failed(&err, "Providers unavailable"),
        },
        Section::Mine => UserSection::none(&PROVIDERS),
    };
    http::render(&ProvidersPage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        providers,
        user_instances,
    })
}

/// A model of the provider's `models` setting, for the detail page.
struct ModelFacts {
    id: String,
    settings: String,
}

fn model_facts(settings: &Value) -> Vec<ModelFacts> {
    settings
        .get("models")
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .map(|(id, model)| {
                    let parts: Vec<String> = model
                        .as_object()
                        .into_iter()
                        .flatten()
                        .map(|(key, value)| match value {
                            Value::Array(items) => format!(
                                "{key}: {}",
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ),
                            Value::String(text) => format!("{key}: {text}"),
                            other => format!("{key}: {other}"),
                        })
                        .collect();
                    ModelFacts {
                        id: id.clone(),
                        settings: parts.join("; "),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// An agent that names the provider in a model.
struct Mention {
    id: String,
    label: String,
    /// The `<provider>/<model>` entries of `models`, `compaction_model`, and the jobs' `model`.
    models: Vec<String>,
    /// Its owner may not use the provider, so its turns fail with the reason.
    blocked: bool,
}

/// The agents whose `models`, `compaction_model`, or a job's `model` name the provider `name`: the
/// global provider of that name for [`Section::Admin`], and for [`Section::Mine`] the user's own,
/// in their agents (`my:<name>`). `access` is who may use the global provider in their own
/// agents, which marks the agents whose owner may not.
fn mentions(
    config: &Config,
    section: Section,
    user: &UserId,
    name: &str,
    access: &Access,
) -> Vec<Mention> {
    config
        .agents
        .values()
        .filter(|agent| !section.is_mine() || agent.owner.as_ref() == Some(user))
        .filter_map(|agent| {
            let jobs = agent.jobs.iter().filter_map(|job| job.model.as_ref());
            let mut models: Vec<String> = Vec::new();
            for model in agent
                .models
                .iter()
                .chain(&agent.compaction_model)
                .chain(jobs)
            {
                let text = model.to_string();
                if model.user == section.is_mine()
                    && model.provider.as_str() == name
                    && !models.contains(&text)
                {
                    models.push(text);
                }
            }
            (!models.is_empty()).then(|| Mention {
                id: agent.id.to_string(),
                label: agent_label(config, &agent.id),
                models,
                blocked: !section.is_mine()
                    && agent
                        .owner
                        .as_ref()
                        .is_some_and(|owner| !access.allows(owner)),
            })
        })
        .collect()
}

/// Who may use a global provider in their own agents, as the detail page says it.
struct AccessFacts {
    everyone: bool,
    /// The users listed, as the pages name them.
    users: Vec<String>,
}

#[derive(Template)]
#[template(path = "web/admin_provider.html")]
struct ProviderPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    agents_base: &'static str,
    mine: bool,
    name: String,
    reference_prefix: String,
    plugin: String,
    state: &'static str,
    class: &'static str,
    reason: Option<String>,
    created: TimeView,
    updated: TimeView,
    settings: Vec<Setting>,
    models: Vec<ModelFacts>,
    /// Who may use it, for a global provider.
    access: Option<AccessFacts>,
    agents: Vec<Mention>,
}

/// `GET /admin/providers/<name>` or `/providers/<name>`: the settings (a secret only as stored or
/// not), whether it runs, the models it has settings for, who may use it, the agents that use it,
/// and the buttons.
async fn detail_page(
    State(pages): State<ProviderPages>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let view = match pages.providers(&user).get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Provider unavailable"),
    };
    let access = match pages.section {
        Section::Admin => match pages.manager.access(&view.name).await {
            Ok(access) => access,
            Err(err) => return failed(&err, "Provider unavailable"),
        },
        Section::Mine => Access::Everyone,
    };
    let facts = (pages.section == Section::Admin).then(|| {
        let directory = pages.app.inner.channel.users().get();
        AccessFacts {
            everyone: access.is_everyone(),
            users: match &access {
                Access::Everyone => Vec::new(),
                Access::Users(users) => users
                    .iter()
                    .map(|id| owner_label(&directory, Some(id)))
                    .collect(),
            },
        }
    });
    let times = pages.app.times(&user.user);
    let (state, class, reason) = state_of(&view.status);
    http::render(&ProviderPage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        agents_base: pages.section.agents_base(),
        mine: pages.section.is_mine(),
        settings: settings_of(&view, &["models"]),
        models: model_facts(&view.settings),
        access: facts,
        agents: mentions(
            &pages.config.get(),
            pages.section,
            &user.user,
            &view.name,
            &access,
        ),
        created: times.show(view.created_at),
        updated: times.show(view.updated_at),
        reference_prefix: pages.section.reference_prefix(&view.name),
        name: view.name,
        plugin: view.plugin,
        state,
        class,
        reason,
    })
}

/// A plugin to pick on the page that adds a provider.
struct PluginChoice {
    name: String,
    /// Why it can't be used, if it can't.
    unavailable: Option<String>,
}

#[derive(Template)]
#[template(path = "web/admin_provider_new.html")]
struct PickPage {
    shell: Shell,
    base: &'static str,
    plugins: Vec<PluginChoice>,
}

/// One model of the Models section, as its row shows it.
struct ModelRow {
    n: usize,
    id: String,
    context_window: String,
    max_tokens: String,
    media_types: String,
    reasoning: Vec<Choice>,
}

const MODEL_COLUMNS: [&str; 4] = ["context_window", "max_tokens", "media_types", "reasoning"];

fn tri_state(current: &str) -> Vec<Choice> {
    [("", "Default"), ("true", "Yes"), ("false", "No")]
        .into_iter()
        .map(|(value, label)| Choice {
            value: value.to_owned(),
            label: label.to_owned(),
            selected: value == current,
        })
        .collect()
}

fn model_row(n: usize, id: &str, settings: &Map<String, Value>) -> ModelRow {
    let text = |key: &str| match settings.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    ModelRow {
        n,
        id: id.to_owned(),
        context_window: text("context_window"),
        max_tokens: text("max_tokens"),
        media_types: text("media_types"),
        reasoning: tri_state(&text("reasoning")),
    }
}

/// The rows of the Models section for the stored `models`, and a blank one to add a model.
fn model_rows(settings: &Value) -> Vec<ModelRow> {
    let mut rows: Vec<ModelRow> = settings
        .get("models")
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .enumerate()
                .map(|(n, (id, model))| {
                    let empty = Map::new();
                    model_row(n, id, model.as_object().unwrap_or(&empty))
                })
                .collect()
        })
        .unwrap_or_default();
    rows.push(model_row(rows.len(), "", &Map::new()));
    rows
}

/// The indices of the model rows a form posted, in order.
fn posted_rows(posted: &HashMap<String, String>) -> Vec<usize> {
    let mut rows: Vec<usize> = posted
        .keys()
        .filter_map(|name| name.strip_prefix("model.")?.split('.').next()?.parse().ok())
        .collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// The models a form posted, as the `models` setting. `None` if no model has a row, which clears
/// the setting.
///
/// # Errors
///
/// A row without an id but with settings, an id twice, and a number that isn't one.
fn parse_models(posted: &HashMap<String, String>) -> Result<Option<Value>, Vec<FieldError>> {
    let text = |n: usize, key: &str| {
        posted
            .get(&format!("model.{n}.{key}"))
            .map_or("", |text| text.trim())
    };
    let mut models = Map::new();
    let mut errors = Vec::new();
    for n in posted_rows(posted) {
        let id = text(n, "id");
        let blank = MODEL_COLUMNS.iter().all(|key| text(n, key).is_empty());
        if id.is_empty() {
            if !blank {
                errors.push(FieldError {
                    key: "models".to_owned(),
                    reason: "a model with settings needs an id".to_owned(),
                });
            }
            continue;
        }
        if models.contains_key(id) {
            errors.push(FieldError {
                key: "models".to_owned(),
                reason: format!("the model `{id}` is listed twice"),
            });
            continue;
        }
        let mut model = Map::new();
        for key in ["context_window", "max_tokens"] {
            let value = text(n, key);
            if value.is_empty() {
                continue;
            }
            match value.parse::<u32>() {
                Ok(number) => {
                    model.insert(key.to_owned(), Value::from(number));
                }
                Err(_) => errors.push(FieldError {
                    key: "models".to_owned(),
                    reason: format!("`{id}`: {key} must be a whole number up to {}", u32::MAX),
                }),
            }
        }
        let types: Vec<Value> = text(n, "media_types")
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|part| !part.is_empty())
            .map(Value::from)
            .collect();
        if !types.is_empty() {
            model.insert("media_types".to_owned(), Value::Array(types));
        }
        match text(n, "reasoning") {
            "" => {}
            "true" => {
                model.insert("reasoning".to_owned(), Value::Bool(true));
            }
            "false" => {
                model.insert("reasoning".to_owned(), Value::Bool(false));
            }
            _ => errors.push(FieldError {
                key: "models".to_owned(),
                reason: format!("`{id}`: choose yes, no, or the default for reasoning"),
            }),
        }
        models.insert(id.to_owned(), Value::Object(model));
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok((!models.is_empty()).then_some(Value::Object(models)))
}

/// The rows of the Models section as they were posted, and a blank one, with the problems of the
/// models listed.
fn posted_model_rows(posted: &HashMap<String, String>) -> Vec<ModelRow> {
    let text = |n: usize, key: &str| {
        posted
            .get(&format!("model.{n}.{key}"))
            .cloned()
            .unwrap_or_default()
    };
    let mut rows: Vec<ModelRow> = posted_rows(posted)
        .into_iter()
        .map(|n| ModelRow {
            n,
            id: text(n, "id"),
            context_window: text(n, "context_window"),
            max_tokens: text(n, "max_tokens"),
            media_types: text(n, "media_types"),
            reasoning: tri_state(&text(n, "reasoning")),
        })
        .filter(|row| {
            !(row.id.trim().is_empty()
                && row.context_window.trim().is_empty()
                && row.max_tokens.trim().is_empty()
                && row.media_types.trim().is_empty()
                && row
                    .reasoning
                    .iter()
                    .all(|c| !c.selected || c.value.is_empty()))
        })
        .collect();
    let next = rows.iter().map(|row| row.n + 1).max().unwrap_or(0);
    rows.push(model_row(next, "", &Map::new()));
    rows
}

/// The Models section of the form of a plugin that keeps a `models` setting.
#[derive(Template)]
#[template(path = "web/admin_provider_models.html")]
struct ModelsSection {
    rows: Vec<ModelRow>,
    error: Option<String>,
}

/// What the form is shown as: the values, and what is wrong with them.
struct FormState {
    name: String,
    plugin: String,
    updated_at: String,
    fields: Vec<FieldView>,
    models: Option<Vec<ModelRow>>,
    models_error: Option<String>,
    /// Who may use the provider, on the admin's form.
    access: Option<AccessSection>,
    problem: Option<Problem>,
    notice: Option<String>,
}

/// One user on the access section's list.
struct AccessUser {
    id: String,
    label: String,
    checked: bool,
}

/// The Access section of the admin's form: who may use the global provider in their own agents.
#[derive(Template)]
#[template(path = "web/admin_provider_access.html")]
struct AccessSection {
    /// Whether only the users ticked may.
    listed: bool,
    users: Vec<AccessUser>,
}

/// The name of the box that ticks a user of the access list.
const ACCESS_USER_PREFIX: &str = "access_user:";

impl ProviderPages {
    /// The access section as `access` has it, on the admin's pages. `None` on a user's: a user's
    /// own provider is used by their agents only.
    fn access_section(&self, access: &Access) -> Option<AccessSection> {
        let (listed, ticked) = match access {
            Access::Everyone => (false, BTreeSet::new()),
            Access::Users(users) => (true, users.iter().map(ToString::to_string).collect()),
        };
        self.access_choices(listed, &ticked)
    }

    /// The access section as a form posted it, shown again.
    fn posted_access(&self, posted: &HashMap<String, String>) -> Option<AccessSection> {
        let ticked = posted
            .keys()
            .filter_map(|key| key.strip_prefix(ACCESS_USER_PREFIX))
            .map(str::to_owned)
            .collect();
        self.access_choices(
            posted.get("access").is_some_and(|mode| mode == "listed"),
            &ticked,
        )
    }

    /// Every user as a box to tick, and a ticked id that is no user (a removed user, or a posted
    /// id) so the form never drops it silently.
    fn access_choices(&self, listed: bool, ticked: &BTreeSet<String>) -> Option<AccessSection> {
        if self.section != Section::Admin {
            return None;
        }
        let directory = self.app.inner.channel.users().get();
        let mut users: Vec<AccessUser> = directory
            .users()
            .iter()
            .map(|user| AccessUser {
                id: user.id.to_string(),
                label: owner_label(&directory, Some(&user.id)),
                checked: ticked.contains(user.id.as_str()),
            })
            .collect();
        for id in ticked {
            if !users.iter().any(|user| user.id == *id) {
                users.push(AccessUser {
                    id: id.clone(),
                    label: format!("{id} (not a user)"),
                    checked: true,
                });
            }
        }
        Some(AccessSection { listed, users })
    }

    /// The access a posted admin form chose, or why it is refused. `None` if the form has no
    /// access section, which leaves the access as it is.
    fn parse_access(&self, posted: &HashMap<String, String>) -> Result<Option<Access>, String> {
        if self.section != Section::Admin {
            return Ok(None);
        }
        match posted.get("access").map(String::as_str) {
            None => Ok(None),
            Some("everyone") => Ok(Some(Access::Everyone)),
            Some("listed") => {
                let directory = self.app.inner.channel.users().get();
                let mut users = BTreeSet::new();
                for id in posted
                    .keys()
                    .filter_map(|key| key.strip_prefix(ACCESS_USER_PREFIX))
                {
                    let user = UserId::new(id)
                        .ok()
                        .filter(|user| directory.user(user).is_some())
                        .ok_or_else(|| format!("there is no user `{id}`"))?;
                    users.insert(user);
                }
                Ok(Some(Access::Users(users)))
            }
            Some(_) => Err("choose every user or the users listed".to_owned()),
        }
    }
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

/// What the admin's Model providers pages say on the form that adds or edits a provider.
const ADMIN_KIND: KindLabels = KindLabels {
    nav: Nav::Providers,
    plural: "Model providers",
    path: "/admin/providers",
    noun: "provider",
    new_title: "New provider",
    name_help_new: "Letters, digits, and <code>-</code>, such as <code>ollama</code>. Agents use it in their models (<code>ollama/qwen3:8b</code>). It can't be <code>new</code>.",
    name_help_edit: "The name can't be changed here. Agents use it in their models (<code>{name}/&lt;model id&gt;</code>).",
};

/// What a user's Model providers pages say on the same form.
const MINE_KIND: KindLabels = KindLabels {
    nav: Nav::MyProviders,
    plural: "Model providers",
    path: "/providers",
    noun: "provider",
    new_title: "New provider",
    name_help_new: "Letters, digits, and <code>-</code>, such as <code>ollama</code>. Your agents use it in their models (<code>my:ollama/qwen3:8b</code>). It can't be <code>new</code>.",
    name_help_edit: "The name can't be changed here. Your agents use it in their models (<code>my:{name}/&lt;model id&gt;</code>).",
};

fn render_form(user: &WebUser, section: Section, editing: bool, state: FormState) -> Response {
    // The sections that only some forms have: the Models of a plugin that keeps a `models`
    // setting, and who may use a global provider.
    let mut extra = String::new();
    if let Some(rows) = state.models {
        extra.push_str(
            &ModelsSection {
                rows,
                error: state.models_error,
            }
            .render()
            .unwrap_or_else(|error| {
                error!(%error, "cannot render the Models section");
                String::new()
            }),
        );
    }
    if let Some(access) = state.access {
        extra.push_str(&access.render().unwrap_or_else(|error| {
            error!(%error, "cannot render the Access section");
            String::new()
        }));
    }
    instance_form::render(
        user,
        section.labels(),
        editing,
        FormView {
            name: state.name,
            plugin: state.plugin,
            updated_at: state.updated_at,
            fields: state.fields,
            extra: (!extra.is_empty()).then_some(extra),
            stale: state.problem.as_ref().is_some_and(|problem| problem.stale),
            problem: state
                .problem
                .map(|problem| (problem.status, problem.message)),
            notice: state.notice,
        },
    )
}

/// Whether the plugin keeps a `models` setting beside its fields.
fn has_models(manager: &Manager, plugin: &str) -> bool {
    manager.extra_keys(plugin).contains(&"models")
}

/// `GET /admin/providers/new` or `/providers/new`: the plugins to choose from, or with
/// `?plugin=` the form for one, blank.
async fn new_page(
    State(pages): State<ProviderPages>,
    user: WebUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let manager = &pages.manager;
    if let Some(plugin) = query.get("plugin") {
        manager.refresh(plugin).await;
        return match manager.fields(plugin) {
            Ok(fields) => render_form(
                &user,
                pages.section,
                false,
                FormState {
                    name: String::new(),
                    plugin: plugin.clone(),
                    updated_at: String::new(),
                    fields: instance_form::from_settings(&fields, &Value::Null, &BTreeSet::new()),
                    models: has_models(manager, plugin).then(|| model_rows(&Value::Null)),
                    models_error: None,
                    access: pages.access_section(&Access::Everyone),
                    problem: None,
                    notice: None,
                },
            ),
            Err(reason) => error_page(StatusCode::BAD_REQUEST, "No such plugin", &reason),
        };
    }
    let names = manager.plugins();
    futures::future::join_all(names.iter().map(|name| manager.refresh(name))).await;
    let plugins = names
        .into_iter()
        .map(|name| PluginChoice {
            unavailable: manager.fields(&name).err(),
            name,
        })
        .collect();
    http::render(&PickPage {
        shell: Shell::new(&user, pages.section.nav()),
        base: pages.section.base(),
        plugins,
    })
}

/// What a posted form makes of the settings of a provider of `plugin`, or the form shown again
/// with the problems.
async fn read_form(
    pages: &ProviderPages,
    plugin: &str,
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
) -> Result<(Settings, Option<Access>), Box<FormState>> {
    pages.manager.refresh(plugin).await;
    let fields = match pages.manager.fields(plugin) {
        Ok(fields) => fields,
        Err(reason) => {
            return Err(Box::new(FormState {
                name: String::new(),
                plugin: plugin.to_owned(),
                updated_at: String::new(),
                fields: Vec::new(),
                models: None,
                models_error: None,
                access: None,
                problem: Some(Problem::invalid(reason)),
                notice: None,
            }));
        }
    };
    let models_wanted = has_models(&pages.manager, plugin);
    let mut errors = Vec::new();
    let mut values = match instance_form::parse(&fields, posted) {
        Ok(values) => values,
        Err(found) => {
            errors = found;
            Value::Object(Map::new())
        }
    };
    let mut models_error = None;
    if models_wanted {
        match parse_models(posted) {
            Ok(Some(models)) => {
                if let Some(object) = values.as_object_mut() {
                    object.insert("models".to_owned(), models);
                }
            }
            Ok(None) => {}
            Err(found) => {
                models_error = found.first().map(|error| error.reason.clone());
                errors.extend(found);
            }
        }
    }
    let access = match pages.parse_access(posted) {
        Ok(access) => access,
        Err(reason) => {
            errors.push(FieldError {
                key: "access".to_owned(),
                reason,
            });
            None
        }
    };
    if !errors.is_empty() {
        let message = errors
            .iter()
            .map(|error| format!("{}: {}", error.key, error.reason))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(Box::new(FormState {
            name: posted.get("name").cloned().unwrap_or_default(),
            plugin: plugin.to_owned(),
            updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
            fields: instance_form::from_posted(&fields, posted, stored, &errors),
            models: models_wanted.then(|| posted_model_rows(posted)),
            models_error,
            access: pages.posted_access(posted),
            problem: Some(Problem::invalid(message)),
            notice: None,
        }));
    }
    let clear = instance_form::cleared(&fields, posted);
    Ok((Settings { values, clear }, access))
}

/// The form shown again after the manager refused `err`, with what was posted.
fn refused(
    pages: &ProviderPages,
    plugin: &str,
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
    err: &InstanceError,
) -> Option<FormState> {
    let problem = Problem::of(err)?;
    let fields = pages.manager.fields(plugin).unwrap_or_default();
    let key_errors = match err {
        InstanceError::Invalid { key, reason } => instance_form::error_of(key, reason),
        _ => Vec::new(),
    };
    let models_error = match err {
        InstanceError::Invalid { key, reason } if key.starts_with("models") => Some(reason.clone()),
        _ => None,
    };
    Some(FormState {
        name: posted.get("name").cloned().unwrap_or_default(),
        plugin: plugin.to_owned(),
        updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
        fields: instance_form::from_posted(&fields, posted, stored, &key_errors),
        models: has_models(&pages.manager, plugin).then(|| posted_model_rows(posted)),
        models_error,
        access: pages.posted_access(posted),
        problem: Some(problem),
        notice: None,
    })
}

/// `POST /admin/providers` or `/providers` (CSRF-checked): adds the provider, then 303 to its
/// page. A form that isn't valid is shown again with the key and the reason; nothing is stored.
async fn create(
    State(pages): State<ProviderPages>,
    user: WebUser,
    headers: HeaderMap,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let plugin = posted
        .get("plugin")
        .map_or("", |plugin| plugin.trim())
        .to_owned();
    let name = posted.get("name").map_or("", |name| name.trim()).to_owned();
    let (settings, access) = match read_form(&pages, &plugin, &posted, &BTreeSet::new()).await {
        Ok(read) => read,
        Err(state) => return render_form(&user, pages.section, false, *state),
    };
    let added = match pages
        .providers(&user)
        .add(&plugin, &name, settings, access)
        .await
    {
        Ok(view) => view,
        Err(err) => {
            return match refused(&pages, &plugin, &posted, &BTreeSet::new(), &err) {
                Some(state) => render_form(&user, pages.section, false, state),
                None => failed(&err, "Provider not added"),
            };
        }
    };
    Redirect::to(&format!("{}/{}", pages.section.base(), added.name)).into_response()
}

/// `GET /admin/providers/<name>/edit` or `/providers/<name>/edit`: the form, filled in from the
/// stored settings (a secret only as stored), with the `updated_at` it was read at.
async fn edit_page(
    State(pages): State<ProviderPages>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let mut view = match pages.providers(&user).get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Provider not changed"),
    };
    if view.fields.is_empty() {
        // The plugin may only have been out of reach when Doozers asked last: ask again.
        pages.manager.refresh(&view.plugin).await;
        view = match pages.providers(&user).get(&name).await {
            Ok(view) => view,
            Err(err) => return failed(&err, "Provider not changed"),
        };
    }
    if let InstanceStatus::Disabled(reason) = &view.status
        && view.fields.is_empty()
    {
        return error_page(
            StatusCode::CONFLICT,
            "Provider not changed",
            &format!("It can't be edited until its plugin is back: {reason}"),
        );
    }
    let notice = match &view.status {
        InstanceStatus::Disabled(reason) => Some(format!(
            "This provider is disabled: {reason}. Saving starts it if the settings are valid."
        )),
        // A provider is a client of an HTTP API: it never starts, backs off, or fails.
        _ => None,
    };
    let models = has_models(&pages.manager, &view.plugin).then(|| model_rows(&view.settings));
    let access = match pages.section {
        Section::Admin => match pages.manager.access(&view.name).await {
            Ok(access) => pages.access_section(&access),
            Err(err) => return failed(&err, "Provider not changed"),
        },
        Section::Mine => None,
    };
    render_form(
        &user,
        pages.section,
        true,
        FormState {
            fields: instance_form::from_settings(&view.fields, &view.settings, &view.secrets_set),
            name: view.name,
            plugin: view.plugin,
            updated_at: view.updated_at.to_string(),
            models,
            models_error: None,
            access,
            problem: None,
            notice,
        },
    )
}

/// `POST /admin/providers/<name>/edit` or `/providers/<name>/edit` (CSRF-checked): replaces the
/// settings and restarts the provider with them, then 303 to its page. A form that isn't valid is
/// shown again with the key and the reason; one for a provider that changed since the form was
/// loaded is a 409 with a link to reload it.
async fn update(
    State(pages): State<ProviderPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(mut posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let providers = pages.providers(&user);
    let view = match providers.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Provider not changed"),
    };
    posted.insert("name".to_owned(), view.name.clone());
    let expected = match posted.get("updated_at").map(|at| at.trim()) {
        None | Some("") => None,
        Some(at) => match at.parse::<Timestamp>() {
            Ok(at) => Some(at),
            Err(_) => {
                let mut state = reshown(&pages, &view, &posted);
                state.problem = Some(Problem::invalid(
                    "the form's updated_at isn't a time: reload the form".to_owned(),
                ));
                return render_form(&user, pages.section, true, state);
            }
        },
    };
    let (settings, access) = match read_form(&pages, &view.plugin, &posted, &view.secrets_set).await
    {
        Ok(read) => read,
        Err(mut state) => {
            state.name.clone_from(&view.name);
            return render_form(&user, pages.section, true, *state);
        }
    };
    let updated = match providers.update(&view.name, settings, expected).await {
        Ok(updated) => updated,
        Err(err) => {
            return match refused(&pages, &view.plugin, &posted, &view.secrets_set, &err) {
                Some(state) => render_form(&user, pages.section, true, state),
                None => failed(&err, "Provider not changed"),
            };
        }
    };
    if let Some(access) = access
        && let Err(err) = pages.manager.set_access(&updated.name, access).await
    {
        return failed(&err, "Provider changed, but not who may use it");
    }
    Redirect::to(&format!("{}/{}", pages.section.base(), updated.name)).into_response()
}

/// The form of `view` shown again with what was posted.
fn reshown(
    pages: &ProviderPages,
    view: &InstanceView,
    posted: &HashMap<String, String>,
) -> FormState {
    FormState {
        name: view.name.clone(),
        plugin: view.plugin.clone(),
        updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
        fields: instance_form::from_posted(&view.fields, posted, &view.secrets_set, &[]),
        // Whether the plugin has the section doesn't depend on there being any model stored.
        models: has_models(&pages.manager, &view.plugin).then(|| posted_model_rows(posted)),
        models_error: None,
        access: pages.posted_access(posted),
        problem: None,
        notice: None,
    }
}

#[derive(Template)]
#[template(path = "web/admin_provider_remove.html")]
struct RemovePage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    agents_base: &'static str,
    mine: bool,
    name: String,
    agents: Vec<Mention>,
}

/// `GET /admin/providers/<name>/remove` or `/providers/<name>/remove`: what removing does, the
/// agents that use the provider, and the button. Nothing happens until the form is posted.
async fn remove_page(
    State(pages): State<ProviderPages>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let view = match pages.providers(&user).get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Provider not removed"),
    };
    http::render(&RemovePage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        agents_base: pages.section.agents_base(),
        mine: pages.section.is_mine(),
        agents: mentions(
            &pages.config.get(),
            pages.section,
            &user.user,
            &view.name,
            &Access::Everyone,
        ),
        name: view.name,
    })
}

/// `POST /admin/providers/<name>/remove` or `/providers/<name>/remove` (CSRF-checked): removes the
/// provider and its secrets, then 303 to the list.
async fn remove(
    State(pages): State<ProviderPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    match pages.providers(&user).remove(&name).await {
        Ok(()) => Redirect::to(pages.section.base()).into_response(),
        Err(err) => failed(&err, "Provider not removed"),
    }
}

/// An agent whose models a rename rewrites.
struct AgentRow {
    id: String,
    label: String,
    changes: usize,
}

/// A rename that went wrong on the server's side: the step, why, and what couldn't be undone.
struct RenameFailure {
    step: String,
    error: String,
    undo_errors: Vec<String>,
}

/// What the rename page shows besides the form.
enum RenameState {
    Form,
    Preview(Vec<AgentRow>),
    Refused(StatusCode, String),
    Failed(RenameFailure),
}

#[derive(Template)]
#[template(path = "web/admin_provider_rename.html")]
struct RenamePage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    agents_base: &'static str,
    mine: bool,
    name: String,
    /// What the owner typed as the new name.
    new: String,
    error: Option<String>,
    failure: Option<RenameFailure>,
    preview: Option<Vec<AgentRow>>,
}

fn agent_rows(config: &Config, changes: &[AgentRewritten]) -> Vec<AgentRow> {
    changes
        .iter()
        .map(|change| AgentRow {
            id: change.agent.to_string(),
            label: agent_label(config, &change.agent),
            changes: change.changes,
        })
        .collect()
}

fn render_rename(
    user: &WebUser,
    section: Section,
    name: &str,
    new: &str,
    state: RenameState,
) -> Response {
    let (status, error, failure, preview) = match state {
        RenameState::Form => (StatusCode::OK, None, None, None),
        RenameState::Preview(agents) => (StatusCode::OK, None, None, Some(agents)),
        RenameState::Refused(status, reason) => (status, Some(reason), None, None),
        RenameState::Failed(failure) => {
            (StatusCode::INTERNAL_SERVER_ERROR, None, Some(failure), None)
        }
    };
    let mut response = http::render(&RenamePage {
        shell: Shell::new(user, section.nav()),
        csrf: &user.csrf,
        base: section.base(),
        agents_base: section.agents_base(),
        mine: section.is_mine(),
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
/// and the reason (400 for a name that isn't valid, 409 for one that is taken, 500 for a failed
/// step), or [`failed`]'s page for a provider that is gone.
fn rename_problem(
    user: &WebUser,
    section: Section,
    name: &str,
    new: &str,
    err: &InstanceError,
) -> Response {
    let state = match err {
        InstanceError::Refused { reason } => {
            RenameState::Refused(StatusCode::BAD_REQUEST, reason.clone())
        }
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
            None => return failed(err, "Provider not renamed"),
        },
    };
    render_rename(user, section, name, new, state)
}

/// `GET /admin/providers/<name>/rename` or `/providers/<name>/rename`: the form for the new name.
/// With `?new=`, the agents whose models would change, and the button that renames. Nothing is
/// changed.
async fn rename_page(
    State(pages): State<ProviderPages>,
    user: WebUser,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let providers = pages.providers(&user);
    let view = match providers.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Provider not renamed"),
    };
    let new = query.get("new").map_or("", |new| new.trim());
    if new.is_empty() {
        return render_rename(&user, pages.section, &view.name, "", RenameState::Form);
    }
    match providers.rename_preview(&view.name, new).await {
        Ok(preview) => {
            let agents = agent_rows(&pages.config.get(), &preview.agents);
            render_rename(
                &user,
                pages.section,
                &view.name,
                new,
                RenameState::Preview(agents),
            )
        }
        Err(err) => rename_problem(&user, pages.section, &view.name, new, &err),
    }
}

/// `POST /admin/providers/<name>/rename` or `/providers/<name>/rename` (CSRF-checked): renames the
/// provider to the form's `new`, then 303 to its page under the new name. A name that is refused
/// is shown on the form again with the typed name; nothing is changed.
async fn rename(
    State(pages): State<ProviderPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    let providers = pages.providers(&user);
    let view = match providers.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Provider not renamed"),
    };
    let new = posted.get("new").map_or("", |new| new.trim());
    if new.is_empty() {
        let state = RenameState::Refused(
            StatusCode::BAD_REQUEST,
            "enter the new name of the provider".to_owned(),
        );
        return render_rename(&user, pages.section, &view.name, "", state);
    }
    match providers.rename(&view.name, new).await {
        Ok(renamed) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), renamed.view.name)).into_response()
        }
        Err(err) => rename_problem(&user, pages.section, &view.name, new, &err),
    }
}

/// `POST /admin/providers/<name>/restart` or `/providers/<name>/restart` (CSRF-checked): validates
/// the provider again and starts it, then 303 back to its page, which says why if it is still
/// disabled.
async fn restart(
    State(pages): State<ProviderPages>,
    user: WebUser,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    match pages.providers(&user).restart(&name).await {
        Ok(view) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), view.name)).into_response()
        }
        Err(err) => failed(&err, "Provider not restarted"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn posted(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn model_rows_become_the_models_setting_and_blank_rows_are_dropped() {
        let models = parse_models(&posted(&[
            ("model.0.id", "qwen3:8b"),
            ("model.0.context_window", "40960"),
            ("model.0.reasoning", "true"),
            ("model.1.id", " llava "),
            ("model.1.media_types", "image/png, image/jpeg"),
            ("model.2.id", ""),
            ("model.2.reasoning", ""),
        ]))
        .unwrap();
        assert_eq!(
            models,
            Some(json!({
                "qwen3:8b": { "context_window": 40960, "reasoning": true },
                "llava": { "media_types": ["image/png", "image/jpeg"] },
            }))
        );
        assert_eq!(parse_models(&posted(&[("model.0.id", "")])).unwrap(), None);
        assert_eq!(parse_models(&posted(&[])).unwrap(), None);
    }

    #[test]
    fn a_model_that_cannot_be_read_names_the_model() {
        let errors = parse_models(&posted(&[
            ("model.0.id", "a"),
            ("model.0.context_window", "big"),
            ("model.1.id", "a"),
            ("model.2.max_tokens", "5"),
        ]))
        .unwrap_err();
        let reasons: Vec<_> = errors.iter().map(|e| e.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "`a`: context_window must be a whole number up to 4294967295",
                "the model `a` is listed twice",
                "a model with settings needs an id",
            ]
        );
    }

    #[test]
    fn the_models_section_lists_each_model_and_a_blank_row() {
        let rows = model_rows(&json!({
            "models": { "m": { "context_window": 1000, "media_types": ["image/png"], "reasoning": false } }
        }));
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (
                rows[0].id.as_str(),
                rows[0].context_window.as_str(),
                rows[0].media_types.as_str()
            ),
            ("m", "1000", "image/png")
        );
        assert!(
            rows[0]
                .reasoning
                .iter()
                .any(|c| c.selected && c.value == "false")
        );
        assert_eq!(rows[1].id, "");
        // No `models` still offers a row to add one.
        assert_eq!(model_rows(&Value::Null).len(), 1);
    }
}

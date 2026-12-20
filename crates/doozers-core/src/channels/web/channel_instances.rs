//! The Channels pages: every channel instance with how it is doing now, one channel's settings,
//! and the forms that add, edit, rename, restart, and remove a channel while the core runs. Next to
//! the Model providers pages (`providers.rs`), and like them: behind the login, every answer
//! `no-store`, every change a CSRF-checked form post.
//!
//! Two sets of the same pages are mounted ([`Section`]), as for the providers: `/admin/channels`
//! for admins, over the global channels, and `/channels` for every user, over the channels they
//! own. A user's channel takes messages from its owner alone, and has routes of its own
//! (`channel_routes.rs`).
//!
//! A change is made by the [`InstanceManager`] over the channel host, which validates it, stores
//! it, and has the plugin host launch, replace, or stop the channel's program. A user's channels go
//! through [`InstanceManager::owned_by`], so a handler can't reach another owner's. The forms are
//! built from the settings the plugin declares (its `Describe`) and the `core.*` group Doozers adds
//! ([`instance_form`]); a user's form leaves out the unknown-senders setting, which a user's
//! channel doesn't have. No page shows a secret value: a token goes into a write-only box that the
//! manager stores in the secret store, the pages only say whether one is stored, and an edit that
//! leaves the box blank keeps it.
//!
//! Unlike a provider, a channel is a program that starts, fails, and starts again, so the pages
//! show what the host reports now: `running`, `starting`, `retrying` (with the error and when the
//! next attempt is), `failed`, or `disabled` (with why). Adding or changing a channel returns once
//! its program is launched, so a channel that is slow to come up shows `starting` first. A channel
//! can be restarted by itself, and so can every channel of one plugin (admins).
//!
//! A user's channel page also shows how to link a channel that needs it: the QR code, pair code, or
//! address it reports, which only its owner sees.
//!
//! The web channel is an instance of the plugin `web` that is part of Doozers. It has no settings
//! here, can be restarted, and can't be added, removed, or renamed: its pages say so and offer no
//! button for those.
//!
//! The pages are generic over the host so that a test can drive them with a recording one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_plugin_sdk::convert::status_to_proto;
use doozers_types::{InstanceField, Timestamp};
use tracing::error;

use super::admin::{ADMIN_REFRESH_SECS, Linking, forbidden, linking_of, may_administer};
use super::auth::{WebUser, check_csrf};
use super::channel_routes;
use super::instance_form::{
    self, FieldError, FieldView, FormView, KindLabels, Setting, settings_of,
};
use super::pages::{WebApp, error_page, no_store};
use super::shell::{Nav, Shell};
use super::times::{TimeView, Times};
use super::user_instances::{self, CHANNELS, Section as UserSection};
use crate::admin::ChannelStatuses;
use crate::config::InstanceName;
use crate::http::{self, RouterBuilder};
use crate::instances::{
    InstanceError, InstanceHost, InstanceManager, InstanceStatus, InstanceView, OwnedInstances,
    Renamed, Settings,
};
use crate::routes::Routes;
use crate::users::Users;

/// The setting only an admin's channel has: what happens to a message from someone who isn't a
/// user's identity. A user's channel takes its owner's messages and drops the rest.
const ADMIN_ONLY_FIELD: &str = "core.unknown_senders";

/// Which channel pages: the admin's, over the global channels, or the signed-in user's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    /// `/admin/channels`: admins only, the global channels.
    Admin,
    /// `/channels`: every user, the channels they own.
    Mine,
}

impl Section {
    /// The address of the section's list; every page of it is under this.
    fn base(self) -> &'static str {
        match self {
            Self::Admin => "/admin/channels",
            Self::Mine => "/channels",
        }
    }

    fn nav(self) -> Nav {
        match self {
            Self::Admin => Nav::Channels,
            Self::Mine => Nav::MyChannels,
        }
    }

    fn is_mine(self) -> bool {
        self == Self::Mine
    }

    /// What the section's channel forms say.
    fn labels(self) -> &'static KindLabels {
        match self {
            Self::Admin => &ADMIN_KIND,
            Self::Mine => &MINE_KIND,
        }
    }
}

/// The Channels pages' state.
struct ChannelPages<H: InstanceHost> {
    app: WebApp,
    manager: Arc<InstanceManager<H>>,
    routes: Arc<Routes>,
    users: Arc<Users>,
    statuses: Arc<dyn ChannelStatuses>,
    section: Section,
}

impl<H: InstanceHost> Clone for ChannelPages<H> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            manager: self.manager.clone(),
            routes: self.routes.clone(),
            users: self.users.clone(),
            statuses: self.statuses.clone(),
            section: self.section,
        }
    }
}

/// An account linked through a user's channel, as its page lists it.
struct ChannelLinkView {
    /// `<namespace>:<native id>`.
    identity: String,
    linked: TimeView,
}

/// The channels a page works on: the global ones, or the signed-in user's own. Both run the same
/// operations of the manager.
enum Channels<'a, H: InstanceHost> {
    Global(&'a InstanceManager<H>),
    Owned(OwnedInstances<'a, H>),
}

impl<H: InstanceHost> Channels<'_, H> {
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

    async fn add(
        &self,
        plugin: &str,
        name: &str,
        input: Settings,
    ) -> Result<InstanceView, InstanceError> {
        match self {
            Self::Global(manager) => manager.add(plugin, name, input).await,
            Self::Owned(owned) => owned.add(plugin, name, input).await,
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

    async fn rename(&self, old: &str, new: &str) -> Result<Renamed, InstanceError> {
        match self {
            Self::Global(manager) => manager.rename(old, new).await,
            Self::Owned(owned) => owned.rename(old, new).await,
        }
    }
}

impl<H: InstanceHost> ChannelPages<H> {
    /// The answer for a user who may not use this section's pages, if they may not: admins only
    /// for [`Section::Admin`].
    fn gate(&self, user: &WebUser) -> Result<(), Box<Response>> {
        if self.section == Section::Admin && !may_administer(user) {
            return Err(Box::new(forbidden()));
        }
        Ok(())
    }

    /// The channels this section shows `user`: the global ones, or their own.
    fn channels<'a>(&'a self, user: &'a WebUser) -> Channels<'a, H> {
        match self.section {
            Section::Admin => Channels::Global(&self.manager),
            Section::Mine => Channels::Owned(self.manager.owned_by(&user.user)),
        }
    }

    /// The settings a form of `fields` has in this section.
    fn visible(&self, mut fields: Vec<InstanceField>) -> Vec<InstanceField> {
        if self.section.is_mine() {
            fields.retain(|field| field.key != ADMIN_ONLY_FIELD);
        }
        fields
    }

    /// The settings a form of a channel of `plugin` has in this section, or why it has none.
    fn fields(&self, plugin: &str) -> Result<Vec<InstanceField>, String> {
        self.manager
            .fields(plugin)
            .map(|fields| self.visible(fields))
    }

    /// `view` as this section's pages show it: without the settings a user's channel doesn't have.
    fn shown(&self, mut view: InstanceView) -> InstanceView {
        view.fields = self.visible(std::mem::take(&mut view.fields));
        view
    }
}

impl WebApp {
    /// Adds the Channels pages to `builder`, changing channels with `manager`, behind the same
    /// authentication middleware as the chat pages. The admin's are at `/admin/channels` and each
    /// user's own at `/channels`, with the routes of each of theirs under it. `routes` are the
    /// core's, which the routes pages change; `statuses` say what a channel reports, for the QR
    /// code or code a channel that needs linking shows its owner. `users` lists and revokes the
    /// accounts an owner linked through a channel of theirs. Every answer on these routes is
    /// `no-store`.
    pub fn install_channels<H: InstanceHost>(
        &self,
        builder: RouterBuilder,
        manager: Arc<InstanceManager<H>>,
        routes: Arc<Routes>,
        users: Arc<Users>,
        statuses: Arc<dyn ChannelStatuses>,
    ) -> RouterBuilder {
        let auth = || from_fn_with_state(self.clone(), super::login::authenticate);
        let section = |section| ChannelPages {
            app: self.clone(),
            manager: manager.clone(),
            routes: routes.clone(),
            users: users.clone(),
            statuses: statuses.clone(),
            section,
        };
        let admin = channel_routes_of::<H>()
            // Not under `/admin/channels/`, where the second segment is a channel's name.
            .route(
                "/channel-plugins/{plugin}/restart",
                post(restart_plugin::<H>),
            )
            .with_state(section(Section::Admin))
            .route_layer(auth())
            .route_layer(map_response(async |response: Response| no_store(response)))
            .merge(user_instances::routes(self, manager.clone(), &CHANNELS));
        let mine = channel_routes_of::<H>()
            .with_state(section(Section::Mine))
            .route_layer(auth())
            .route_layer(map_response(async |response: Response| no_store(response)));
        let builder = builder.merge(Router::new().nest("/admin", admin).merge(mine));
        channel_routes::install(self, builder, manager, routes)
    }
}

/// The routes of a section, under `/channels`; the admin's are nested under `/admin`.
fn channel_routes_of<H: InstanceHost>() -> Router<ChannelPages<H>> {
    Router::new()
        .route("/channels", get(list_page::<H>).post(create::<H>))
        .route("/channels/new", get(new_page::<H>))
        .route("/channels/{name}", get(detail_page::<H>))
        .route(
            "/channels/{name}/edit",
            get(edit_page::<H>).post(update::<H>),
        )
        .route(
            "/channels/{name}/rename",
            get(rename_page::<H>).post(rename::<H>),
        )
        .route(
            "/channels/{name}/remove",
            get(remove_page::<H>).post(remove::<H>),
        )
        .route("/channels/{name}/restart", post(restart::<H>))
        .route("/channels/{name}/links/remove", post(remove_link::<H>))
}

/// The page for a failed read or a change that has no form to show: 404 for a channel that is
/// gone, the reason as a 409 for what the person can act on, a logged 500 for anything else.
fn failed(err: &InstanceError, title: &str) -> Response {
    match err {
        InstanceError::NotFound => error_page(
            StatusCode::NOT_FOUND,
            "No such channel",
            "That channel no longer exists. It may have been removed on another page. Go back to the list of channels.",
        ),
        err if err.is_invalid_input() => error_page(StatusCode::CONFLICT, title, &err.to_string()),
        err => {
            error!(error = %err, "changing the channels failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "Doozers couldn't use its channels. The error is in its log.",
            )
        }
    }
}

/// What a channel's state is shown as: a pill, why if it isn't well, and when the next attempt is.
struct StateView {
    label: &'static str,
    class: &'static str,
    reason: Option<String>,
    next_attempt: Option<TimeView>,
}

fn state_of(status: &InstanceStatus, times: &Times) -> StateView {
    let reason = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
    let (label, class, reason, next_attempt) = match status {
        InstanceStatus::Running => ("running", "ok", None, None),
        InstanceStatus::Starting => ("starting", "neutral", None, None),
        InstanceStatus::BackingOff { until, error } => {
            ("retrying", "warn", reason(error), Some(times.show(*until)))
        }
        InstanceStatus::Failed(why) => ("failed", "warn", reason(why), None),
        InstanceStatus::Disabled(why) => ("disabled", "warn", reason(why), None),
    };
    StateView {
        label,
        class,
        reason,
        next_attempt,
    }
}

/// A channel in the list.
struct ChannelRow {
    name: String,
    plugin: String,
    state: StateView,
    locked: bool,
}

/// A plugin that has channels, for the button that restarts all of them.
struct PluginRow {
    plugin: String,
    channels: usize,
}

#[derive(Template)]
#[template(path = "web/admin_channels.html")]
struct ChannelsPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    channels: Vec<ChannelRow>,
    plugins: Vec<PluginRow>,
    /// The channels users own, for an admin.
    user_instances: UserSection,
}

/// `GET /admin/channels` or `/channels`: the channels with their plugin and how they are doing
/// now. An admin's lists the global channels, with a button to restart all the channels of each
/// plugin, then the ones users own with their owners, and a user's the ones they own.
async fn list_page<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let views = match pages.channels(&user).list().await {
        Ok(views) => views,
        Err(err) => return failed(&err, "Channels unavailable"),
    };
    let times = pages.app.times(&user.user);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for view in &views {
        *counts.entry(view.plugin.clone()).or_default() += 1;
    }
    let channels = views
        .into_iter()
        .map(|view| ChannelRow {
            state: state_of(&view.status, &times),
            locked: pages.manager.locked(&view.plugin).is_some(),
            name: view.name,
            plugin: view.plugin,
        })
        .collect();
    let plugins = if pages.section.is_mine() {
        Vec::new()
    } else {
        counts
            .into_iter()
            .map(|(plugin, channels)| PluginRow { plugin, channels })
            .collect()
    };
    let user_instances = match pages.section {
        Section::Admin => match pages.manager.list_user_instances().await {
            Ok(views) => UserSection::of(&CHANNELS, views, &pages.app.inner.channel.users().get()),
            Err(err) => return failed(&err, "Channels unavailable"),
        },
        Section::Mine => UserSection::none(&CHANNELS),
    };
    http::render(&ChannelsPage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        channels,
        plugins,
        user_instances,
    })
}

#[derive(Template)]
#[template(path = "web/admin_channel.html")]
struct ChannelPage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    name: String,
    plugin: String,
    state: StateView,
    created: TimeView,
    updated: TimeView,
    settings: Vec<Setting>,
    /// Why it can't be removed or renamed, if it can't.
    locked: Option<String>,
    /// Whether it has settings to edit.
    editable: bool,
    /// Whether its settings are still the table's in doozers.toml.
    awaiting_import: bool,
    /// Its id, which names its data directory.
    id: String,
    /// How many routes its owner made for it, for a user's channel.
    routes: Option<usize>,
    /// The accounts linked through it, which only its owner can chat from there, for a user's
    /// channel.
    links: Vec<ChannelLinkView>,
    /// How to link it, for a user's channel that reports it needs linking.
    linking: Option<Linking>,
    refresh_secs: u32,
}

/// `GET /admin/channels/<name>` or `/channels/<name>`: the settings (a secret only as stored or
/// not), how it is doing now, and the buttons. A user's also has how to link the channel if it
/// needs it, and the number of its routes.
async fn detail_page<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let view = match pages.channels(&user).get(&name).await {
        Ok(view) => pages.shown(view),
        Err(err) => return failed(&err, "Channel unavailable"),
    };
    let times = pages.app.times(&user.user);
    let mut links = Vec::new();
    let (routes, linking) = match pages.section {
        Section::Admin => (None, None),
        Section::Mine => {
            let key = InstanceName::new(view.name.clone())
                .ok()
                .map(|own| InstanceName::owned(&user.user, &own));
            let routes = match &key {
                Some(key) => pages
                    .routes
                    .of(key)
                    .view()
                    .await
                    .ok()
                    .map(|views| views.len()),
                None => None,
            };
            let linking = key.and_then(|key| {
                let record = pages.statuses.channel_statuses().remove(&key)?;
                let status = status_to_proto(record.status).ok()?;
                linking_of(Some(&status), &times)
            });
            match pages.users.channel_links(view.id).await {
                Ok(found) => {
                    links = found
                        .into_iter()
                        .map(|link| ChannelLinkView {
                            identity: link.identity,
                            linked: times.show(link.verified_at),
                        })
                        .collect();
                }
                Err(err) => error!(error = %err, "cannot read the links of a channel"),
            }
            (routes, linking)
        }
    };
    http::render(&ChannelPage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        settings: settings_of(&view, &[]),
        state: state_of(&view.status, &times),
        created: times.show(view.created_at),
        updated: times.show(view.updated_at),
        locked: pages.manager.locked(&view.plugin),
        editable: !view.fields.is_empty(),
        awaiting_import: view.awaiting_import,
        id: view.id.to_string(),
        routes,
        links,
        linking,
        refresh_secs: ADMIN_REFRESH_SECS,
        name: view.name,
        plugin: view.plugin,
    })
}

/// A plugin to pick on the page that adds a channel.
struct PluginChoice {
    name: String,
    /// Why it can't be used, if it can't.
    unavailable: Option<String>,
}

#[derive(Template)]
#[template(path = "web/admin_channel_new.html")]
struct PickPage {
    shell: Shell,
    base: &'static str,
    mine: bool,
    plugins: Vec<PluginChoice>,
}

/// What the form is shown as: the values, and what is wrong with them.
struct FormState {
    name: String,
    plugin: String,
    updated_at: String,
    fields: Vec<FieldView>,
    problem: Option<Problem>,
    notice: Option<String>,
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

/// What the admin's Channels pages say on the form that adds or edits a channel.
const ADMIN_KIND: KindLabels = KindLabels {
    nav: Nav::Channels,
    plural: "Channels",
    path: "/admin/channels",
    noun: "channel",
    new_title: "New channel",
    name_help_new: "Letters, digits, and <code>-</code>, such as <code>libera</code>. Routes, the Plugins page, and the log call the channel by it. It can't be <code>new</code>.",
    name_help_edit: "The name can't be changed here. Routes, the Plugins page, and the log call the channel <code>{name}</code>.",
};

/// What a user's Channels pages say on the same form.
const MINE_KIND: KindLabels = KindLabels {
    nav: Nav::MyChannels,
    plural: "Channels",
    path: "/channels",
    noun: "channel",
    new_title: "New channel",
    name_help_new: "Letters, digits, and <code>-</code>, such as <code>my-bot</code>. Your routes and the log call the channel by it. It can't be <code>new</code>.",
    name_help_edit: "The name can't be changed here. Your routes and the log call the channel <code>{name}</code>.",
};

fn render_form(user: &WebUser, section: Section, editing: bool, state: FormState) -> Response {
    instance_form::render(
        user,
        section.labels(),
        editing,
        FormView {
            name: state.name,
            plugin: state.plugin,
            updated_at: state.updated_at,
            fields: state.fields,
            extra: None,
            stale: state.problem.as_ref().is_some_and(|problem| problem.stale),
            problem: state
                .problem
                .map(|problem| (problem.status, problem.message)),
            notice: state.notice,
        },
    )
}

/// `GET /admin/channels/new` or `/channels/new`: the plugins to choose from, or with `?plugin=`
/// the form for one, blank. The host asks the plugin what its settings are first, which launches
/// it if it isn't asked yet.
async fn new_page<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let manager = &pages.manager;
    if let Some(plugin) = query.get("plugin") {
        manager.refresh(plugin).await;
        return match pages.fields(plugin) {
            Ok(fields) => render_form(
                &user,
                pages.section,
                false,
                FormState {
                    name: String::new(),
                    plugin: plugin.clone(),
                    updated_at: String::new(),
                    fields: instance_form::from_settings(
                        &fields,
                        &serde_json::Value::Null,
                        &BTreeSet::new(),
                    ),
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
        mine: pages.section.is_mine(),
        plugins,
    })
}

/// What a posted form makes of the settings of a channel of `plugin`, or the form shown again
/// with the problems. A setting the section's form doesn't have is ignored if it is posted.
async fn read_form<H: InstanceHost>(
    pages: &ChannelPages<H>,
    plugin: &str,
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
) -> Result<Settings, Box<FormState>> {
    pages.manager.refresh(plugin).await;
    let fields = match pages.fields(plugin) {
        Ok(fields) => fields,
        Err(reason) => {
            return Err(Box::new(FormState {
                name: posted.get("name").cloned().unwrap_or_default(),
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
fn refused<H: InstanceHost>(
    pages: &ChannelPages<H>,
    plugin: &str,
    posted: &HashMap<String, String>,
    stored: &BTreeSet<String>,
    err: &InstanceError,
) -> Option<FormState> {
    let problem = Problem::of(err)?;
    let fields = pages.fields(plugin).unwrap_or_default();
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

/// `POST /admin/channels` or `/channels` (CSRF-checked): adds the channel, then 303 to its page,
/// which shows how it is starting. A form that isn't valid is shown again with the key and the
/// reason; nothing is stored.
async fn create<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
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
    let settings = match read_form(&pages, &plugin, &posted, &BTreeSet::new()).await {
        Ok(read) => read,
        Err(state) => return render_form(&user, pages.section, false, *state),
    };
    match pages.channels(&user).add(&plugin, &name, settings).await {
        Ok(view) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), view.name)).into_response()
        }
        Err(err) => match refused(&pages, &plugin, &posted, &BTreeSet::new(), &err) {
            Some(state) => render_form(&user, pages.section, false, state),
            None => failed(&err, "Channel not added"),
        },
    }
}

/// `GET /admin/channels/<name>/edit` or `/channels/<name>/edit`: the form, filled in from the
/// stored settings (a secret only as stored), with the `updated_at` it was read at.
async fn edit_page<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let channels = pages.channels(&user);
    let mut view = match channels.get(&name).await {
        Ok(view) => pages.shown(view),
        Err(err) => return failed(&err, "Channel not changed"),
    };
    if view.fields.is_empty() {
        // The plugin may only have been out of reach when Doozers asked last: ask again.
        pages.manager.refresh(&view.plugin).await;
        view = match channels.get(&name).await {
            Ok(view) => pages.shown(view),
            Err(err) => return failed(&err, "Channel not changed"),
        };
    }
    if view.fields.is_empty() {
        let reason = match (pages.manager.locked(&view.plugin), &view.status) {
            (Some(_), _) => {
                "It has no settings here: the web channel is part of Doozers, and its settings are in doozers.toml."
                    .to_owned()
            }
            (None, InstanceStatus::Disabled(reason)) => {
                format!("It can't be edited until its plugin is back: {reason}")
            }
            (None, _) if view.awaiting_import => format!(
                "It can't be edited until its plugin answers: it runs on `[channel.{}] config` in \
                 doozers.toml, which Doozers imports as soon as the plugin says what its \
                 settings are.",
                view.plugin
            ),
            (None, _) => "Its plugin declares no settings to edit.".to_owned(),
        };
        return error_page(StatusCode::CONFLICT, "Channel not changed", &reason);
    }
    let status_notice = match &view.status {
        InstanceStatus::Disabled(reason) => Some(format!(
            "This channel is disabled: {reason}. Saving starts it if the settings are valid."
        )),
        InstanceStatus::Failed(reason) => Some(format!(
            "This channel failed: {reason}. Saving starts it again with the new settings."
        )),
        InstanceStatus::BackingOff { error, .. } if !error.is_empty() => Some(format!(
            "This channel is failing and being retried: {error}. Saving starts it again at once."
        )),
        _ => None,
    };
    let notice = if view.awaiting_import {
        let awaiting = format!(
            "Running on `[channel.{}] config` from doozers.toml until its plugin answers; saving \
             replaces those settings.",
            view.plugin
        );
        Some(match status_notice {
            Some(status) => format!("{awaiting} {status}"),
            None => awaiting,
        })
    } else {
        status_notice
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
            problem: None,
            notice,
        },
    )
}

/// `POST /admin/channels/<name>/edit` or `/channels/<name>/edit` (CSRF-checked): replaces the
/// settings and restarts the channel with them (its connection is closed and a new one opened with
/// the new settings), then 303 to its page. A form that isn't valid is shown again with the key
/// and the reason; one for a channel that changed since the form was loaded is a 409 with a link
/// to reload it.
async fn update<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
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
    let channels = pages.channels(&user);
    let view = match channels.get(&name).await {
        Ok(view) => pages.shown(view),
        Err(err) => return failed(&err, "Channel not changed"),
    };
    posted.insert("name".to_owned(), view.name.clone());
    let expected = match posted.get("updated_at").map(|at| at.trim()) {
        None | Some("") => None,
        Some(at) => match at.parse::<Timestamp>() {
            Ok(at) => Some(at),
            Err(_) => {
                return render_form(
                    &user,
                    pages.section,
                    true,
                    reshown(
                        &view,
                        &posted,
                        Some(Problem::invalid(
                            "the form's updated_at isn't a time: reload the form".to_owned(),
                        )),
                    ),
                );
            }
        },
    };
    let settings = match read_form(&pages, &view.plugin, &posted, &view.secrets_set).await {
        Ok(read) => read,
        Err(mut state) => {
            state.name.clone_from(&view.name);
            return render_form(&user, pages.section, true, *state);
        }
    };
    match channels.update(&view.name, settings, expected).await {
        Ok(updated) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), updated.name)).into_response()
        }
        Err(err) => match refused(&pages, &view.plugin, &posted, &view.secrets_set, &err) {
            Some(state) => render_form(&user, pages.section, true, state),
            None => failed(&err, "Channel not changed"),
        },
    }
}

/// The form of `view` shown again with what was posted.
fn reshown(
    view: &InstanceView,
    posted: &HashMap<String, String>,
    problem: Option<Problem>,
) -> FormState {
    FormState {
        name: view.name.clone(),
        plugin: view.plugin.clone(),
        updated_at: posted.get("updated_at").cloned().unwrap_or_default(),
        fields: instance_form::from_posted(&view.fields, posted, &view.secrets_set, &[]),
        problem,
        notice: None,
    }
}

#[derive(Template)]
#[template(path = "web/admin_channel_remove.html")]
struct RemovePage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    name: String,
}

/// `GET /admin/channels/<name>/remove` or `/channels/<name>/remove`: what removing does, and the
/// button. Nothing happens until the form is posted. A channel that is part of Doozers says why it
/// stays.
async fn remove_page<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let view = match pages.channels(&user).get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Channel not removed"),
    };
    if let Some(reason) = pages.manager.locked(&view.plugin) {
        return error_page(StatusCode::CONFLICT, "Channel not removed", &reason);
    }
    http::render(&RemovePage {
        shell: Shell::new(&user, pages.section.nav()),
        csrf: &user.csrf,
        base: pages.section.base(),
        mine: pages.section.is_mine(),
        name: view.name,
    })
}

/// `POST /admin/channels/<name>/remove` or `/channels/<name>/remove` (CSRF-checked): stops the
/// channel and deletes its settings, its secrets, and the files its plugin kept (and a user's
/// routes for it), then 303 to the list.
async fn remove<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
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
    match pages.channels(&user).remove(&name).await {
        Ok(()) => Redirect::to(pages.section.base()).into_response(),
        Err(InstanceError::Refused { reason }) => {
            error_page(StatusCode::CONFLICT, "Channel not removed", &reason)
        }
        Err(err) => failed(&err, "Channel not removed"),
    }
}

/// A rename that went wrong on the server's side: the step, why, and what couldn't be undone.
struct RenameFailure {
    step: String,
    error: String,
    undo_errors: Vec<String>,
}

#[derive(Template)]
#[template(path = "web/admin_channel_rename.html")]
struct RenamePage<'a> {
    shell: Shell,
    csrf: &'a str,
    base: &'static str,
    mine: bool,
    name: String,
    /// What the person typed as the new name.
    new: String,
    error: Option<String>,
    failure: Option<RenameFailure>,
}

fn render_rename(
    user: &WebUser,
    section: Section,
    name: &str,
    new: &str,
    status: StatusCode,
    error: Option<String>,
    failure: Option<RenameFailure>,
) -> Response {
    let mut response = http::render(&RenamePage {
        shell: Shell::new(user, section.nav()),
        csrf: &user.csrf,
        base: section.base(),
        mine: section.is_mine(),
        name: name.to_owned(),
        new: new.to_owned(),
        error,
        failure,
    });
    if status != StatusCode::OK && response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

/// The answer to a rename the manager refused or that failed: the form again with the typed name
/// and the reason (400 for a name that isn't valid, 409 for one that is taken or a channel that
/// can't be renamed, 500 for a failed step), or [`failed`]'s page for a channel that is gone.
fn rename_problem(
    user: &WebUser,
    section: Section,
    name: &str,
    new: &str,
    err: &InstanceError,
) -> Response {
    match err {
        InstanceError::Refused { reason } => render_rename(
            user,
            section,
            name,
            new,
            StatusCode::CONFLICT,
            Some(reason.clone()),
            None,
        ),
        InstanceError::Failed {
            step,
            error,
            undo_errors,
        } => render_rename(
            user,
            section,
            name,
            new,
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
            Some(RenameFailure {
                step: step.clone(),
                error: error.clone(),
                undo_errors: undo_errors.clone(),
            }),
        ),
        err => match Problem::of(err) {
            Some(problem) => render_rename(
                user,
                section,
                name,
                new,
                problem.status,
                Some(problem.message),
                None,
            ),
            None => failed(err, "Channel not renamed"),
        },
    }
}

/// `GET /admin/channels/<name>/rename` or `/channels/<name>/rename`: the form for the new name. A
/// channel that is part of Doozers says why it stays.
async fn rename_page<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
    Path(name): Path<String>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    let view = match pages.channels(&user).get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Channel not renamed"),
    };
    if let Some(reason) = pages.manager.locked(&view.plugin) {
        return error_page(StatusCode::CONFLICT, "Channel not renamed", &reason);
    }
    render_rename(
        &user,
        pages.section,
        &view.name,
        "",
        StatusCode::OK,
        None,
        None,
    )
}

/// `POST /admin/channels/<name>/rename` or `/channels/<name>/rename` (CSRF-checked): renames the
/// channel to the form's `new` and restarts it under the name, then 303 to its page under the new
/// name. A name that is refused is shown on the form again with the typed name; nothing is
/// changed.
async fn rename<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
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
    let channels = pages.channels(&user);
    let view = match channels.get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Channel not renamed"),
    };
    let new = posted.get("new").map_or("", |new| new.trim());
    if new.is_empty() {
        return render_rename(
            &user,
            pages.section,
            &view.name,
            "",
            StatusCode::BAD_REQUEST,
            Some("enter the new name of the channel".to_owned()),
            None,
        );
    }
    match channels.rename(&view.name, new).await {
        Ok(renamed) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), renamed.view.name)).into_response()
        }
        Err(err) => rename_problem(&user, pages.section, &view.name, new, &err),
    }
}

/// `POST /channels/<name>/links/remove` (CSRF-checked): revokes one account that the owner linked
/// through their channel (the form's `identity`), then 303 back to the channel's page. Only a
/// user's own channel has such links: another user's channel is a 404 as everywhere, and the
/// admin's pages have none.
async fn remove_link<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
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
    if !pages.section.is_mine() {
        return failed(&InstanceError::NotFound, "Channel unavailable");
    }
    let view = match pages.channels(&user).get(&name).await {
        Ok(view) => view,
        Err(err) => return failed(&err, "Channel unavailable"),
    };
    let identity = posted
        .get("identity")
        .map(String::as_str)
        .unwrap_or_default();
    match pages.users.remove_channel_link(view.id, identity).await {
        Ok(_) => Redirect::to(&format!("{}/{}", pages.section.base(), view.name)).into_response(),
        Err(err) => {
            error!(error = %err, "revoking a link of a channel failed");
            error_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                "Doozers couldn't revoke the link. The error is in its log.",
            )
        }
    }
}

/// `POST /admin/channels/<name>/restart` or `/channels/<name>/restart` (CSRF-checked): validates
/// the channel again and starts it anew, even one that failed for good or is waiting to retry, then
/// 303 back to its page, which says how it is doing.
async fn restart<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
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
    match pages.channels(&user).restart(&name).await {
        Ok(view) => {
            Redirect::to(&format!("{}/{}", pages.section.base(), view.name)).into_response()
        }
        Err(err) => failed(&err, "Channel not restarted"),
    }
}

/// `POST /admin/channel-plugins/<plugin>/restart` (CSRF-checked): restarts every channel of the
/// plugin, one after the other, then 303 to the list.
async fn restart_plugin<H: InstanceHost>(
    State(pages): State<ChannelPages<H>>,
    user: WebUser,
    headers: HeaderMap,
    Path(plugin): Path<String>,
    Form(posted): Form<HashMap<String, String>>,
) -> Response {
    if let Err(denied) = pages.gate(&user) {
        return *denied;
    }
    if let Err(rejected) = check_csrf(&user, &headers, posted.get("csrf").map(String::as_str)) {
        return rejected.into_response();
    }
    match pages.manager.restart_plugin(&plugin).await {
        Ok(_) => Redirect::to(pages.section.base()).into_response(),
        Err(err) => failed(&err, "Channels not restarted"),
    }
}

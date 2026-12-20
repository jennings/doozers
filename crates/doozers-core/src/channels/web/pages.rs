//! The web channel's HTTP side: the chat list, chat pages, posting, approval buttons, the event
//! streams, and `/blobs/<sha256>`. The login pages and the authentication middleware are in
//! [`login`](super::login) and [`invite`](super::invite).

use std::convert::Infallible;
use std::fmt;
use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::body::Body;
use axum::extract::{Form, Path, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use doozers_store::{BlobStore, ConversationAccess, ConversationActivity, Store};
use doozers_types::{
    AgentId, ChannelEvent, ConversationId, ConversationKind, ConversationRef, MediaId, Timestamp,
    UserId,
};
use futures::{Stream, StreamExt, stream};
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::error;

use super::auth::{WebUser, check_csrf};
use super::chat_actions::no_such_chat;
use super::hub::{Event, Subscription};
use super::limits::LoginLimits;
use super::passkey::Passkeys;
use super::password::Passwords;
use super::shell::{Nav, Shell};
use super::times::{TimeView, Times};
use super::{
    ApprovalAnswer, Busy, WebChannel, chat_agent, is_approval_code, is_chat_id, new_agent_chat_id,
    new_chat_id, render,
};
use crate::agent_loop::history;
use crate::config::{Config, LiveConfig};
use crate::http::{self, RouterBuilder};
use crate::routes::RouteList;
use crate::runtime::Runtime;
use crate::scheduler::JobChanges;
use crate::sessions::{Clock, SystemClock};

/// How many transcript rows a chat page shows, newest last.
pub const HISTORY_LIMIT: u32 = 200;

/// How many chats the chat list shows, most recently active first.
pub const CHAT_LIST_LIMIT: u32 = 200;

/// The longest message the form accepts, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024;

/// How long a blob may be cached: its URL is its content hash, so it never changes.
const BLOB_CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

/// The web channel's HTTP application. Cheap to clone.
#[derive(Clone)]
pub struct WebApp {
    pub(super) inner: Arc<Inner>,
}

pub(super) struct Inner {
    pub(super) channel: Arc<WebChannel>,
    pub(super) store: Store,
    pub(super) blobs: BlobStore,
    /// The running configuration: the agents a chat can be started with.
    pub(super) agents: LiveConfig,
    /// The routes the router reads: which agent answers a chat that wasn't started with one.
    pub(super) routes: RouteList,
    pub(super) clock: Arc<dyn Clock>,
    /// Tells the scheduler when the jobs page changes a runtime job.
    pub(super) jobs: JobChanges,
    /// Hashes and checks passwords, a few at a time.
    pub(super) passwords: Passwords,
    /// Counts password attempts per username and per client address.
    pub(super) logins: LoginLimits,
    /// Counts the sign-ins a client address starts with a passkey.
    pub(super) passkey_starts: LoginLimits,
    /// The relying party, if passkeys can be offered, and the ceremonies in flight.
    pub(super) passkeys: Passkeys,
    pub(super) shutdown: CancellationToken,
}

impl fmt::Debug for WebApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebApp")
            .field("channel", &self.inner.channel)
            .finish_non_exhaustive()
    }
}

impl WebApp {
    /// The pages of `channel`, reading history from `store`, attachments from `blobs`, and the
    /// agents a chat can be started with from `agents`; chat pages name the agent a chat is routed
    /// to from `routes` (the list the router reads); the jobs page tells the scheduler about
    /// its changes through `jobs`. Event streams end when `shutdown` is cancelled.
    pub fn new(
        channel: Arc<WebChannel>,
        store: Store,
        blobs: BlobStore,
        agents: LiveConfig,
        routes: RouteList,
        jobs: JobChanges,
        shutdown: CancellationToken,
    ) -> Self {
        Self::with_clock(
            channel,
            store,
            blobs,
            agents,
            routes,
            jobs,
            Arc::new(SystemClock),
            shutdown,
        )
    }

    /// [`new`](Self::new) with another time source.
    #[allow(clippy::too_many_arguments)]
    pub fn with_clock(
        channel: Arc<WebChannel>,
        store: Store,
        blobs: BlobStore,
        agents: LiveConfig,
        routes: RouteList,
        jobs: JobChanges,
        clock: Arc<dyn Clock>,
        shutdown: CancellationToken,
    ) -> Self {
        let passkeys = Passkeys::new(channel.config().public_url.as_deref());
        Self {
            inner: Arc::new(Inner {
                channel,
                store,
                blobs,
                agents,
                routes,
                clock,
                jobs,
                passwords: Passwords::default(),
                logins: LoginLimits::default(),
                passkey_starts: LoginLimits::new(
                    u32::MAX,
                    super::passkey_signin::START_ATTEMPTS,
                    super::limits::WINDOW,
                ),
                passkeys,
                shutdown,
            }),
        }
    }

    /// The web application of the runtime's web channel, if `doozers.toml` configures one. Also
    /// starts deleting expired web sessions every hour, until `shutdown`.
    pub fn from_runtime(runtime: &Runtime, shutdown: CancellationToken) -> Option<Self> {
        let channel = runtime.registry.web_channel()?;
        let app = Self::new(
            channel,
            runtime.store.clone(),
            runtime.blobs.clone(),
            runtime.registry.live_config().clone(),
            runtime.routes.list(),
            runtime.jobs.clone(),
            shutdown,
        );
        tokio::spawn(app.clone().expire_sessions());
        Some(app)
    }

    /// The channel.
    pub fn channel(&self) -> &Arc<WebChannel> {
        &self.inner.channel
    }

    /// Adds the web channel's pages to `builder`, the chat list replacing the placeholder home
    /// page. Every page goes through the authentication middleware (`login::authenticate`).
    pub fn install(&self, builder: RouterBuilder) -> RouterBuilder {
        let auth = from_fn_with_state(self.clone(), super::login::authenticate);
        builder
            .home(get(chats).with_state(self.clone()).layer(auth.clone()))
            .merge(self.routes().route_layer(auth))
    }

    fn routes(&self) -> Router {
        Router::new()
            .route("/chats/new", get(new_chat_moved).post(new_chat))
            .route("/chats/archived", get(archived_chats))
            .route("/chats/{chat}", get(chat_page))
            .route("/chats/{chat}/messages", post(post_message))
            .route("/chats/{chat}/approvals", post(post_approval))
            .route("/chats/{chat}/events", get(events))
            .route("/blobs/{id}", get(blob))
            .merge(super::chat_actions::routes())
            .merge(super::jobs::routes())
            .merge(super::login::routes())
            .merge(super::invite::routes())
            .merge(super::password_pages::routes())
            .merge(super::passkey_pages::routes())
            .merge(super::passkey_signin::routes())
            .merge(super::reverify::routes())
            .with_state(self.clone())
    }
}

#[derive(Template)]
#[template(path = "web/error.html")]
struct ErrorPage<'a> {
    title: &'a str,
    message: &'a str,
}

/// A page saying what went wrong, with `status`.
pub(super) fn error_page(status: StatusCode, title: &str, message: &str) -> Response {
    let mut response = http::render(&ErrorPage { title, message });
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

#[derive(Template)]
#[template(path = "web/error_back.html")]
struct ErrorBackPage<'a> {
    title: &'a str,
    message: &'a str,
    back_href: &'a str,
    back_label: &'a str,
}

/// [`error_page`] with a link back to `back_href`, called `back_label`, besides the one to the chats.
pub(super) fn error_page_back(
    status: StatusCode,
    title: &str,
    message: &str,
    back_href: &str,
    back_label: &str,
) -> Response {
    let mut response = http::render(&ErrorBackPage {
        title,
        message,
        back_href,
        back_label,
    });
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    response
}

/// `Cache-Control: no-store`, for answers no cache may keep: the login pages (they hold a token or
/// set a cookie) and every admin page (live state).
pub(super) fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Template)]
#[template(path = "web/login_required.html")]
struct LoginRequiredPage;

/// The answer to a request that needs a login and has none: 401 and how to log in.
pub(super) fn login_required() -> Response {
    let mut response = http::render(&LoginRequiredPage);
    if response.status().is_success() {
        *response.status_mut() = StatusCode::UNAUTHORIZED;
    }
    response
}

pub(super) fn not_found() -> Response {
    error_page(
        StatusCode::NOT_FOUND,
        "Not found",
        "There is nothing at this address.",
    )
}

/// Logs a database or blob store error and answers 500.
pub(super) fn internal_error(what: &str, err: &dyn std::error::Error) -> Response {
    error!(error = %err, "{what}");
    error_page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong",
        "Doozers couldn't load this page. The error is in its log.",
    )
}

/// The chat id in a path, if it is one.
pub(super) fn chat_id(raw: &str) -> Option<ConversationId> {
    is_chat_id(raw)
        .then(|| ConversationId::new(raw).ok())
        .flatten()
}

/// Checks that chat `chat` is the user's to use: a chat of theirs, or one nobody has started. A
/// chat that has a session of another user's, or a message from another sender waiting for the
/// core, answers 404 like a chat that doesn't exist, so the page doesn't say whose it is. Every
/// handler that takes a chat id calls this before it reads or changes anything of the chat,
/// the live state in its hub included.
pub(super) async fn own_chat(
    app: &WebApp,
    user: &WebUser,
    chat: &ConversationId,
) -> Result<(), Box<Response>> {
    let channel = &app.inner.channel;
    match app
        .inner
        .store
        .conversation_access(channel.instance().as_str(), chat, &user.user)
        .await
    {
        Ok(ConversationAccess::Own) => Ok(()),
        Ok(ConversationAccess::Unstarted) if !channel.posted_by_other(chat, &user.user) => Ok(()),
        Ok(_) => Err(Box::new(no_such_chat())),
        Err(err) => Err(Box::new(internal_error("cannot check a web chat", &err))),
    }
}

/// Whether htmx sent the request (as opposed to a plain form post).
fn is_htmx(headers: &HeaderMap) -> bool {
    headers.get("hx-request").is_some_and(|v| v == "true")
}

/// What a chat is called when its first message has no text.
const UNTITLED_CHAT: &str = "Untitled chat";

/// The most characters a chat's title has: the automatic one is cut to it, and a name the user
/// gives a chat may not be longer.
pub(super) const CHAT_TITLE_MAX: usize = 80;

/// The first line of a chat's first message (without the agent loop's time prefix), at most
/// [`CHAT_TITLE_MAX`] characters: a longer line is cut to make room for a final "…". `None` if
/// there is no such line. The result is always a name the rename form accepts.
pub(super) fn title_line(first_text: Option<&str>) -> Option<String> {
    let line = first_text
        .map(history::strip_time_prefix)
        .and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty()))?;
    Some(match line.char_indices().nth(CHAT_TITLE_MAX) {
        Some(_) => {
            let (cut, _) = line.char_indices().nth(CHAT_TITLE_MAX - 1)?;
            format!("{}…", &line[..cut])
        }
        None => line.to_owned(),
    })
}

/// [`title_line`], or [`UNTITLED_CHAT`].
fn chat_title(first_text: Option<&str>) -> String {
    title_line(first_text).unwrap_or_else(|| UNTITLED_CHAT.to_owned())
}

/// How pages name an agent: `Name (id)`, or just the id when `agent.toml` sets no name.
pub(super) fn agent_label(config: &Config, agent: &AgentId) -> String {
    match config.agents.get(agent).and_then(|a| a.name.as_deref()) {
        Some(name) => format!("{name} ({agent})"),
        None => agent.to_string(),
    }
}

/// An agent the chat list offers to start a chat with.
pub(super) struct AgentChoice {
    pub(super) id: String,
    pub(super) label: String,
}

/// The agents `user` may start a chat with, by id: every global agent and their own user agents,
/// except the ones an admin disabled. Another user's agent is left out, so a chat with it can't be
/// started or opened.
pub(super) fn agent_choices(config: &Config, user: &UserId) -> Vec<AgentChoice> {
    config
        .agents
        .values()
        .filter(|agent| agent.usable_by(user) && !agent.disabled)
        .map(|agent| AgentChoice {
            id: agent.id.to_string(),
            label: agent_label(config, &agent.id),
        })
        .collect()
}

struct ChatItem {
    id: String,
    title: String,
    /// The agent that answers the chat's next message, as a label ([`item_agent`]); none if no
    /// route matches.
    agent: Option<String>,
    /// When the chat was last active.
    active: TimeView,
    /// The chat the page shows.
    current: bool,
    /// Whether the chat has no name its user gave it and the store has no first message with
    /// text for it, so `title` is [`UNTITLED_CHAT`] for want of either, not because the message
    /// says so. Only then does the chat's first message title it.
    untitled: bool,
}

impl ChatItem {
    /// The list's item for a chat as the store has it.
    fn stored(
        app: &WebApp,
        chat: ConversationActivity,
        open: Option<&ConversationId>,
        times: &Times,
    ) -> Self {
        Self::new(
            app,
            &chat.conversation,
            chat.title.as_deref(),
            chat.first_text.as_deref(),
            chat.last_active_at,
            open,
            times,
        )
    }

    /// The list's item for `chat`, last active at `active`, called `name` if its user named it,
    /// else by the first line of `first_text`.
    fn new(
        app: &WebApp,
        chat: &ConversationId,
        name: Option<&str>,
        first_text: Option<&str>,
        active: Timestamp,
        open: Option<&ConversationId>,
        times: &Times,
    ) -> Self {
        let line = name.map(str::to_owned).or_else(|| title_line(first_text));
        Self {
            current: open == Some(chat),
            id: chat.to_string(),
            untitled: line.is_none(),
            title: line.unwrap_or_else(|| UNTITLED_CHAT.to_owned()),
            agent: item_agent(app, chat),
            active: times.show(active),
        }
    }
}

/// The chat list beside every chat page: the user's chats or their archived chats, most recently
/// active first, with `open` marked current.
struct ChatList {
    chats: Vec<ChatItem>,
    /// Whether these are the archived chats.
    archived: bool,
    /// The page's CSRF token, for the form that starts a chat.
    csrf: String,
    /// Whether the list is an out-of-band update of an open page ([`ChatListUpdate`]).
    oob: bool,
}

impl ChatList {
    async fn load(
        app: &WebApp,
        user: &WebUser,
        open: Option<&ConversationId>,
        archived: bool,
    ) -> Result<Self, doozers_store::Error> {
        let channel = app.inner.channel.instance().as_str();
        let listed = app
            .inner
            .store
            .channel_conversations(channel, &user.user, archived, CHAT_LIST_LIMIT)
            .await?;
        let times = app.times(&user.user);
        let chats = listed
            .into_iter()
            .filter(|c| is_chat_id(c.conversation.as_str()))
            .map(|c| ChatItem::stored(app, c, open, &times))
            .collect();
        Ok(Self {
            chats,
            archived,
            csrf: user.csrf.clone(),
            oob: false,
        })
    }

    /// The open chat's title if the list has the chat.
    fn current_title(&self) -> Option<String> {
        self.chats
            .iter()
            .find(|chat| chat.current)
            .map(|chat| chat.title.clone())
    }
}

/// The open chat's heading and page title: its name or else its first message, "New chat" before
/// it has stored anything (`empty`), and "Chat" if the store can't be read. A chat too old to be
/// in `list` is read from the store by itself.
async fn open_chat_title(
    app: &WebApp,
    user: &WebUser,
    chat: &ConversationId,
    list: &ChatList,
    empty: bool,
) -> String {
    if let Some(title) = list.current_title() {
        return title;
    }
    if empty {
        return "New chat".to_owned();
    }
    let channel = app.inner.channel.instance().as_str();
    match app
        .inner
        .store
        .conversation_activity(channel, &user.user, chat)
        .await
    {
        Ok(Some(activity)) => {
            ChatItem::stored(app, activity, Some(chat), &app.times(&user.user)).title
        }
        Ok(None) => "Chat".to_owned(),
        Err(err) => {
            error!(error = %err, "cannot read a web chat");
            "Chat".to_owned()
        }
    }
}

/// What the event stream sends the open pages of a chat after the user posts a message.
#[derive(Template)]
#[template(path = "web/chat_list_update.html")]
struct ChatListUpdate {
    /// The user's chats with the posted-to chat first and current.
    list: ChatList,
    /// The chat's title, for its first message: the heading and the page title change to it.
    title: Option<String>,
    /// With the title, the agent that answers the chat ([`item_agent`]), which replaces the agent
    /// picker in the header: the chat has a message now. None if no route matches, which leaves the
    /// picker, since the message is dropped.
    agent: Option<String>,
}

#[derive(Template)]
#[template(path = "web/chats.html")]
struct ChatsPage {
    shell: Shell,
    list: ChatList,
}

/// `GET /`: the chat list, and no chat open.
async fn chats(State(app): State<WebApp>, user: WebUser) -> Response {
    chat_list_page(&app, &user, false).await
}

/// `GET /chats/archived`: the archived chats, and no chat open.
async fn archived_chats(State(app): State<WebApp>, user: WebUser) -> Response {
    chat_list_page(&app, &user, true).await
}

async fn chat_list_page(app: &WebApp, user: &WebUser, archived: bool) -> Response {
    match ChatList::load(app, user, None, archived).await {
        Ok(list) => http::render(&ChatsPage {
            shell: Shell::new(user, Nav::Chats),
            list,
        }),
        Err(err) => internal_error("cannot list the web chats", &err),
    }
}

/// `GET /chats/new`: what the old New chat link and old bookmarks reach. A GET starts nothing (a
/// prefetch, a link preview, or a reopened tab would), so it goes to the chat list, which has the
/// button that starts a chat.
async fn new_chat_moved(_: WebUser) -> Response {
    Redirect::to("/").into_response()
}

#[derive(Debug, Deserialize)]
struct NewChatForm {
    #[serde(default)]
    csrf: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

/// `POST /chats/new` (CSRF-checked): a fresh chat id, routed by the stored routes, then 303 to its
/// page; with `agent=<id>`, a chat with that agent ([`new_agent_chat_id`]), which must be one the
/// user may start a chat with. Nothing is stored until the first message. The agent picker of a
/// chat with no message yet posts here too: switching its agent is starting another chat.
async fn new_chat(
    State(app): State<WebApp>,
    user: WebUser,
    headers: HeaderMap,
    Form(form): Form<NewChatForm>,
) -> Response {
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let Some(agent) = form.agent.filter(|a| !a.is_empty()) else {
        return Redirect::to(&format!("/chats/{}", new_chat_id())).into_response();
    };
    let config = app.inner.agents.get();
    let Some(choice) = agent_choices(&config, &user.user)
        .into_iter()
        .find(|choice| choice.id == agent)
    else {
        return no_such_agent(&agent);
    };
    let agent = AgentId::new(choice.id).expect("a configured agent id");
    Redirect::to(&format!("/chats/{}", new_agent_chat_id(&agent))).into_response()
}

/// 404 for a chat with an agent that isn't configured.
fn no_such_agent(agent: &str) -> Response {
    error_page(
        StatusCode::NOT_FOUND,
        "No such agent",
        &format!("There is no agent `{agent}` to chat with."),
    )
}

/// For a chat started with an agent: the agent, or the agent as the error if it isn't configured
/// or is another user's. A disabled agent's chat still opens, so its history can be read; a post
/// to it is refused with [`AGENT_DISABLED`]. `Ok(None)` for a chat routed by the stored routes.
fn chosen_agent(
    app: &WebApp,
    chat: &ConversationId,
    user: &UserId,
) -> Result<Option<AgentId>, AgentId> {
    let Some(agent) = chat_agent(chat.as_str()) else {
        return Ok(None);
    };
    let config = app.inner.agents.get();
    if config
        .agents
        .get(&agent)
        .is_some_and(|configured| configured.usable_by(user))
    {
        Ok(Some(agent))
    } else {
        Err(agent)
    }
}

/// The agent that answers a message posted to `chat`, or `None` if nothing does: the agent the
/// chat was started with (`chosen`, from [`chosen_agent`]), or else the one the router picks for
/// it from the routes now, the way it routes a message posted here.
fn answering_agent(
    app: &WebApp,
    chat: &ConversationId,
    chosen: Option<AgentId>,
) -> Option<AgentId> {
    if chosen.is_some() {
        return chosen;
    }
    let conversation = ConversationRef {
        id: chat.clone(),
        kind: ConversationKind::Direct,
        title: None,
    };
    app.inner
        .routes
        .route(app.inner.channel.instance(), &conversation)
}

/// What a chat says when an admin disabled the agent that answers it.
const AGENT_DISABLED: &str =
    "An admin disabled this agent. It doesn't answer until an admin enables it.";

/// Whether `agent`, the one that answers a chat, is disabled.
fn agent_disabled(app: &WebApp, agent: Option<&AgentId>) -> bool {
    agent.is_some_and(|agent| {
        app.inner
            .agents
            .get()
            .agents
            .get(agent)
            .is_some_and(|configured| configured.disabled)
    })
}

/// [`answering_agent`] as a label.
fn answering_label(app: &WebApp, chat: &ConversationId, chosen: Option<AgentId>) -> Option<String> {
    let agent = answering_agent(app, chat, chosen)?;
    Some(agent_label(&app.inner.agents.get(), &agent))
}

/// The agent a chat list shows for `chat`, as a label: the one that answers its next message, the
/// way the chat's page names it ([`answering_label`]), so the list, the header, and the message box
/// agree. A chat started with an agent shows that agent, by id if it is no longer configured; any
/// other chat shows the agent the routes pick now, none if no route matches.
fn item_agent(app: &WebApp, chat: &ConversationId) -> Option<String> {
    match chat_agent(chat.as_str()) {
        Some(agent) => Some(agent_label(&app.inner.agents.get(), &agent)),
        None => answering_label(app, chat, None),
    }
}

/// An agent in the picker of a chat with no message yet.
struct AgentOption {
    id: String,
    label: String,
    /// Whether the agent answers the chat now.
    selected: bool,
}

#[derive(Template)]
#[template(path = "web/chat.html")]
struct ChatPage<'a> {
    shell: Shell,
    list: ChatList,
    title: String,
    /// The agent that answers a message posted to the chat, chosen or routed; none if no route
    /// matches, and the message would be dropped. The header names it, and so do the chat list and
    /// the message box.
    answering: Option<String>,
    /// The agents the chat can be switched to, if it has no message yet: nothing is stored for it,
    /// so another agent is another chat. `None` once it has a message, or if no agent is
    /// configured.
    picker: Option<Vec<AgentOption>>,
    /// Whether the user may open the route pages, to say where a missing route is added.
    admin: bool,
    /// Whether the chat is archived.
    archived: bool,
    /// Whether the chat has anything stored, so it can be archived and deleted.
    stored: bool,
    chat: &'a str,
    csrf: &'a str,
    cursor: String,
    truncated: bool,
    items: Vec<String>,
    compose: String,
}

/// `GET /chats/<id>`: the stored transcript, the user's messages not stored yet, live messages
/// and approval prompts, and the form, beside the chat list it is in (the archived chats for an
/// archived chat). The page follows `/chats/<id>/events` from the event it reflects.
///
/// Order matters. The hub snapshot comes first: anything published after it is replayed by the
/// event stream, so the page leaves out posts and tool calls it will replay. The posts the core
/// hasn't taken come next, then the transcript and the waiting inbox rows (one read): a post
/// acked in between is in the inbox by then. A live message the transcript already has (it
/// ended and was stored after the snapshot) is shown from the transcript only. A tool call is
/// shown once stored and its result published once stored, so the transcript is never behind an
/// event the snapshot covers.
async fn chat_page(State(app): State<WebApp>, user: WebUser, Path(chat): Path<String>) -> Response {
    let Some(chat) = chat_id(&chat) else {
        return not_found();
    };
    if let Err(response) = own_chat(&app, &user, &chat).await {
        return *response;
    }
    let chosen = match chosen_agent(&app, &chat, &user.user) {
        Ok(agent) => agent,
        Err(agent) => return no_such_agent(agent.as_str()),
    };
    let answering_id = answering_agent(&app, &chat, chosen);
    let config = app.inner.agents.get();
    let answering = answering_id
        .as_ref()
        .map(|agent| agent_label(&config, agent));
    let channel = &app.inner.channel;
    let hub = channel.hub(&chat);
    let snapshot = hub.snapshot();
    let unacked = channel.unacked(&chat);
    let transcript = match app
        .inner
        .store
        .conversation_transcript(
            channel.instance().as_str(),
            &chat,
            &user.user,
            HISTORY_LIMIT,
        )
        .await
    {
        Ok(transcript) => transcript,
        Err(err) => return internal_error("cannot load a web chat", &err),
    };
    let rows = &transcript.messages;
    let stored = !rows.is_empty() || !transcript.waiting.is_empty();
    let mut items = render::history(rows, &hub.tools_after(snapshot.seq));
    items.extend(render::waiting(
        rows,
        &transcript.waiting,
        unacked,
        &hub.posted_after(snapshot.seq),
    ));
    items.extend(
        snapshot
            .live
            .into_iter()
            .filter(|live| !render::is_stored(live, rows))
            .map(|live| live.html),
    );
    items.extend(
        snapshot
            .approvals
            .iter()
            .map(|approval| match &approval.sent {
                Some(label) => render::approval_answered(&approval.code, &approval.prompt, label),
                None => render::approval(
                    chat.as_str(),
                    &approval.code,
                    &approval.prompt,
                    Some(&user.csrf),
                ),
            }),
    );
    let instance = channel.instance().as_str();
    let archived = match app
        .inner
        .store
        .conversation_archived_at(instance, &chat)
        .await
    {
        Ok(archived_at) => archived_at.is_some(),
        Err(err) => return internal_error("cannot load a web chat", &err),
    };
    let list = match ChatList::load(&app, &user, Some(&chat), archived).await {
        Ok(list) => list,
        Err(err) => return internal_error("cannot list the web chats", &err),
    };
    let unstarted = rows.is_empty() && items.is_empty();
    let choices = agent_choices(&config, &user.user);
    let picker = (unstarted && !choices.is_empty()).then(|| {
        choices
            .into_iter()
            .map(|choice| AgentOption {
                selected: answering_id
                    .as_ref()
                    .is_some_and(|agent| agent.as_str() == choice.id),
                id: choice.id,
                label: choice.label,
            })
            .collect()
    });
    let title = open_chat_title(&app, &user, &chat, &list, unstarted).await;
    http::render(&ChatPage {
        shell: Shell::new(&user, Nav::Chats),
        title,
        list,
        picker,
        admin: super::admin::may_administer(&user),
        answering: answering.clone(),
        archived,
        stored,
        chat: chat.as_str(),
        csrf: &user.csrf,
        cursor: channel.hubs.cursor(snapshot.seq),
        truncated: rows.len() >= HISTORY_LIMIT as usize,
        items,
        compose: render::compose(
            chat.as_str(),
            &user.csrf,
            answering.as_deref(),
            "",
            agent_disabled(&app, answering_id.as_ref()).then_some(AGENT_DISABLED),
            false,
        ),
    })
}

/// The update that brings the open pages of `chat` up to date once the user posts `text` at `now`:
/// the chat list with the chat first (new, or moved up with `now` as its time) and marked current.
/// A chat the store has no first message for yet is untitled: its heading and page title get
/// the title too, from that message. The store has a message only once the core has taken it and
/// a turn saved it, so the first message is the oldest one waiting in the inbox, then the oldest
/// the core hasn't taken, then `text`. A chat that already has saved messages keeps its title, and
/// so does one the user named, whatever it has stored.
/// A chat the list doesn't have (new, or older than the list's last item) goes in at the top,
/// and the last item drops out of a full list. `None` if the store can't be read (logged).
async fn chat_list_update(
    app: &WebApp,
    user: &WebUser,
    chat: &ConversationId,
    text: &str,
    now: Timestamp,
) -> Option<String> {
    let channel = &app.inner.channel;
    let instance = channel.instance().as_str();
    let store = &app.inner.store;
    let failed = |what: &str, err: doozers_store::Error| {
        error!(error = %err, "{what}");
        None
    };
    let mut list = match ChatList::load(app, user, Some(chat), false).await {
        Ok(list) => list,
        Err(err) => return failed("cannot list the web chats", err),
    };
    let times = app.times(&user.user);
    let mut item = match list.chats.iter().position(|c| c.current) {
        Some(at) => list.chats.remove(at),
        None => {
            match store
                .conversation_activity(instance, &user.user, chat)
                .await
            {
                Ok(Some(stored)) => ChatItem::stored(app, stored, Some(chat), &times),
                // Nothing is stored yet.
                Ok(None) => ChatItem::new(app, chat, None, None, now, Some(chat), &times),
                Err(err) => return failed("cannot read a web chat", err),
            }
        }
    };
    let mut title = None;
    let agent = item.agent.clone();
    if item.untitled {
        match store
            .conversation_transcript(instance, chat, &user.user, 1)
            .await
        {
            Ok(transcript) if transcript.messages.is_empty() => {
                let queued =
                    transcript.waiting.iter().find_map(|entry| {
                        match serde_json::from_value(entry.payload.clone()) {
                            Ok(ChannelEvent::Message { message, .. }) => Some(message.text),
                            _ => None,
                        }
                    });
                let first = queued
                    .or_else(|| {
                        channel
                            .unacked(chat)
                            .into_iter()
                            .next()
                            .map(|(_, message)| message.text)
                    })
                    .unwrap_or_else(|| text.to_owned());
                item.title = chat_title(Some(&first));
                title = Some(item.title.clone());
            }
            Ok(_) => {}
            Err(err) => return failed("cannot read a web chat", err),
        }
    }
    item.active = times.show(now);
    list.chats.insert(0, item);
    list.chats.truncate(CHAT_LIST_LIMIT as usize);
    list.oob = true;
    Some(render::fragment(&ChatListUpdate { list, title, agent }))
}

#[derive(Debug, Deserialize)]
struct ComposeForm {
    #[serde(default)]
    csrf: Option<String>,
    text: String,
}

/// `POST /chats/<id>/messages`: posts the text as the user, taking an archived chat out of the
/// archive first. htmx gets a fresh form back, with focus in its message box (the message itself
/// arrives over the event stream); a plain form post is redirected to the chat.
async fn post_message(
    State(app): State<WebApp>,
    user: WebUser,
    Path(chat): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ComposeForm>,
) -> Response {
    let Some(chat) = chat_id(&chat) else {
        return not_found();
    };
    if let Err(response) = own_chat(&app, &user, &chat).await {
        return *response;
    }
    let chosen = match chosen_agent(&app, &chat, &user.user) {
        Ok(chosen) => chosen,
        Err(agent) => return no_such_agent(agent.as_str()),
    };
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let answering_id = answering_agent(&app, &chat, chosen);
    let disabled = agent_disabled(&app, answering_id.as_ref());
    let answering = answering_id
        .as_ref()
        .map(|agent| agent_label(&app.inner.agents.get(), agent));
    let htmx = is_htmx(&headers);
    let failed = |status: StatusCode, message: &str| {
        if htmx {
            // htmx only swaps successful responses: show the error in the form.
            Html(render::compose(
                chat.as_str(),
                &user.csrf,
                answering.as_deref(),
                &form.text,
                Some(message),
                true,
            ))
            .into_response()
        } else {
            error_page(status, "Message not sent", message)
        }
    };
    if disabled {
        return failed(StatusCode::CONFLICT, AGENT_DISABLED);
    }
    if form.text.trim().is_empty() {
        return failed(StatusCode::BAD_REQUEST, "Write a message first.");
    }
    if form.text.len() > MAX_MESSAGE_BYTES {
        return failed(
            StatusCode::PAYLOAD_TOO_LARGE,
            "That message is too long: at most 32 KiB.",
        );
    }
    let channel = app.inner.channel.instance().as_str();
    if let Err(err) = app
        .inner
        .store
        .unarchive_conversation(channel, &chat, &user.user)
        .await
    {
        return internal_error("cannot unarchive a web chat", &err);
    }
    let now = app.inner.clock.now();
    // Built first, so the update follows the post at once, ahead of anything the agent shows.
    let update = chat_list_update(&app, &user, &chat, &form.text, now).await;
    if let Err(Busy) = app.inner.channel.post(&user, &chat, &form.text, now) {
        return failed(StatusCode::SERVICE_UNAVAILABLE, &Busy.to_string());
    }
    if let Some(update) = update {
        app.inner.channel.hub(&chat).append(update);
    }
    if htmx {
        Html(render::compose(
            chat.as_str(),
            &user.csrf,
            answering.as_deref(),
            "",
            None,
            true,
        ))
        .into_response()
    } else {
        Redirect::to(&format!("/chats/{chat}")).into_response()
    }
}

#[derive(Debug, Deserialize)]
struct ApprovalForm {
    #[serde(default)]
    csrf: Option<String>,
    code: String,
    answer: String,
}

/// `POST /chats/<id>/approvals`: an approval button. Posts `yes <code>`, `yes! <code>`, or
/// `no <code>` as the user; htmx gets 204 (the answered prompt arrives over the event stream).
async fn post_approval(
    State(app): State<WebApp>,
    user: WebUser,
    Path(chat): Path<String>,
    headers: HeaderMap,
    Form(form): Form<ApprovalForm>,
) -> Response {
    let Some(chat) = chat_id(&chat) else {
        return not_found();
    };
    if let Err(response) = own_chat(&app, &user, &chat).await {
        return *response;
    }
    let chosen = match chosen_agent(&app, &chat, &user.user) {
        Ok(chosen) => chosen,
        Err(agent) => return no_such_agent(agent.as_str()),
    };
    if agent_disabled(&app, answering_agent(&app, &chat, chosen).as_ref()) {
        return error_page(StatusCode::CONFLICT, "Answer not sent", AGENT_DISABLED);
    }
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let (Some(answer), true) = (
        ApprovalAnswer::parse(&form.answer),
        is_approval_code(&form.code),
    ) else {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Not an answer",
            "That approval answer isn't valid.",
        );
    };
    let now = app.inner.clock.now();
    if let Err(Busy) = app
        .inner
        .channel
        .answer_approval(&user, &chat, &form.code, answer, now)
    {
        return error_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Answer not sent",
            &Busy.to_string(),
        );
    }
    if is_htmx(&headers) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Redirect::to(&format!("/chats/{chat}")).into_response()
    }
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    after: Option<String>,
}

/// What the event stream sends.
enum Item {
    Event(Arc<Event>),
    Reload,
}

/// `GET /chats/<id>/events`: server-sent events, each an HTML fragment for the message list
/// (event name `message`), starting after `Last-Event-ID` or `?after=`. Ends when the daemon
/// shuts down, or when the login ends ([`WebApp::login_ended`]): its session, or its right to log
/// its user in.
async fn events(
    State(app): State<WebApp>,
    user: WebUser,
    Path(chat): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(chat) = chat_id(&chat) else {
        return not_found();
    };
    if let Err(response) = own_chat(&app, &user, &chat).await {
        return *response;
    }
    let channel = app.inner.channel.clone();
    let cursor = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .or(query.after.as_deref());
    let subscription = channel.hub(&chat).subscribe(channel.hubs.after(cursor));
    let stream = event_stream(subscription)
        .map(move |item| Ok::<_, Infallible>(sse_event(&channel, item)))
        .take_until(app.inner.shutdown.clone().cancelled_owned())
        .take_until(app.clone().login_ended(user.user, user.sender, user.login));
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// A subscription's events: a reload notice if events were lost, the replay, then the feed
/// (with a reload notice whenever the stream falls behind it).
fn event_stream(subscription: Subscription) -> impl Stream<Item = Item> + Send + 'static {
    let Subscription {
        replay,
        gap,
        seq,
        feed,
    } = subscription;
    let last = replay.last().map_or(seq, |event| event.seq);
    let first = gap
        .then_some(Item::Reload)
        .into_iter()
        .chain(replay.into_iter().map(Item::Event));
    let live = stream::unfold((feed, last), |(mut feed, last)| async move {
        loop {
            match feed.recv().await {
                Ok(event) if event.seq > last => {
                    let seq = event.seq;
                    return Some((Item::Event(event), (feed, seq)));
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => return Some((Item::Reload, (feed, last))),
                Err(RecvError::Closed) => return None,
            }
        }
    });
    stream::iter(first).chain(live)
}

fn sse_event(channel: &WebChannel, item: Item) -> SseEvent {
    match item {
        Item::Event(event) => SseEvent::default()
            .event("message")
            .id(channel.hubs.cursor(event.seq))
            .data(&event.html),
        Item::Reload => SseEvent::default()
            .event("message")
            .data(render::reload_notice()),
    }
}

/// `filename*=` of `Content-Disposition` (RFC 6266, RFC 8187): UTF-8, percent-encoded.
fn encoded_filename(name: &str) -> String {
    let mut out = String::from("UTF-8''");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `GET /blobs/<sha256>`: an attachment, for a user who owns a message that refers to it
/// ([`BlobStore::reference_of`]; 404 for anyone else, an admin included, and for a blob that
/// isn't stored, so the answer doesn't say which). Served with the media type and name of the
/// user's own reference to it, `nosniff`
/// (from the security headers), and `Content-Security-Policy: sandbox`, and as a download unless
/// it's a raster image, so a stored HTML or SVG blob can never run in Doozers' origin.
async fn blob(State(app): State<WebApp>, user: WebUser, Path(id): Path<String>) -> Response {
    let Ok(id) = id.parse::<MediaId>() else {
        return not_found();
    };
    // The type and name are the user's own reference's: the blob row keeps the first sender's.
    let shown = match app.inner.blobs.reference_of(&id, &user.user).await {
        Ok(Some(shown)) => shown,
        Ok(None) => return not_found(),
        Err(err) => return internal_error("cannot look up a blob's messages", &err),
    };
    let blob = match app.inner.blobs.get(&id).await {
        Ok(Some(blob)) => blob,
        Ok(None) => return not_found(),
        Err(err) => return internal_error("cannot read a blob", &err),
    };
    let size = blob.media.size;
    let content_type = HeaderValue::from_str(&shown.media_type)
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let disposition = if render::is_inline_image(&shown.media_type) {
        HeaderValue::from_static("inline")
    } else {
        let name = shown.name.as_deref().unwrap_or(shown.id.as_str());
        HeaderValue::from_str(&format!("attachment; filename*={}", encoded_filename(name)))
            .unwrap_or(HeaderValue::from_static("attachment"))
    };
    let mut response = Response::new(Body::from_stream(ReaderStream::new(blob.reader)));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, content_type);
    headers.insert(CONTENT_LENGTH, HeaderValue::from(size));
    headers.insert(CONTENT_DISPOSITION, disposition);
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(BLOB_CACHE_CONTROL));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_titles_use_the_first_line_cut_to_at_most_80_characters() {
        assert_eq!(chat_title(None), "Untitled chat");
        assert_eq!(chat_title(Some("  \n\n ")), "Untitled chat");
        assert_eq!(chat_title(Some("\n  hello there \nmore")), "hello there");
        let long = "é".repeat(100);
        let title = chat_title(Some(&long));
        assert_eq!(title.chars().count(), CHAT_TITLE_MAX);
        assert_eq!(title, format!("{}…", "é".repeat(CHAT_TITLE_MAX - 1)));
        assert_eq!(chat_title(Some(&"x".repeat(80))), "x".repeat(80));
        assert_eq!(chat_title(Some(&"x".repeat(81))).chars().count(), 80);
        // The agent loop's time prefix isn't part of the title.
        assert_eq!(
            chat_title(Some("[Thu 2026-10-22 14:03 PDT] what's on today?\nmore")),
            "what's on today?"
        );
        assert_eq!(
            chat_title(Some("[Thu 2026-10-22 14:03 PDT]")),
            "Untitled chat"
        );
    }

    #[test]
    fn download_names_are_percent_encoded() {
        assert_eq!(encoded_filename("report.pdf"), "UTF-8''report.pdf");
        assert_eq!(
            encoded_filename("a b\"c;é.txt"),
            "UTF-8''a%20b%22c%3B%C3%A9.txt"
        );
    }
}

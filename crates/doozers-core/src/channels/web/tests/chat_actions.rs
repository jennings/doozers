//! Router-level tests of archiving and deleting chats, over the test configuration with the
//! in-memory fake environment connected as `box`.

use std::sync::atomic::{AtomicBool, Ordering};

use doozers_store::{DeleteReason, WorkspaceOwner};
use doozers_types::{EnvironmentInfo, WorkspaceId};
use serde_json::json;

use crate::workspaces::fake::{Fake, TestClock};
use crate::workspaces::{WorkspaceState, Workspaces};

use super::*;

const ENVIRONMENT: &str =
    "[environment.box]\ncomponent = \"docker\"\naddress = \"http://127.0.0.1:9000\"\n";

/// What the delete route is told about the chat being worked on.
#[derive(Debug, Default)]
struct FakeActivity {
    busy: AtomicBool,
}

#[async_trait]
impl ChatActivity for FakeActivity {
    async fn is_busy(&self, _channel: &str, _conversation: &ConversationId) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

pub(super) struct Chats {
    pub(super) env: Env,
    activity: Arc<FakeActivity>,
    workspaces: Workspaces,
    fake: Arc<Fake>,
}

impl Chats {
    pub(super) async fn new() -> Self {
        let env = env_with_toml(WebConfig::default(), &["web:owner"], ENVIRONMENT).await;
        let clock = TestClock::new();
        let fake = Fake::new(clock.clone());
        env.registry
            .register_environment(
                &InstanceName::new("box").unwrap(),
                fake.clone(),
                EnvironmentInfo {
                    options_schema: json!({"type": "object"}),
                },
                crate::registry::EnvironmentCapabilities::default(),
            )
            .unwrap();
        let ssh_keys =
            crate::ssh::SshKeys::for_tests(env.store.clone(), env._dir.path(), clock.clone()).await;
        let workspaces = Workspaces::new(env.store.clone(), env.registry.clone(), clock, ssh_keys);
        Self {
            env,
            activity: Arc::default(),
            workspaces,
            fake,
        }
    }

    pub(super) fn router(&self, user: Option<WebUser>) -> axum::Router {
        let app = self
            .env
            .app
            .install_chat_deletion(
                self.env.app.install(RouterBuilder::new()),
                self.activity.clone(),
                self.workspaces.clone(),
            )
            .build();
        match user {
            Some(user) => app.layer(Extension(user)),
            None => app,
        }
    }

    /// `POST /chats/<chat>/<action>` as the owner with the CSRF token in the form: the status and
    /// `Location`.
    async fn post(&self, chat: &ConversationId, action: &str) -> (StatusCode, Option<String>) {
        let response = call(
            self.router(Some(owner())),
            Method::POST,
            &format!("/chats/{chat}/{action}"),
            &[],
            Some(&format!("csrf={CSRF}")),
        )
        .await;
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        (response.status(), location)
    }

    /// `POST /chats/<chat>/rename` as the owner with `title` (already URL-encoded) in the form:
    /// the status and `Location`.
    async fn rename(&self, chat: &ConversationId, title: &str) -> (StatusCode, Option<String>) {
        self.rename_as(owner(), chat, title).await
    }

    async fn rename_as(
        &self,
        user: WebUser,
        chat: &ConversationId,
        title: &str,
    ) -> (StatusCode, Option<String>) {
        let response = call(
            self.router(Some(user)),
            Method::POST,
            &format!("/chats/{chat}/rename"),
            &[],
            Some(&format!("csrf={CSRF}&title={title}")),
        )
        .await;
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        (response.status(), location)
    }

    async fn page(&self, path: &str) -> String {
        let response = call(self.router(Some(owner())), Method::GET, path, &[], None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        body_text(response).await
    }

    /// A workspace of `jeeves` in `chat`.
    async fn create_workspace(&self, chat: &ConversationId) -> WorkspaceId {
        self.workspaces
            .create(&workspace_owner(chat), "box", json!({}), None)
            .await
            .unwrap()
            .id
    }
}

fn workspace_owner(chat: &ConversationId) -> WorkspaceOwner {
    WorkspaceOwner::Conversation {
        agent: AgentId::new("jeeves").unwrap(),
        channel: INSTANCE.into(),
        conversation: chat.clone(),
        user: Some(identity::owner()),
    }
}

fn other_chat() -> ConversationId {
    ConversationId::new("a".repeat(32)).unwrap()
}

/// `chat()` ("kept for later") and [`other_chat`] ("still going"), stored.
async fn two_chats(env: &Env) {
    store_chat(
        env,
        &chat(),
        INSTANCE,
        vec![stored(Role::User, vec![text("kept for later")])],
    )
    .await;
    store_chat(
        env,
        &other_chat(),
        INSTANCE,
        vec![stored(Role::User, vec![text("still going")])],
    )
    .await;
}

#[tokio::test]
async fn archiving_moves_a_chat_to_the_archived_list_until_unarchived() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let home = chats.page("/").await;
    assert!(home.contains(r#"href="/chats/archived""#), "{home}");
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(
        page.contains(&format!(r#"action="/chats/{}/archive""#, chat())),
        "{page}"
    );
    assert!(!page.contains("This chat is archived"), "{page}");

    assert_eq!(
        chats.post(&chat(), "archive").await,
        (StatusCode::SEE_OTHER, Some("/".to_owned()))
    );
    let home = chats.page("/").await;
    assert!(!home.contains("kept for later"), "{home}");
    assert!(home.contains("still going"), "{home}");
    let archived = chats.page("/chats/archived").await;
    assert!(archived.contains("<h1>Archived chats</h1>"), "{archived}");
    assert!(archived.contains("kept for later"), "{archived}");
    assert!(!archived.contains("still going"), "{archived}");
    assert!(!archived.contains(r#"action="/chats/new""#), "{archived}");

    // Its page is beside the archived list, says so, and offers Unarchive instead.
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(page.contains("This chat is archived"), "{page}");
    assert!(
        page.contains(&format!(
            r#"<a href="/chats/{}" aria-current="page"><span class="chat-item-title">kept for later</span>"#,
            chat()
        )),
        "{page}"
    );
    assert!(!page.contains("still going"), "{page}");
    assert!(
        page.contains(&format!(r#"action="/chats/{}/unarchive""#, chat())),
        "{page}"
    );
    assert!(
        !page.contains(&format!(r#"action="/chats/{}/archive""#, chat())),
        "{page}"
    );

    assert_eq!(
        chats.post(&chat(), "unarchive").await,
        (StatusCode::SEE_OTHER, Some(format!("/chats/{}", chat())))
    );
    assert!(chats.page("/").await.contains("kept for later"));
    assert!(
        chats
            .page("/chats/archived")
            .await
            .contains("No archived chats.")
    );
}

#[tokio::test]
async fn archiving_keeps_the_chats_workspace() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let id = chats.create_workspace(&chat()).await;
    chats.post(&chat(), "archive").await;
    let record = chats.env.store.workspace(&id).await.unwrap().unwrap();
    assert_eq!(record.state, WorkspaceState::Active);
    assert!(chats.fake.has(&id));
}

#[tokio::test]
async fn posting_in_an_archived_chat_brings_it_back() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    chats.post(&chat(), "archive").await;
    let response = call(
        chats.router(Some(owner())),
        Method::POST,
        &format!("/chats/{}/messages", chat()),
        &[("hx-request", "true"), ("x-csrf-token", CSRF)],
        Some("text=back+again"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(chats.env.pending_texts().await, ["back again"]);
    assert!(chats.page("/").await.contains("kept for later"));
}

#[tokio::test]
async fn deleting_removes_the_chat_and_its_workspace() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let id = chats.create_workspace(&chat()).await;
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(page.contains(r#"commandfor="delete-chat""#), "{page}");
    assert!(
        page.contains(r#"<button class="button-quiet" autofocus>Cancel</button>"#),
        "{page}"
    );
    assert_eq!(page.matches("autofocus").count(), 1, "{page}");
    assert!(
        page.contains(&format!(r#"action="/chats/{}/delete""#, chat())),
        "{page}"
    );

    assert_eq!(
        chats.post(&chat(), "delete").await,
        (StatusCode::SEE_OTHER, Some("/".to_owned()))
    );
    let home = chats.page("/").await;
    assert!(!home.contains("kept for later"), "{home}");
    assert!(home.contains("still going"), "{home}");
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(!page.contains("kept for later"), "{page}");
    assert!(
        page.contains(r#"<h2 id="chat-title" title="New chat">New chat</h2>"#),
        "{page}"
    );
    let deleted = chats
        .workspaces
        .last_deleted(&workspace_owner(&chat()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted.id, id);
    assert_eq!(deleted.state, WorkspaceState::Deleted);
    assert_eq!(deleted.delete_reason, Some(DeleteReason::ChatDeleted));
    assert!(!chats.fake.has(&id));
    // Gone: nothing to delete or archive any more.
    assert_eq!(chats.post(&chat(), "delete").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        chats.post(&chat(), "archive").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn deleting_an_archived_chat_returns_to_the_archived_list() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    chats.post(&chat(), "archive").await;
    assert_eq!(
        chats.post(&chat(), "delete").await,
        (StatusCode::SEE_OTHER, Some("/chats/archived".to_owned()))
    );
    assert!(
        chats
            .page("/chats/archived")
            .await
            .contains("No archived chats.")
    );
}

#[tokio::test]
async fn a_chat_being_worked_on_is_not_deleted() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let id = chats.create_workspace(&chat()).await;

    chats.activity.busy.store(true, Ordering::SeqCst);
    assert_eq!(chats.post(&chat(), "delete").await.0, StatusCode::CONFLICT);
    chats.activity.busy.store(false, Ordering::SeqCst);

    // A post the core hasn't taken yet.
    chats
        .env
        .channel
        .post(&owner(), &chat(), "one more thing", Timestamp::now())
        .unwrap();
    assert_eq!(chats.post(&chat(), "delete").await.0, StatusCode::CONFLICT);

    assert!(chats.page("/").await.contains("kept for later"));
    let record = chats.env.store.workspace(&id).await.unwrap().unwrap();
    assert_eq!(record.state, WorkspaceState::Active);
}

#[tokio::test]
async fn chat_actions_need_a_login_and_the_csrf_token() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    for action in ["rename", "archive", "unarchive", "delete"] {
        let path = format!("/chats/{}/{action}", chat());
        let form = format!("csrf={CSRF}");
        let response = call(chats.router(None), Method::POST, &path, &[], Some(&form)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        for (headers, form) in [
            (vec![], String::new()),
            (vec![("x-csrf-token", "wrong")], "csrf=wrong".to_owned()),
        ] {
            let response = call(
                chats.router(Some(owner())),
                Method::POST,
                &path,
                &headers,
                Some(&form),
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path} {form}");
        }
    }
    let home = chats.page("/").await;
    assert!(home.contains("kept for later"), "{home}");
}

#[tokio::test]
async fn a_chat_with_nothing_stored_has_no_actions() {
    let chats = Chats::new().await;
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(!page.contains("/archive\""), "{page}");
    assert!(!page.contains("/rename"), "{page}");
    assert!(!page.contains("delete-chat"), "{page}");
    assert_eq!(
        chats.post(&chat(), "archive").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(chats.post(&chat(), "delete").await.0, StatusCode::NOT_FOUND);
    // Nothing to name either: the form and the post both answer 404.
    let path = format!("/chats/{}/rename", chat());
    let response = call(chats.router(Some(owner())), Method::GET, &path, &[], None).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        chats.rename(&chat(), "A+name").await.0,
        StatusCode::NOT_FOUND
    );
    let bad = ConversationId::new("not-a-chat").unwrap();
    assert_eq!(chats.post(&bad, "delete").await.0, StatusCode::NOT_FOUND);
}

/// The heading and the document title of a chat page, and the chat's titles in the list.
fn heading(page: &str, title: &str) -> bool {
    page.contains(&format!(
        r#"<h2 id="chat-title" title="{title}">{title}</h2>"#
    )) && page.contains(&format!("<title>{title} - Doozers</title>"))
}

#[tokio::test]
async fn renaming_a_chat_titles_it_everywhere_until_the_name_is_cleared() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let path = format!("/chats/{}", chat());
    let page = chats.page(&path).await;
    assert!(
        page.contains(&format!(
            r#"<a class="button button-small chat-rename" href="{path}/rename" aria-label="Rename chat""#
        )),
        "{page}"
    );

    // The form has the current title in it, a limit, and the token.
    let form = chats.page(&format!("{path}/rename")).await;
    assert!(form.contains(r#"value="kept for later""#), "{form}");
    // It names the chat it renames, in the heading and the tab title.
    assert!(form.contains("<h1>Rename “kept for later”</h1>"), "{form}");
    assert!(
        form.contains("<title>Rename “kept for later” - Doozers</title>"),
        "{form}"
    );
    assert!(form.contains(r#"maxlength="80""#), "{form}");
    assert!(
        form.contains(&format!(r#"name="csrf" value="{CSRF}""#)),
        "{form}"
    );
    assert!(
        form.contains(&format!(r#"action="{path}/rename""#)),
        "{form}"
    );
    assert!(form.contains("Leave it empty"), "{form}");

    // The name is trimmed. It's the title of the list, the heading, and the document.
    assert_eq!(
        chats.rename(&chat(), "++Trip+%3Cplans%3E++").await,
        (StatusCode::SEE_OTHER, Some(path.clone()))
    );
    let page = chats.page(&path).await;
    assert!(heading(&page, "Trip &#60;plans&#62;"), "{page}");
    // The agent that answers is still named beside the name, and Rename is with the others.
    assert!(
        page.contains(r#"<span id="chat-agent" class="muted">with Jeeves (jeeves)</span>"#),
        "{page}"
    );
    // The first message is still the first message, though it isn't the title.
    assert!(page.contains("<p>kept for later</p>"), "{page}");
    let home = chats.page("/").await;
    assert!(
        home.contains(r#"<span class="chat-item-title">Trip &#60;plans&#62;</span>"#),
        "{home}"
    );
    assert!(!home.contains("kept for later"), "{home}");
    assert!(home.contains("still going"), "{home}");
    let form = chats.page(&format!("{path}/rename")).await;
    assert!(form.contains(r#"value="Trip &#60;plans&#62;""#), "{form}");

    // Archiving keeps the name, in the archived list too.
    chats.post(&chat(), "archive").await;
    let archived = chats.page("/chats/archived").await;
    assert!(archived.contains("Trip &#60;plans&#62;"), "{archived}");
    assert!(!archived.contains("kept for later"), "{archived}");
    let page = chats.page(&path).await;
    assert!(heading(&page, "Trip &#60;plans&#62;"), "{page}");
    chats.post(&chat(), "unarchive").await;
    assert!(heading(&chats.page(&path).await, "Trip &#60;plans&#62;"));

    // A name of exactly the limit is fine, and replaces the one before.
    let long = "n".repeat(80);
    assert_eq!(chats.rename(&chat(), &long).await.0, StatusCode::SEE_OTHER);
    assert!(heading(&chats.page(&path).await, &long));

    // An empty name goes back to the first message.
    assert_eq!(
        chats.rename(&chat(), "+++").await,
        (StatusCode::SEE_OTHER, Some(path.clone()))
    );
    let page = chats.page(&path).await;
    assert!(heading(&page, "kept for later"), "{page}");
    assert!(
        chats
            .page("/")
            .await
            .contains(r#"<span class="chat-item-title">kept for later</span>"#)
    );
}

#[tokio::test]
async fn deleting_a_chat_deletes_its_name() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    chats.rename(&chat(), "Doomed").await;
    assert_eq!(chats.post(&chat(), "delete").await.0, StatusCode::SEE_OTHER);
    assert!(!chats.page("/").await.contains("Doomed"));
    // The same id, started again, is titled by its first message.
    store_chat(
        &chats.env,
        &chat(),
        INSTANCE,
        vec![stored(Role::User, vec![text("starting over")])],
    )
    .await;
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(heading(&page, "starting over"), "{page}");
}

#[tokio::test]
async fn a_name_that_is_too_long_or_has_line_breaks_shows_the_form_again() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let path = format!("/chats/{}/rename", chat());
    let too_long = "n".repeat(81);
    for (title, message) in [
        (too_long.as_str(), "Use at most 80 characters."),
        ("two%0Alines", "Use a single line, without line breaks."),
    ] {
        let response = call(
            chats.router(Some(owner())),
            Method::POST,
            &path,
            &[],
            Some(&format!("csrf={CSRF}&title={title}")),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{title}");
        let body = body_text(response).await;
        assert!(body.contains(message), "{body}");
        assert!(body.contains(r#"role="alert""#), "{body}");
        assert!(body.contains(&format!(r#"action="{path}""#)), "{body}");
        assert!(
            body.contains(&format!(r#"name="csrf" value="{CSRF}""#)),
            "{body}"
        );
    }
    // The chat is as it was.
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(heading(&page, "kept for later"), "{page}");
}

#[tokio::test]
async fn only_the_owner_of_a_chat_can_rename_it() {
    let chats = Chats::new().await;
    two_chats(&chats.env).await;
    let stranger = WebUser {
        user: UserId::new("someone").unwrap(),
        role: doozers_store::Role::Member,
        ..owner()
    };
    let path = format!("/chats/{}/rename", chat());
    let response = call(
        chats.router(Some(stranger.clone())),
        Method::GET,
        &path,
        &[],
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        chats.rename_as(stranger, &chat(), "Mine").await.0,
        StatusCode::NOT_FOUND
    );
    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(heading(&page, "kept for later"), "{page}");
}

#[tokio::test]
async fn the_form_takes_back_the_title_of_a_long_first_message() {
    let chats = Chats::new().await;
    store_chat(
        &chats.env,
        &chat(),
        INSTANCE,
        vec![stored(Role::User, vec![text(&"w".repeat(100))])],
    )
    .await;
    let path = format!("/chats/{}", chat());
    // The automatic title is 80 characters with its ellipsis, so it is a name the form accepts.
    let title = format!("{}…", "w".repeat(79));
    assert_eq!(title.chars().count(), 80);
    let form = chats.page(&format!("{path}/rename")).await;
    assert!(form.contains(&format!(r#"value="{title}""#)), "{form}");
    assert_eq!(
        chats
            .rename(&chat(), &format!("{}%E2%80%A6", "w".repeat(79)))
            .await,
        (StatusCode::SEE_OTHER, Some(path.clone()))
    );
    let page = chats.page(&path).await;
    assert!(heading(&page, &title), "{page}");
}

#[tokio::test]
async fn a_chat_with_nothing_to_call_it_by_has_an_empty_field() {
    let chats = Chats::new().await;
    store_chat(
        &chats.env,
        &chat(),
        INSTANCE,
        vec![stored(Role::User, vec![text("  ")])],
    )
    .await;
    let form = chats.page(&format!("/chats/{}/rename", chat())).await;
    assert!(form.contains("<h1>Rename chat</h1>"), "{form}");
    assert!(
        form.contains("<title>Rename chat - Doozers</title>"),
        "{form}"
    );
    assert!(form.contains(r#"value="""#), "{form}");
}

#[tokio::test]
async fn a_chat_too_old_for_the_list_still_has_its_title_in_the_heading() {
    let chats = Chats::new().await;
    let old = Timestamp::now()
        .checked_sub(std::time::Duration::from_secs(30 * 86400))
        .unwrap();
    let other = other_chat();
    for (id, first) in [(chat(), "long ago"), (other.clone(), "even longer ago")] {
        store_chat(
            &chats.env,
            &id,
            INSTANCE,
            vec![Message {
                meta: MessageMeta::new(old),
                ..stored(Role::User, vec![text(first)])
            }],
        )
        .await;
    }
    for n in 0..pages::CHAT_LIST_LIMIT {
        let id = ConversationId::new(format!("{n:032x}")).unwrap();
        store_chat(
            &chats.env,
            &id,
            INSTANCE,
            vec![stored(Role::User, vec![text(&format!("chat {n}"))])],
        )
        .await;
    }
    chats.rename(&chat(), "Named+long+ago").await;
    assert!(!chats.page("/").await.contains("long ago"));

    let page = chats.page(&format!("/chats/{}", chat())).await;
    assert!(heading(&page, "Named long ago"), "{page}");
    let page = chats.page(&format!("/chats/{other}")).await;
    assert!(heading(&page, "even longer ago"), "{page}");
}

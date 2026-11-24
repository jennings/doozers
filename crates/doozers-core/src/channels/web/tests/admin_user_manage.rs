//! The user management pages (`/admin/invite-user`, `/admin/users/<id>` and what it posts to)
//! through the real handlers: requests carry a session cookie, as a browser's do, so the role of
//! the one asking is read from the stored users, and a link is spent the way its user would.

use super::admin::session_of;
use super::admin_users::{Pages, stale_admin};
use super::agents::guest;
use super::ssh_keys::url_encode;
use super::*;
use crate::time_format::{DateFormat, TimeFormat};

/// What a request got back.
struct Reply {
    status: StatusCode,
    body: String,
    location: Option<String>,
}

impl Pages {
    /// `method path` from the browser logged in with `token`: its cookie and, for a POST, its CSRF
    /// token and `pairs`, URL-encoded.
    async fn browse(
        &self,
        token: &str,
        method: Method,
        path: &str,
        pairs: &[(&str, &str)],
    ) -> Reply {
        let mut form = format!("csrf={}", auth::cookie_csrf(token));
        for (name, value) in pairs {
            form.push_str(&format!("&{name}={}", url_encode(value)));
        }
        let cookie = session(token);
        let post = method == Method::POST;
        let response = call(
            self.router(None),
            method,
            path,
            &[("cookie", &cookie)],
            post.then_some(form.as_str()),
        )
        .await;
        let status = response.status();
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store", "{path}");
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        Reply {
            status,
            body: body_text(response).await,
            location,
        }
    }

    async fn page(&self, token: &str, path: &str) -> Reply {
        self.browse(token, Method::GET, path, &[]).await
    }

    async fn submit(&self, token: &str, path: &str, pairs: &[(&str, &str)]) -> Reply {
        self.browse(token, Method::POST, path, pairs).await
    }

    /// Spends the link at the end of `html` as its user's browser: the session token it starts.
    async fn spend(&self, html: &str) -> String {
        let response = redeem(self.router(None), &link_token(html), &[]).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[LOCATION], "/setup");
        cookie_token(set_cookies(&response)[0])
    }
}

/// The token in the link a page shows.
fn link_token(html: &str) -> String {
    let (at, prefix) = ["/invite/", "/recover/"]
        .iter()
        .find_map(|prefix| html.find(prefix).map(|at| (at, prefix)))
        .expect("the page shows a link");
    let at = at + prefix.len();
    html[at..at + 64].to_owned()
}

/// The user with `username`, whose id is a random one.
fn by_username(p: &Pages, username: &str) -> crate::users::User {
    p.users
        .list()
        .get()
        .by_username(username)
        .unwrap_or_else(|| panic!("no user {username}"))
        .clone()
}

fn role_of(p: &Pages, name: &str) -> UserRole {
    p.user(name).unwrap().role
}

use doozers_store::InviteKind;
use doozers_store::Role as UserRole;

#[tokio::test]
async fn only_an_admin_manages_users_and_every_post_needs_the_csrf_token() {
    let p = Pages::new().await;
    let mia = session_of(&p.env, "mia").await;
    let owner = session_of(&p.env, "owner").await;
    let routes = [
        (Method::GET, "/admin/invite-user"),
        (Method::POST, "/admin/invite-user"),
        (Method::GET, "/admin/users/mia"),
        (Method::POST, "/admin/users/mia/details"),
        (Method::POST, "/admin/users/mia/role"),
        (Method::POST, "/admin/users/mia/proxy-identity"),
        (Method::POST, "/admin/users/mia/disable"),
        (Method::POST, "/admin/users/mia/enable"),
        (Method::POST, "/admin/users/mia/recovery-link"),
    ];
    for (method, path) in &routes {
        let (status, ..) = p.send(None, method.clone(), path, true).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        let (status, body, _) = p.send(Some(guest()), method.clone(), path, true).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        assert!(body.contains("Only an admin"), "{body}");
        // A member's real session is refused too, whatever the form says.
        let pairs = [
            ("username", "taken-by-a-member"),
            ("display_name", "Member"),
            ("role", "admin"),
            ("proxy_identity", "m@example.com"),
        ];
        let reply = p.browse(&mia, method.clone(), path, &pairs).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} {path}");
        // An admin's post without the token is refused before anything is read.
        if *method == Method::POST {
            let (status, ..) = p
                .send(Some(owner_user()), method.clone(), path, false)
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }
    let mia = p.user("mia").unwrap();
    assert_eq!((mia.role, mia.username.as_str()), (UserRole::Member, "mia"));
    assert!(p.user("taken-by-a-member").is_none());

    // An id that isn't a user is a 404, in a path that is shaped like one or not.
    for id in ["nobody", "a%20b"] {
        let reply = p.page(&owner, &format!("/admin/users/{id}")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{id}");
        for action in [
            "details",
            "role",
            "proxy-identity",
            "disable",
            "enable",
            "recovery-link",
        ] {
            let reply = p
                .submit(
                    &owner,
                    &format!("/admin/users/{id}/{action}"),
                    &[("role", "admin")],
                )
                .await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{id} {action}");
        }
    }
}

fn owner_user() -> WebUser {
    owner()
}

#[tokio::test]
async fn the_list_and_the_page_show_when_a_user_last_signed_in() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let html = p.page(&owner, "/admin/users/mia").await.body;
    // Examples are in the help text. A placeholder would look like a value already filled in.
    assert!(!html.contains("placeholder="), "{html}");
    assert!(
        html.contains("such as <code>alice@example.com</code>"),
        "{html}"
    );
    assert!(html.contains("<dt>Last sign-in</dt>"), "{html}");
    assert!(html.contains("<dd>Never</dd>"), "{html}");
    let list = p.page(&owner, "/admin/users").await.body;
    assert!(list.contains(r#"href="/admin/invite-user""#), "{list}");

    // Signing in with the link records it, and the page reads the stored time.
    let _mia = session_of(&p.env, "mia").await;
    let html = p.page(&owner, "/admin/users/mia").await.body;
    assert!(!html.contains("<dd>Never</dd>"), "{html}");
    assert!(
        html.contains(r#"<dd><time datetime=""#) && html.contains(">just now</time></dd>"),
        "{html}"
    );
    let list = p.page(&owner, "/admin/users").await.body;
    assert!(list.contains(r#"href="/admin/users/mia""#), "{list}");
    let row = |name: &str| {
        let start = list.find(&format!(r#"<tr id="user-{name}">"#)).unwrap();
        let end = start + list[start..].find("</tr>").unwrap();
        list[start..end].to_owned()
    };
    assert!(row("mia").contains(">just now</time></td>"), "{list}");
    assert!(row("root").contains(">Never</td>"), "{list}");
}

#[tokio::test]
async fn an_invited_user_sets_up_through_the_link_and_the_page_shows_it_once() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let form = p.page(&owner, "/admin/invite-user").await;
    assert_eq!(form.status, StatusCode::OK, "{}", form.body);
    assert!(form.body.contains(r#"name="username""#), "{}", form.body);
    // A new user's names can be changed later, which the form says.
    assert!(form.body.contains("Can be changed later."), "{}", form.body);

    let created = p
        .submit(
            &owner,
            "/admin/invite-user",
            &[
                ("username", "newbie"),
                ("display_name", "New Bie"),
                ("role", "member"),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert!(
        created.body.contains("<h1>Invite link</h1>"),
        "{}",
        created.body
    );
    assert!(
        created.body.contains("<code>newbie</code>"),
        "{}",
        created.body
    );
    let newbie = by_username(&p, "newbie");
    assert_eq!((newbie.role, newbie.is_active()), (UserRole::Member, true));
    assert_eq!(newbie.display_name, "New Bie");
    // An opaque random id, not the username, and the identity a web login acts as.
    let id = newbie.id.to_string();
    assert!(id.len() == 32 && id != "newbie", "{id}");
    assert_eq!(
        newbie
            .identities
            .iter()
            .map(|i| i.identity.as_str())
            .collect::<Vec<_>>(),
        [format!("web:{id}")]
    );
    // The link is an invite's, on the answer, with a way to copy it; the user's page doesn't show
    // it again.
    assert!(
        created.body.contains("invite them to Doozers"),
        "{}",
        created.body
    );
    assert!(created.body.contains("/invite/"), "{}", created.body);
    assert!(!created.body.contains("/recover/"), "{}", created.body);
    assert!(
        created.body.contains(r#"data-copy-from="link""#),
        "{}",
        created.body
    );
    assert!(
        created
            .body
            .contains(crate::http::assets::copy_script_path()),
        "the page loads the script that shows the copy button"
    );
    let page = p.page(&owner, &format!("/admin/users/{id}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("<code>newbie</code>"), "{}", page.body);
    assert!(!page.body.contains("/invite/"), "{}", page.body);
    assert!(!page.body.contains("/recover/"), "{}", page.body);

    // The invited user opens the link and lands where they set up how they sign in.
    let token = p.spend(&created.body).await;
    let setup = p.page(&token, "/setup").await;
    assert_eq!(setup.status, StatusCode::OK, "{}", setup.body);
    assert!(
        setup
            .body
            .contains(r#"<a href="/setup/password">Password</a>"#),
        "{}",
        setup.body
    );
    let stored = p
        .env
        .store
        .web_session(&token, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.user, newbie.id);
    assert_eq!(stored.method, doozers_store::SignInMethod::Invite);
    // A member, so not the admin pages, and the link works once.
    assert_eq!(
        p.page(&token, "/admin/users").await.status,
        StatusCode::FORBIDDEN
    );
    let again = redeem(p.router(None), &link_token(&created.body), &[]).await;
    assert_eq!(again.status(), StatusCode::GONE);

    // An invited admin has the admin pages, and every user gets an id of their own.
    let boss = p
        .submit(
            &owner,
            "/admin/invite-user",
            &[
                ("username", "boss"),
                ("display_name", "The Boss"),
                ("role", "admin"),
            ],
        )
        .await;
    assert_eq!(boss.status, StatusCode::OK, "{}", boss.body);
    let boss_token = p.spend(&boss.body).await;
    assert_eq!(
        p.page(&boss_token, "/admin/users").await.status,
        StatusCode::OK
    );
    assert_ne!(by_username(&p, "boss").id, newbie.id);
}

#[tokio::test]
async fn an_invite_that_is_refused_shows_the_form_again_with_what_was_typed() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let before = p.users.list().get().users().len();
    let cases = [
        // Another user's username, in any case.
        (
            "MIA",
            "Dup",
            "member",
            StatusCode::CONFLICT,
            "Another user has that username",
        ),
        (
            "bad name",
            "Bad",
            "member",
            StatusCode::BAD_REQUEST,
            "a username is 1 to",
        ),
        (
            "",
            "Empty",
            "member",
            StatusCode::BAD_REQUEST,
            "a username is 1 to",
        ),
        (
            "ok",
            "",
            "member",
            StatusCode::BAD_REQUEST,
            "a display name is 1 to",
        ),
        (
            "ok",
            "Ok",
            "emperor",
            StatusCode::BAD_REQUEST,
            "Choose Member or Admin",
        ),
    ];
    for (username, display, role, status, why) in cases {
        let reply = p
            .submit(
                &owner,
                "/admin/invite-user",
                &[
                    ("username", username),
                    ("display_name", display),
                    ("role", role),
                ],
            )
            .await;
        assert_eq!(reply.status, status, "{username:?}: {}", reply.body);
        assert!(reply.body.contains(why), "{username:?}: {}", reply.body);
        assert!(
            reply
                .body
                .contains(&format!(r#"name="username" value="{username}""#)),
            "{}",
            reply.body
        );
        assert!(
            reply
                .body
                .contains(&format!(r#"name="display_name" value="{display}""#)),
            "{}",
            reply.body
        );
        assert!(!reply.body.contains("/invite/"), "{}", reply.body);
        assert!(!reply.body.contains("/recover/"), "{}", reply.body);
    }
    assert_eq!(
        p.users.list().get().users().len(),
        before,
        "nobody was created"
    );
}

#[tokio::test]
async fn an_admin_edits_a_users_details_and_a_refused_edit_changes_nothing() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let page = p.page(&owner, "/admin/users/mia").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("<h1>MIA</h1>"), "{}", page.body);
    // The form that changes the username doesn't say it can be changed.
    assert!(!page.body.contains("Can be changed later"), "{}", page.body);
    assert!(
        page.body.contains(r#"name="username" value="mia""#),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"href="/admin/users/mia/remove""#),
        "{}",
        page.body
    );
    // The time zone is chosen from a list of IANA names, or from the browser's own.
    for expected in [
        r#"name="timezone" value="" list="timezone-names""#,
        r#"<datalist id="timezone-names">"#,
        r#"<option value="America/Los_Angeles">"#,
        r#"<option value="UTC">"#,
        r#"data-timezone-field="timezone" hidden>Use this browser's time zone</button>"#,
        crate::http::assets::timezone_picker_script_path(),
    ] {
        assert!(page.body.contains(expected), "{expected}\n{}", page.body);
    }

    let saved = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", " mia.b "),
                ("display_name", "Mia <b>B</b>"),
                ("timezone", "Europe/London"),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(
        saved.location.as_deref(),
        Some("/admin/users/mia?notice=saved")
    );
    let mia = p.user("mia").unwrap();
    assert_eq!(
        (mia.username.as_str(), mia.display_name.as_str()),
        ("mia.b", "Mia <b>B</b>")
    );
    assert_eq!(
        mia.timezone.as_ref().and_then(|zone| zone.iana_name()),
        Some("Europe/London")
    );
    // Found by the new username, under the id it always had, and everything is escaped.
    let directory = p.users.list().get();
    assert_eq!(directory.by_username("MIA.B").unwrap().id, mia.id);
    assert!(directory.by_username("mia").is_none());
    let html = p.page(&owner, "/admin/users/mia?notice=saved").await.body;
    assert!(html.contains("Saved the details."), "{html}");
    assert!(
        html.contains(r#"name="timezone" value="Europe/London""#),
        "{html}"
    );
    assert!(!html.contains("<b>B</b>"), "{html}");

    // A refused edit shows the page again with why and what was typed, and writes nothing, not
    // even the fields that were fine.
    let cases = [
        (
            "ROOT",
            "Changed",
            "Asia/Tokyo",
            StatusCode::CONFLICT,
            "Another user has that username",
        ),
        (
            "a b",
            "Changed",
            "Asia/Tokyo",
            StatusCode::BAD_REQUEST,
            "a username is 1 to",
        ),
        (
            "mia.b",
            "",
            "Asia/Tokyo",
            StatusCode::BAD_REQUEST,
            "a display name is 1 to",
        ),
        (
            "mia.b",
            "Changed",
            "Mars/Olympus",
            StatusCode::BAD_REQUEST,
            "choose one from the list",
        ),
    ];
    for (username, display, zone, status, why) in cases {
        let reply = p
            .submit(
                &owner,
                "/admin/users/mia/details",
                &[
                    ("username", username),
                    ("display_name", display),
                    ("timezone", zone),
                ],
            )
            .await;
        assert_eq!(reply.status, status, "{username:?}: {}", reply.body);
        assert!(reply.body.contains(why), "{username:?}: {}", reply.body);
        assert!(
            reply
                .body
                .contains(&format!(r#"name="username" value="{username}""#)),
            "{}",
            reply.body
        );
        assert!(
            reply
                .body
                .contains(&format!(r#"name="timezone" value="{zone}""#)),
            "{}",
            reply.body
        );
        let now = p.user("mia").unwrap();
        assert_eq!(
            (now.username.as_str(), now.display_name.as_str()),
            ("mia.b", "Mia <b>B</b>"),
            "{username:?}"
        );
        assert_eq!(
            now.timezone.as_ref().and_then(|zone| zone.iana_name()),
            Some("Europe/London")
        );
    }
    // The user's own username can change case, an empty time zone clears it, and the old username
    // is free for another user.
    let recase = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "MIA.B"),
                ("display_name", "Mia"),
                ("timezone", ""),
            ],
        )
        .await;
    assert_eq!(recase.status, StatusCode::SEE_OTHER, "{}", recase.body);
    assert!(p.user("mia").unwrap().timezone.is_none());
    let take = p
        .submit(
            &owner,
            "/admin/users/root/details",
            &[
                ("username", "mia.b2"),
                ("display_name", "Root"),
                ("timezone", ""),
            ],
        )
        .await;
    assert_eq!(take.status, StatusCode::SEE_OTHER, "{}", take.body);
}

#[tokio::test]
async fn an_admin_sets_a_users_date_and_time_formats_like_the_time_zone() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let page = p.page(&owner, "/admin/users/mia").await;
    for expected in [
        r#"<select id="date-format" name="date_format">"#,
        r#"<option value="yyyy-mm-dd">2026-11-24</option>"#,
        r#"<option value="" selected>24 Nov 26 (default)</option>"#,
        r#"<select id="time-format" name="time_format">"#,
        r#"<option value="HH:mm">21:05</option>"#,
        r#"<option value="" selected>9:05 pm (default)</option>"#,
    ] {
        assert!(page.body.contains(expected), "{expected}\n{}", page.body);
    }

    let saved = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "mia"),
                ("display_name", "Mia"),
                ("timezone", ""),
                ("date_format", "mm/dd/yyyy"),
                ("time_format", "HH:mm"),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    let mia = p.user("mia").unwrap();
    assert_eq!(
        (mia.date_format, mia.time_format),
        (DateFormat::MonthFirst, TimeFormat::TwentyFourHour)
    );
    let html = p.page(&owner, "/admin/users/mia").await.body;
    assert!(
        html.contains(r#"<option value="mm/dd/yyyy" selected>11/24/2026</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="HH:mm" selected>21:05</option>"#),
        "{html}"
    );

    // A refused format shows the page with why and writes nothing, not even the fields that were
    // fine.
    let refused = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "mia"),
                ("display_name", "Changed"),
                ("timezone", "Asia/Tokyo"),
                ("date_format", "yy"),
                ("time_format", ""),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert!(
        refused.body.contains("unknown date format"),
        "{}",
        refused.body
    );
    let mia = p.user("mia").unwrap();
    assert_eq!(mia.display_name, "Mia");
    assert!(mia.timezone.is_none());
    assert_eq!(mia.date_format, DateFormat::MonthFirst);

    // An empty value is the default.
    let cleared = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "mia"),
                ("display_name", "Mia"),
                ("date_format", ""),
                ("time_format", ""),
            ],
        )
        .await;
    assert_eq!(cleared.status, StatusCode::SEE_OTHER, "{}", cleared.body);
    let mia = p.user("mia").unwrap();
    assert_eq!(
        (mia.date_format, mia.time_format),
        (DateFormat::default(), TimeFormat::default())
    );
}

#[tokio::test]
async fn an_admin_sets_a_users_language_and_locale() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let page = p.page(&owner, "/admin/users/mia").await;
    for expected in [
        r#"name="language" value="" list="language-tags""#,
        r#"name="locale" value="" list="locale-tags""#,
        r#"<datalist id="language-tags">"#,
        r#"<datalist id="locale-tags">"#,
        r#"<option value="fr">fr — French</option>"#,
        r#"<option value="pt-BR">pt-BR — Portuguese (Brazil)</option>"#,
        r#"data-language-field="language" hidden>Use this browser's language</button>"#,
        r#"data-language-field="locale" hidden>Use this browser's locale</button>"#,
        crate::http::assets::language_picker_script_path(),
    ] {
        assert!(page.body.contains(expected), "{expected}\n{}", page.body);
    }

    // Tags are stored in canonical case.
    let saved = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "mia"),
                ("display_name", "Mia"),
                ("language", " FR "),
                ("locale", "pt-br"),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    let mia = p.user("mia").unwrap();
    assert_eq!(
        (mia.language.as_deref(), mia.locale.as_deref()),
        (Some("fr"), Some("pt-BR"))
    );
    let html = p.page(&owner, "/admin/users/mia").await.body;
    assert!(html.contains(r#"name="language" value="fr""#), "{html}");
    assert!(html.contains(r#"name="locale" value="pt-BR""#), "{html}");

    // A tag that isn't well formed shows the page with why and what was typed, and writes nothing.
    let refused = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "mia"),
                ("display_name", "Changed"),
                ("language", "de"),
                ("locale", "en_US"),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert!(
        refused.body.contains("not a well-formed language tag"),
        "{}",
        refused.body
    );
    assert!(
        refused.body.contains(r#"name="locale" value="en_US""#),
        "{}",
        refused.body
    );
    let mia = p.user("mia").unwrap();
    assert_eq!(mia.display_name, "Mia");
    assert_eq!(mia.language.as_deref(), Some("fr"));

    // Empty is not set.
    let cleared = p
        .submit(
            &owner,
            "/admin/users/mia/details",
            &[
                ("username", "mia"),
                ("display_name", "Mia"),
                ("language", ""),
                ("locale", "  "),
            ],
        )
        .await;
    assert_eq!(cleared.status, StatusCode::SEE_OTHER, "{}", cleared.body);
    let mia = p.user("mia").unwrap();
    assert_eq!((mia.language, mia.locale), (None, None));
}

#[tokio::test]
async fn an_admin_promotes_and_demotes_and_the_last_active_admin_stays() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let root = session_of(&p.env, "root").await;
    let mia = session_of(&p.env, "mia").await;
    let set = async |token: &str, user: &str, role: &str| {
        p.submit(
            token,
            &format!("/admin/users/{user}/role"),
            &[("role", role)],
        )
        .await
    };

    // Promoting takes effect on the member's next request, and demoting on the admin's.
    assert_eq!(
        p.page(&mia, "/admin/users").await.status,
        StatusCode::FORBIDDEN
    );
    let promoted = set(&owner, "mia", "admin").await;
    assert_eq!(promoted.status, StatusCode::SEE_OTHER, "{}", promoted.body);
    assert_eq!(
        promoted.location.as_deref(),
        Some("/admin/users/mia?notice=role")
    );
    assert_eq!(role_of(&p, "mia"), UserRole::Admin);
    assert_eq!(p.page(&mia, "/admin/users").await.status, StatusCode::OK);
    assert_eq!(
        set(&owner, "root", "member").await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        p.page(&root, "/admin/users").await.status,
        StatusCode::FORBIDDEN
    );

    // A role that isn't one is refused with the page and nothing changes.
    let bad = set(&owner, "mia", "emperor").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.body);
    assert!(bad.body.contains("Choose Member or Admin"), "{}", bad.body);
    assert_eq!(role_of(&p, "mia"), UserRole::Admin);

    // The owner and mia are the admins: either can demote the other, and the last can't be.
    assert_eq!(
        set(&mia, "owner", "member").await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(role_of(&p, "owner"), UserRole::Member);
    let last = set(&mia, "mia", "member").await;
    assert_eq!(last.status, StatusCode::CONFLICT, "{}", last.body);
    assert!(last.body.contains("last active admin"), "{}", last.body);
    assert_eq!(role_of(&p, "mia"), UserRole::Admin);

    // An admin demoting themselves while another remains goes to the home page, and has lost the
    // admin pages.
    assert_eq!(
        set(&mia, "root", "admin").await.status,
        StatusCode::SEE_OTHER
    );
    let own = set(&mia, "mia", "member").await;
    assert_eq!(own.status, StatusCode::SEE_OTHER, "{}", own.body);
    assert_eq!(own.location.as_deref(), Some("/"));
    assert_eq!(
        p.page(&mia, "/admin/users").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(p.page(&root, "/admin/users").await.status, StatusCode::OK);
}

#[tokio::test]
async fn an_admin_sets_shows_and_clears_a_proxy_identity() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let set = async |user: &str, value: &str| {
        p.submit(
            &owner,
            &format!("/admin/users/{user}/proxy-identity"),
            &[("proxy_identity", value)],
        )
        .await
    };
    let identities = |name: &str| -> Vec<String> {
        p.user(name)
            .unwrap()
            .identities
            .iter()
            .map(|i| i.identity.as_str().to_owned())
            .collect()
    };
    // With no proxy identity the help text just ends.
    let html = p.page(&owner, "/admin/users/mia").await.body;
    assert!(html.contains("Leave empty to disable this.</p>"), "{html}");
    assert!(!html.contains("None"), "{html}");

    let saved = set("mia", " mia@corp.example ").await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    assert_eq!(
        saved.location.as_deref(),
        Some("/admin/users/mia?notice=proxy")
    );
    assert_eq!(identities("mia"), ["web:mia", "web:mia@corp.example"]);
    let html = p.page(&owner, "/admin/users/mia?notice=proxy").await.body;
    assert!(
        html.contains(r#"name="proxy_identity" value="mia@corp.example""#),
        "{html}"
    );
    assert!(
        html.contains("disable this. They have <code>web:mia@corp.example</code> now."),
        "{html}"
    );
    // The admin verified it: no link code was involved.
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    let proxy = stored
        .identities
        .iter()
        .find(|i| i.native_id == "mia@corp.example")
        .unwrap();
    assert_eq!(proxy.verification, doozers_store::Verification::Admin);

    // Another user's, the login identity, and one that isn't an identity are refused with the
    // value typed, and mia keeps hers.
    let cases = [
        (
            "mia@corp.example",
            "root",
            StatusCode::CONFLICT,
            "Another user has the identity",
        ),
        ("a b", "mia", StatusCode::BAD_REQUEST, "identity"),
        (
            "web:mia@corp.example",
            "mia",
            StatusCode::BAD_REQUEST,
            "Leave off web:",
        ),
        (
            "mia",
            "mia",
            StatusCode::BAD_REQUEST,
            "link sign-in acts as",
        ),
    ];
    for (value, user, status, why) in cases {
        let reply = set(user, value).await;
        assert_eq!(reply.status, status, "{value:?}: {}", reply.body);
        assert!(reply.body.contains(why), "{value:?}: {}", reply.body);
        assert!(
            reply
                .body
                .contains(&format!(r#"name="proxy_identity" value="{value}""#)),
            "{}",
            reply.body
        );
    }
    assert_eq!(identities("mia"), ["web:mia", "web:mia@corp.example"]);
    assert_eq!(identities("root"), ["web:root"]);

    // Saving it empty removes it.
    let cleared = set("mia", "").await;
    assert_eq!(cleared.status, StatusCode::SEE_OTHER, "{}", cleared.body);
    assert_eq!(
        cleared.location.as_deref(),
        Some("/admin/users/mia?notice=proxy-cleared")
    );
    assert_eq!(identities("mia"), ["web:mia"]);
}

#[tokio::test]
async fn a_recovery_link_from_the_users_page_signs_the_user_in_once() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let link = p
        .submit(&owner, "/admin/users/mia/recovery-link", &[])
        .await;
    assert_eq!(link.status, StatusCode::OK, "{}", link.body);
    assert!(
        link.body.contains("<h1>Recovery link</h1>"),
        "{}",
        link.body
    );
    assert!(link.body.contains("<code>mia</code>"), "{}", link.body);
    assert!(
        link.body.contains("Link will only be shown once."),
        "{}",
        link.body
    );
    assert!(link.body.contains("sign in again"), "{}", link.body);
    assert!(link.body.contains("/recover/"), "{}", link.body);
    assert!(!link.body.contains("/invite/"), "{}", link.body);
    assert!(
        link.body.contains(
            &p.env
                .channel
                .invite_url(&link_token(&link.body), InviteKind::Recovery)
        )
    );

    let token = p.spend(&link.body).await;
    let stored = p
        .env
        .store
        .web_session(&token, Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.user, UserId::new("mia").unwrap());
    assert_eq!(stored.method, doozers_store::SignInMethod::Recovery);
    let again = redeem(p.router(None), &link_token(&link.body), &[]).await;
    assert_eq!(again.status(), StatusCode::GONE);
}

#[tokio::test]
async fn a_disabled_user_gets_no_recovery_link() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let mia = UserId::new("mia").unwrap();
    p.users
        .set_state(&mia, doozers_store::UserState::Disabled, Timestamp::now())
        .await
        .unwrap();
    let refused = p
        .submit(&owner, "/admin/users/mia/recovery-link", &[])
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert!(refused.body.contains("is disabled"), "{}", refused.body);
    assert!(!refused.body.contains("/invite/"), "{}", refused.body);
    assert!(!refused.body.contains("/recover/"), "{}", refused.body);
    assert_eq!(p.env.store.user_data(&mia).await.unwrap().invites, 0);
    // The page offers none either.
    let page = p.page(&owner, "/admin/users/mia").await;
    assert!(page.body.contains("is disabled"), "{}", page.body);
    assert!(
        !page
            .body
            .contains(r#"action="/admin/users/mia/recovery-link""#),
        "{}",
        page.body
    );
}

/// A message from `sender` on WhatsApp.
fn whatsapp_message(sender: &str) -> doozers_types::InboundMessage {
    use doozers_types::{ConversationKind, ConversationRef};
    doozers_types::InboundMessage {
        conversation: ConversationRef {
            id: ConversationId::new(sender).unwrap(),
            kind: ConversationKind::Direct,
            title: None,
        },
        sender: NativeId::new(sender).unwrap(),
        sender_aliases: Vec::new(),
        sender_authenticated: true,
        sender_display_name: None,
        text: "hello".to_owned(),
        attachments: Vec::new(),
        message_id: None,
        reply_to: None,
        sent_at: None,
    }
}

#[tokio::test]
async fn disabling_ends_a_users_logins_and_streams_and_enabling_lets_them_sign_in_again() {
    use crate::commands::NoPendingApprovals;
    use crate::router::{ChannelSource, DropReason, Inbound, Router};
    use crate::routes::{Route, RouteList};
    use crate::sessions::AgentPolicy;
    use std::time::Duration;

    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let mia = session_of(&p.env, "mia").await;
    let other_browser = session_of(&p.env, "mia").await;
    let mia_id = UserId::new("mia").unwrap();
    let now = Timestamp::now();
    let live = async || {
        p.env
            .store
            .web_sessions_of(&mia_id, now)
            .await
            .unwrap()
            .len()
    };
    assert_eq!(live().await, 2);

    // A link made before, her chat stream, a channel identity, and a job of hers.
    let link = p
        .submit(&owner, "/admin/users/mia/recovery-link", &[])
        .await;
    assert_eq!(link.status, StatusCode::OK, "{}", link.body);
    let chat = "0123456789abcdef0123456789abcdef";
    let cookie = session(&mia);
    let stream = call(
        p.router(None),
        Method::GET,
        &format!("/chats/{chat}/events"),
        &[("cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(stream.status(), StatusCode::OK);
    let mut stream = stream.into_body().into_data_stream();
    p.users
        .add_identity(
            &mia_id,
            "whatsapp",
            "+15557654321",
            doozers_store::Verification::Link,
            now,
        )
        .await
        .unwrap();
    let job = p
        .env
        .store
        .job_create(
            AgentId::new("jeeves").unwrap(),
            mia_id.clone(),
            serde_json::json!({"at": "2099-01-01T00:00:00Z", "prompt": "x"}),
            now,
        )
        .await
        .unwrap();
    let router = Router::new(
        p.env.channel.users().clone(),
        RouteList::new(vec![Route {
            channel: None,
            kind: None,
            conversation: None,
            agent: AgentId::new("jeeves").unwrap(),
        }]),
        Arc::new(std::collections::HashMap::<AgentId, AgentPolicy>::new()),
    );
    let classify = || {
        let instance = InstanceName::new("whatsapp").unwrap();
        let source = ChannelSource {
            instance: &instance,
            component: "whatsapp",
            identity_namespace: "whatsapp",
        };
        router.classify(
            &source,
            &EventId::new("e1").unwrap(),
            &whatsapp_message("+15557654321"),
            &NoPendingApprovals,
        )
    };
    assert!(matches!(classify(), Inbound::Message(_)));

    // Disabling: every login of hers is gone, the streams end, her messages are dropped, and the
    // job is kept.
    let disabled = p.submit(&owner, "/admin/users/mia/disable", &[]).await;
    assert_eq!(disabled.status, StatusCode::SEE_OTHER, "{}", disabled.body);
    assert_eq!(
        disabled.location.as_deref(),
        Some("/admin/users/mia?notice=disabled")
    );
    assert_eq!(live().await, 0);
    for token in [&mia, &other_browser] {
        assert_eq!(
            p.page(token, "/admin/users").await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while stream.next().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "the stream ends");
    assert!(matches!(classify(), Inbound::Drop(DropReason::DisabledUser(user)) if user == mia_id));
    assert!(
        p.env
            .store
            .jobs(None, None)
            .await
            .unwrap()
            .iter()
            .any(|j| j.id == job.id)
    );
    let html = p
        .page(&owner, "/admin/users/mia?notice=disabled")
        .await
        .body;
    assert!(html.contains("Disabled the user."), "{html}");
    assert!(
        html.contains(r#"action="/admin/users/mia/enable""#),
        "{html}"
    );
    assert!(
        !html.contains(r#"action="/admin/users/mia/disable""#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="pill pill-warn">Disabled</span>"#),
        "{html}"
    );
    assert!(
        !html.contains(r#"action="/admin/users/mia/recovery-link""#),
        "{html}"
    );
    // The last sign-in stays what it was. The link made before is gone, and none can be made.
    assert!(!html.contains("<dd>Never</dd>"), "{html}");
    let gone = redeem(p.router(None), &link_token(&link.body), &[]).await;
    assert_eq!(gone.status(), StatusCode::GONE);
    let none = p
        .submit(&owner, "/admin/users/mia/recovery-link", &[])
        .await;
    assert_eq!(none.status, StatusCode::CONFLICT, "{}", none.body);
    assert!(none.body.contains("Enable them first"), "{}", none.body);

    // Enabling restores sign-in, routes her messages again, and brings no old login back. She
    // signs in again with a new link.
    let enabled = p.submit(&owner, "/admin/users/mia/enable", &[]).await;
    assert_eq!(enabled.status, StatusCode::SEE_OTHER, "{}", enabled.body);
    assert_eq!(
        enabled.location.as_deref(),
        Some("/admin/users/mia?notice=enabled")
    );
    assert!(matches!(classify(), Inbound::Message(_)));
    assert_eq!(
        p.page(&mia, "/admin/users").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(live().await, 0);
    let fresh = p
        .submit(&owner, "/admin/users/mia/recovery-link", &[])
        .await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", fresh.body);
    let back = p.spend(&fresh.body).await;
    assert_eq!(p.page(&back, "/setup").await.status, StatusCode::OK);
    assert_eq!(live().await, 1);
    let html = p.page(&owner, "/admin/users/mia?notice=enabled").await.body;
    assert!(html.contains("Enabled the user."), "{html}");
    assert!(
        html.contains(r#"action="/admin/users/mia/disable""#),
        "{html}"
    );
}

#[tokio::test]
async fn an_admin_cant_disable_themselves_or_the_last_active_admin() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let own = p.submit(&owner, "/admin/users/owner/disable", &[]).await;
    assert_eq!(own.status, StatusCode::CONFLICT, "{}", own.body);
    assert!(own.body.contains("disable yourself"), "{}", own.body);
    assert!(p.user("owner").unwrap().is_active());
    assert_eq!(p.page(&owner, "/admin/users").await.status, StatusCode::OK);

    // The store refuses the last active admin even when a request that carried a stale role asks:
    // root was an admin when the request began and isn't now.
    let demoted = p
        .submit(&owner, "/admin/users/root/role", &[("role", "member")])
        .await;
    assert_eq!(demoted.status, StatusCode::SEE_OTHER, "{}", demoted.body);
    let (status, body, _) = p
        .send(
            Some(stale_admin("root")),
            Method::POST,
            "/admin/users/owner/disable",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("last active admin"), "{body}");
    assert!(p.user("owner").unwrap().is_active());
    assert_eq!(p.page(&owner, "/admin/users").await.status, StatusCode::OK);

    // With a second active admin, either can be disabled by the other.
    p.submit(&owner, "/admin/users/root/role", &[("role", "admin")])
        .await;
    let root = session_of(&p.env, "root").await;
    let disabled = p.submit(&root, "/admin/users/owner/disable", &[]).await;
    assert_eq!(disabled.status, StatusCode::SEE_OTHER, "{}", disabled.body);
    assert!(!p.user("owner").unwrap().is_active());
    assert_eq!(
        p.page(&owner, "/admin/users").await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn the_users_page_leads_to_the_removal_that_forgets_them() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let page = p.page(&owner, "/admin/users/mia").await;
    assert!(
        page.body.contains(r#"href="/admin/users/mia/remove""#),
        "{}",
        page.body
    );
    let confirm = p.page(&owner, "/admin/users/mia/remove").await;
    assert_eq!(confirm.status, StatusCode::OK, "{}", confirm.body);
    let removed = p.submit(&owner, "/admin/users/mia/remove", &[]).await;
    assert_eq!(removed.status, StatusCode::SEE_OTHER, "{}", removed.body);
    assert_eq!(
        removed.location.as_deref(),
        Some("/admin/users?removed=mia")
    );
    assert!(p.user("mia").is_none());
    assert_eq!(
        p.page(&owner, "/admin/users/mia").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn enabling_deletes_the_logins_and_links_a_disable_left() {
    let p = Pages::new().await;
    let owner = session_of(&p.env, "owner").await;
    let mia = session_of(&p.env, "mia").await;
    let mia_id = UserId::new("mia").unwrap();
    let link = p
        .submit(&owner, "/admin/users/mia/recovery-link", &[])
        .await;
    assert_eq!(link.status, StatusCode::OK, "{}", link.body);
    // A disable that failed after the change: the user is disabled and nothing was deleted.
    p.users
        .set_state(
            &mia_id,
            doozers_store::UserState::Disabled,
            Timestamp::now(),
        )
        .await
        .unwrap();
    assert_eq!(
        p.env.store.user_data(&mia_id).await.unwrap().web_sessions,
        1
    );
    let enabled = p.submit(&owner, "/admin/users/mia/enable", &[]).await;
    assert_eq!(enabled.status, StatusCode::SEE_OTHER, "{}", enabled.body);
    // Neither the old login nor the old link works.
    assert_eq!(
        p.page(&mia, "/admin/users").await.status,
        StatusCode::UNAUTHORIZED
    );
    let gone = redeem(p.router(None), &link_token(&link.body), &[]).await;
    assert_eq!(gone.status(), StatusCode::GONE);
    let data = p.env.store.user_data(&mia_id).await.unwrap();
    assert_eq!((data.web_sessions, data.invites), (0, 0));

    // Enabling a user who is active signs nobody out.
    let again = session_of(&p.env, "mia").await;
    let enabled = p.submit(&owner, "/admin/users/mia/enable", &[]).await;
    assert_eq!(enabled.status, StatusCode::SEE_OTHER, "{}", enabled.body);
    assert_eq!(p.page(&again, "/setup").await.status, StatusCode::OK);
}

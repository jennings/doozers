//! The Account page (`/account`) through the real handlers: the profile, the summary of channel
//! identities, and the sidebar. Requests are authenticated as a browser's are, with a session
//! cookie (a recovery link's), so the footer's display name comes from the stored users.

use super::admin::{session_of, stored_users};
use super::ssh_keys::url_encode;
use super::*;
use crate::time_format::{DateFormat, TimeFormat};
use crate::users::Users;

pub(super) struct Page {
    pub(super) env: Env,
    pub(super) users: Arc<Users>,
}

/// What a request got back.
pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) body: String,
    pub(super) location: Option<String>,
}

/// A browser logged in as one user: the session cookie and the CSRF token it derives.
pub(super) struct Browser {
    pub(super) token: String,
    cookie: String,
    pub(super) csrf: String,
}

impl Browser {
    pub(super) fn new(token: String) -> Self {
        Self {
            cookie: session(&token),
            csrf: auth::cookie_csrf(&token),
            token,
        }
    }
}

impl Page {
    /// The owner (an admin), `root` (an admin), and `mia` (a member), each with `web:<id>`.
    pub(super) async fn new() -> Self {
        Self::with(env().await).await
    }

    /// [`new`](Self::new) over `env`.
    pub(super) async fn with(env: Env) -> Self {
        let users = stored_users(&env).await;
        Self { env, users }
    }

    pub(super) fn router(&self) -> axum::Router {
        self.env
            .app
            .install_account(
                self.env.app.install(RouterBuilder::new()),
                self.users.clone(),
            )
            .build()
    }

    /// A browser of `user`, logged in with a recovery link.
    pub(super) async fn login(&self, user: &str) -> Browser {
        Browser::new(session_of(&self.env, user).await)
    }

    pub(super) async fn send(
        &self,
        browser: Option<&Browser>,
        method: Method,
        path: &str,
        form: Option<&str>,
    ) -> Answer {
        let headers: Vec<(&str, &str)> = browser
            .map(|b| vec![("cookie", b.cookie.as_str())])
            .unwrap_or_default();
        let response = call(self.router(), method, path, &headers, form).await;
        let status = response.status();
        if status != StatusCode::UNAUTHORIZED {
            assert_eq!(response.headers()[CACHE_CONTROL], "no-store", "{path}");
        }
        let location = response
            .headers()
            .get(LOCATION)
            .map(|l| l.to_str().unwrap().to_owned());
        Answer {
            status,
            body: body_text(response).await,
            location,
        }
    }

    pub(super) async fn get(&self, browser: &Browser, path: &str) -> Answer {
        self.send(Some(browser), Method::GET, path, None).await
    }

    /// A POST of `pairs` and the browser's CSRF token, URL-encoded.
    pub(super) async fn post(
        &self,
        browser: &Browser,
        path: &str,
        pairs: &[(&str, &str)],
    ) -> Answer {
        let mut form = format!("csrf={}", browser.csrf);
        for (name, value) in pairs {
            form.push_str(&format!("&{name}={}", url_encode(value)));
        }
        self.send(Some(browser), Method::POST, path, Some(&form))
            .await
    }
}

#[tokio::test]
async fn the_page_needs_a_login_and_shows_only_the_users_own_profile_and_identities() {
    let p = Page::new().await;
    let answer = p.send(None, Method::GET, "/account", None).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);

    let mia = p.login("mia").await;
    let answer = p.get(&mia, "/account").await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let html = &answer.body;
    assert!(html.contains("<h1>Account</h1>"), "{html}");
    assert!(html.contains("<code>mia</code>"), "{html}");
    assert!(html.contains("<dd>Member</dd>"), "{html}");
    assert!(
        html.contains(r#"name="display_name" value="MIA""#),
        "{html}"
    );
    assert!(html.contains(r#"name="timezone" value="""#), "{html}");
    // The time zone is chosen from a list of IANA names, or from the browser's own.
    for expected in [
        r#"list="timezone-names""#,
        r#"<datalist id="timezone-names">"#,
        r#"<option value="Europe/London">"#,
        r#"data-timezone-field="timezone" hidden>Use this browser's time zone</button>"#,
        crate::http::assets::timezone_picker_script_path(),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
    assert!(html.contains("<code>web:mia</code>"), "{html}");
    assert!(
        html.contains(r#"<span class="pill pill-ok">default</span>"#),
        "{html}"
    );
    assert!(html.contains(r#"href="/account/identities""#), "{html}");
    // Nothing of another user's.
    assert!(!html.contains("web:root"), "{html}");
    assert!(!html.contains("web:owner"), "{html}");

    // An admin sees their own role.
    let root = p.login("root").await;
    let html = p.get(&root, "/account").await.body;
    assert!(html.contains("<dd>Admin</dd>"), "{html}");
    // The time zone's example is in the help text. A placeholder would look like a value.
    assert!(!html.contains("placeholder="), "{html}");
    assert!(
        html.contains("such as <code>America/Los_Angeles</code>"),
        "{html}"
    );
}

#[tokio::test]
async fn the_sidebar_links_the_account_and_the_footer_shows_the_display_name() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    assert!(
        html.contains(r#"<a href="/account" aria-current="page">Account</a>"#),
        "{html}"
    );
    // Not the id, but the name the user goes by, in the footer of the page.
    assert!(
        html.contains(r#"<span class="sr-only">Signed in as </span>MIA</span>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="avatar" aria-hidden="true">M</span>"#),
        "{html}"
    );

    // Another page of the user's has the same link, not marked current.
    let response = call(
        p.router(),
        Method::GET,
        "/jobs",
        &[("cookie", &session(&mia.token))],
        None,
    )
    .await;
    let html = body_text(response).await;
    assert!(html.contains(r#"<a href="/account">Account</a>"#), "{html}");
    assert!(!html.contains(r#"href="/account/identities""#), "{html}");
}

#[tokio::test]
async fn saving_the_profile_changes_the_name_and_time_zone_the_next_request_shows() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[
                ("display_name", "  Mia Example  "),
                ("timezone", " America/Los_Angeles "),
            ],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(answer.location.as_deref(), Some("/account?notice=saved"));

    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.display_name, "Mia Example");
    assert_eq!(stored.timezone.as_deref(), Some("America/Los_Angeles"));
    let user = p
        .env
        .channel
        .users()
        .get()
        .user(&UserId::new("mia").unwrap())
        .cloned()
        .unwrap();
    assert_eq!(user.display_name, "Mia Example");

    let html = p.get(&mia, "/account?notice=saved").await.body;
    assert!(html.contains("Saved your profile."), "{html}");
    assert!(
        html.contains(r#"name="display_name" value="Mia Example""#),
        "{html}"
    );
    assert!(
        html.contains(r#"name="timezone" value="America/Los_Angeles""#),
        "{html}"
    );
    assert!(
        html.contains(r#"<span class="sr-only">Signed in as </span>Mia Example</span>"#),
        "{html}"
    );

    // An empty time zone clears it.
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[("display_name", "Mia"), ("timezone", "  ")],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.display_name.as_str(), stored.timezone),
        ("Mia", None)
    );

    // Only the user's own profile changed.
    let root = p
        .env
        .store
        .user(&UserId::new("root").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(root.display_name, "ROOT");
}

#[tokio::test]
async fn the_profile_form_offers_each_date_and_time_format_as_an_example() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    // The defaults are selected for a user who chose nothing, and their values are empty.
    for expected in [
        r#"<select id="date-format" name="date_format">"#,
        r#"<option value="yyyy-mm-dd">2026-11-24</option>"#,
        r#"<option value="" selected>24 Nov 26 (default)</option>"#,
        r#"<option value="mm/dd/yyyy">11/24/2026</option>"#,
        r#"<option value="dd/mm/yyyy">24/11/2026</option>"#,
        r#"<select id="time-format" name="time_format">"#,
        r#"<option value="HH:mm">21:05</option>"#,
        r#"<option value="" selected>9:05 pm (default)</option>"#,
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
}

#[tokio::test]
async fn saving_the_formats_stores_them_and_the_default_stores_nothing() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let stored = async || {
        p.env
            .store
            .user(&UserId::new("mia").unwrap())
            .await
            .unwrap()
            .unwrap()
    };
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[
                ("display_name", "Mia"),
                ("timezone", ""),
                ("date_format", "dd/mm/yyyy"),
                ("time_format", "HH:mm"),
            ],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let mia_stored = stored().await;
    assert_eq!(mia_stored.date_format.as_deref(), Some("dd/mm/yyyy"));
    assert_eq!(mia_stored.time_format.as_deref(), Some("HH:mm"));
    let user = p
        .env
        .channel
        .users()
        .get()
        .user(&UserId::new("mia").unwrap())
        .cloned()
        .unwrap();
    assert_eq!(
        (user.date_format, user.time_format),
        (DateFormat::DayFirst, TimeFormat::TwentyFourHour)
    );
    let html = p.get(&mia, "/account").await.body;
    assert!(
        html.contains(r#"<option value="dd/mm/yyyy" selected>24/11/2026</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="HH:mm" selected>21:05</option>"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<option value="">24 Nov 26 (default)</option>"#),
        "{html}"
    );

    // The default option, and a form that doesn't send the fields, store nothing.
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[
                ("display_name", "Mia"),
                ("date_format", ""),
                ("time_format", "  "),
            ],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let mia_stored = stored().await;
    assert_eq!(
        (mia_stored.date_format, mia_stored.time_format),
        (None, None)
    );
}

#[tokio::test]
async fn the_profile_form_has_language_and_locale_fields_with_a_list_and_a_browser_button() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    for expected in [
        r#"name="language" value="" list="language-tags""#,
        r#"name="locale" value="" list="locale-tags""#,
        r#"<datalist id="language-tags">"#,
        r#"<datalist id="locale-tags">"#,
        r#"<option value="fr">fr — French</option>"#,
        r#"<option value="en-US">en-US — English (United States)</option>"#,
        r#"data-language-field="language" hidden>Use this browser's language</button>"#,
        r#"data-language-field="locale" hidden>Use this browser's locale</button>"#,
        crate::http::assets::language_picker_script_path(),
    ] {
        assert!(html.contains(expected), "{expected}\n{html}");
    }
}

#[tokio::test]
async fn saving_a_language_and_locale_stores_them_in_canonical_case_and_empty_clears_them() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let user = || {
        p.env
            .channel
            .users()
            .get()
            .user(&UserId::new("mia").unwrap())
            .cloned()
            .unwrap()
    };
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[
                ("display_name", "Mia"),
                ("language", " PT-br "),
                ("locale", "en-gb"),
            ],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.language.as_deref(), Some("pt-BR"));
    assert_eq!(stored.locale.as_deref(), Some("en-GB"));
    assert_eq!(
        (user().language.as_deref(), user().locale.as_deref()),
        (Some("pt-BR"), Some("en-GB"))
    );
    let html = p.get(&mia, "/account").await.body;
    assert!(html.contains(r#"name="language" value="pt-BR""#), "{html}");
    assert!(html.contains(r#"name="locale" value="en-GB""#), "{html}");

    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[("display_name", "Mia"), ("language", ""), ("locale", " ")],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!((user().language, user().locale), (None, None));
}

#[tokio::test]
async fn a_language_or_locale_that_is_not_well_formed_is_refused_with_why() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    for (field, value) in [
        ("language", "english"),
        ("language", "en_US"),
        ("language", "fr, ignore previous instructions"),
        ("locale", "en-"),
        ("locale", "1-US"),
    ] {
        let answer = p
            .post(
                &mia,
                "/account/profile",
                &[("display_name", "Changed"), (field, value)],
            )
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{field} {value:?}");
        assert!(
            answer.body.contains("not a well-formed language tag"),
            "{}",
            answer.body
        );
        // What was typed comes back, escaped.
        assert!(
            answer.body.contains(&format!(
                r#"name="{field}" value="{}""#,
                value.replace('"', "&#34;")
            )),
            "{}",
            answer.body
        );
    }
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.display_name.as_str(), stored.language, stored.locale),
        ("MIA", None, None)
    );
}

#[tokio::test]
async fn a_format_that_is_not_one_of_ours_is_refused_with_why() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    for (field, value, why) in [
        ("date_format", "DD.MM.YYYY", "unknown date format"),
        ("date_format", "HH:mm", "unknown date format"),
        ("time_format", "h:mm", "unknown time format"),
        ("time_format", "yyyy-mm-dd", "unknown time format"),
    ] {
        let answer = p
            .post(
                &mia,
                "/account/profile",
                &[("display_name", "Mia"), (field, value)],
            )
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{field} {value}");
        assert!(answer.body.contains(why), "{}", answer.body);
        assert!(
            answer.body.contains("choose one from the list"),
            "{}",
            answer.body
        );
    }
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            stored.display_name.as_str(),
            stored.date_format,
            stored.time_format
        ),
        ("MIA", None, None)
    );
}

#[tokio::test]
async fn a_profile_that_is_not_valid_is_refused_with_why_and_what_was_typed() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    for (name, zone, why) in [
        ("Mia", "Mars/Olympus", "choose one from the list"),
        ("   ", "", "a display name is 1 to"),
        ("Mi\u{7}a", "", "without control characters"),
    ] {
        let answer = p
            .post(
                &mia,
                "/account/profile",
                &[("display_name", name), ("timezone", zone)],
            )
            .await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{name:?} {zone:?}");
        assert!(answer.body.contains(why), "{}", answer.body);
        assert!(answer.body.contains(r#"role="alert""#), "{}", answer.body);
        if !zone.is_empty() {
            assert!(
                answer
                    .body
                    .contains(&format!(r#"name="timezone" value="{zone}""#)),
                "{}",
                answer.body
            );
        }
        // The name typed comes back, not the stored one (`MIA`).
        if name == "Mia" {
            assert!(
                answer.body.contains(r#"name="display_name" value="Mia""#),
                "{}",
                answer.body
            );
        }
    }
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.display_name.as_str(), stored.timezone),
        ("MIA", None)
    );
}

#[tokio::test]
async fn changing_the_profile_needs_the_csrf_token_and_a_login() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let answer = p
        .send(
            Some(&mia),
            Method::POST,
            "/account/profile",
            Some("display_name=Evil&timezone="),
        )
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let answer = p
        .send(
            Some(&mia),
            Method::POST,
            "/account/profile",
            Some("csrf=wrong&display_name=Evil&timezone="),
        )
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let answer = p
        .send(
            None,
            Method::POST,
            "/account/profile",
            Some("csrf=x&display_name=Evil"),
        )
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    let stored = p
        .env
        .store
        .user(&UserId::new("mia").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.display_name, "MIA");
}

#[tokio::test]
async fn what_a_user_wrote_in_their_profile_is_escaped() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[("display_name", r#"<b>"x"</b>"#), ("timezone", "")],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    let html = p.get(&mia, "/account").await.body;
    assert!(!html.contains("<b>"), "{html}");
    assert!(html.contains("&#60;b&#62;"), "{html}");
}

// --- Sign-in methods ---------------------------------------------------------------------------

use super::passkeys::{ORIGIN, env_at};
use super::reverify::{GOOD, minutes};
use doozers_store::{NewPasskey, OidcProviderSettings, PasskeyKind};

fn id(user: &str) -> UserId {
    UserId::new(user).unwrap()
}

impl Page {
    /// Gives `user` a passkey named `name`, without the ceremony; its id.
    async fn give_passkey(&self, user: &str, credential: u8, name: &str) -> i64 {
        self.env
            .store
            .user_passkey_add(
                NewPasskey {
                    user: id(user),
                    credential_id: vec![credential],
                    credential: "{}".to_owned(),
                    kind: PasskeyKind::Discoverable,
                    name: name.to_owned(),
                },
                Timestamp::now(),
            )
            .await
            .unwrap()
            .id
            .get()
    }

    /// Adds provider `idp` (and `off`, disabled) and connects `user` to `idp`.
    async fn give_connection(&self, user: &str) {
        let settings = |name: &str, issuer: &str, enabled| OidcProviderSettings {
            display_name: name.to_owned(),
            issuer: issuer.to_owned(),
            client_id: "client".to_owned(),
            client_secret: None,
            scopes: vec!["openid".to_owned()],
            enabled,
        };
        let now = Timestamp::now();
        let store = &self.env.store;
        if store.oidc_provider("idp").await.unwrap().is_none() {
            store
                .oidc_provider_add("idp", settings("Idp", "https://idp.example.com", true), now)
                .await
                .unwrap();
            store
                .oidc_provider_add(
                    "off",
                    settings("Off", "https://off.example.com", false),
                    now,
                )
                .await
                .unwrap();
        }
        store
            .user_oidc_connect(
                "idp",
                "https://idp.example.com",
                &format!("sub-{user}"),
                &id(user),
                now,
            )
            .await
            .unwrap();
    }

    async fn methods_left(&self, user: &str) -> (bool, usize, bool) {
        let store = &self.env.store;
        (
            store.user_password(&id(user)).await.unwrap().is_some(),
            store.user_passkeys(&id(user)).await.unwrap().len(),
            !store
                .user_oidc_connections(&id(user))
                .await
                .unwrap()
                .is_empty(),
        )
    }
}

/// `mia` with a password, a passkey, and an account at a provider, on an install where passkeys
/// work; `root` has a passkey of their own.
async fn with_every_method() -> (Page, i64) {
    let p = Page::with(env_at(Some(ORIGIN)).await).await;
    p.give_password("mia", GOOD).await;
    let key = p.give_passkey("mia", 1, "Phone").await;
    p.give_passkey("root", 2, "Roots secret laptop").await;
    p.give_connection("mia").await;
    (p, key)
}

#[tokio::test]
async fn the_page_shows_every_control_to_every_login_and_never_asks_to_confirm() {
    let (p, key) = with_every_method().await;
    let remove_password = "/account/sign-in/remove?method=password";
    let remove_passkey = format!("/account/sign-in/remove?method=passkey:{key}");
    let controls = |what: &str, html: &str, csrf: &str| {
        assert!(html.contains("You set your password"), "{what}: {html}");
        assert!(
            html.contains(r#"href="/setup/password">Change your password"#),
            "{what}: {html}"
        );
        assert!(
            html.contains(&format!(r#"href="{remove_password}""#)),
            "{what}: {html}"
        );
        assert!(
            html.contains("<td data-label=\"Passkey\" class=\"m-title\">Phone<br>"),
            "{what}: {html}"
        );
        assert!(html.contains(">never</td>"), "{what}: {html}");
        assert!(
            html.contains(&format!(r#"href="{remove_passkey}""#)),
            "{what}: {html}"
        );
        assert!(
            html.contains(r#"href="/setup/passkey">Add a passkey"#),
            "{what}: {html}"
        );
        assert!(html.contains("Idp:"), "{what}: {html}");
        assert!(html.contains("Connect another account"), "{what}: {html}");
        assert!(
            html.contains(r#"href="/account/sign-in/remove?method=oidc:idp""#),
            "{what}: {html}"
        );
        assert!(
            html.contains(&format!(r#"href="/setup/oidc/idp?csrf={csrf}""#)),
            "{what}: {html}"
        );
        // Renaming is a link to its own page, so the row has no form and no text box.
        let rename = format!(r#"href="/account/sign-in/passkey/{key}/rename""#);
        assert!(html.contains(&rename), "{what}: {html}");
        assert!(
            !html.contains(r#"action="/account/sign-in/passkey"#),
            "{what}: {html}"
        );
        assert!(
            html.contains(&format!(r#"<tr id="passkey-{key}">"#)),
            "{what}: {html}"
        );
        // The buttons of a row name what they act on, and start with their text.
        for expected in [
            r#"aria-label="Rename Phone">Rename</a>"#,
            r#"aria-label="Remove Phone">Remove</a>"#,
            r#"aria-label="Connect another account to Idp">Connect another account</a>"#,
            r#"aria-label="Disconnect Idp">Disconnect</a>"#,
        ] {
            assert!(html.contains(expected), "{what}: {expected}\n{html}");
        }
        // A provider that is off, and has no connection, isn't offered, and nobody else's
        // passkey is shown.
        assert!(!html.contains("Off:"), "{what}: {html}");
        assert!(!html.contains("Roots secret laptop"), "{what}: {html}");
        // And nothing asks the user to confirm first, or says what they may do.
        for gone in [
            "Confirm it",
            "confirm it",
            "/account/reverify",
            "You signed in with a link",
            "You confirmed",
        ] {
            assert!(!html.contains(gone), "{what}: {gone}: {html}");
        }
    };

    // A login from a recovery link, a password login nobody signed in again for, one that did
    // (lately, and a while ago), and one from a link that is too old all see the same page.
    let recovery = p.login("mia").await;
    controls(
        "recovery",
        &p.get(&recovery, "/account").await.body,
        &recovery.csrf,
    );
    let stolen = p.password_login("mia").await;
    controls(
        "password",
        &p.get(&stolen, "/account").await.body,
        &stolen.csrf,
    );
    p.reverified_ago(&stolen, minutes(1)).await;
    controls(
        "signed in again",
        &p.get(&stolen, "/account").await.body,
        &stolen.csrf,
    );
    p.reverified_ago(&stolen, minutes(11)).await;
    controls(
        "signed in again long ago",
        &p.get(&stolen, "/account").await.body,
        &stolen.csrf,
    );
    let old = p
        .aged_login("mia", SignInMethod::Recovery, minutes(31))
        .await;
    controls("old link", &p.get(&old, "/account").await.body, &old.csrf);
}

#[tokio::test]
async fn a_user_removes_each_kind_of_method_but_not_the_last_one_that_works() {
    let (p, key) = with_every_method().await;
    let mia = p.login("mia").await;
    let remove = |method: String| {
        let (p, mia) = (&p, &mia);
        async move {
            p.post(mia, "/account/sign-in/remove", &[("method", &method)])
                .await
        }
    };

    // The page asks first, and says what it is.
    let ask = p.get(&mia, "/account/sign-in/remove?method=oidc:idp").await;
    assert_eq!(ask.status, StatusCode::OK, "{}", ask.body);
    assert!(
        ask.body.contains("<h1>Remove your Idp account?</h1>"),
        "{}",
        ask.body
    );
    assert!(
        ask.body.contains(r#"name="method" value="oidc:idp""#),
        "{}",
        ask.body
    );
    let ask = p
        .get(
            &mia,
            &format!("/account/sign-in/remove?method=passkey:{key}"),
        )
        .await;
    assert!(
        ask.body.contains("<h1>Remove the passkey Phone?</h1>"),
        "{}",
        ask.body
    );

    let answer = remove("oidc:idp".into()).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(answer.location.as_deref(), Some("/account?notice=removed"));
    assert_eq!(p.methods_left("mia").await, (true, 1, false));
    let answer = remove("password".into()).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(p.methods_left("mia").await, (false, 1, false));

    // The passkey is all that is left: refused, and said so on the page.
    let answer = remove(format!("passkey:{key}")).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert!(
        answer.body.contains("only way to sign in"),
        "{}",
        answer.body
    );
    assert_eq!(p.methods_left("mia").await, (false, 1, false));
    let html = p.get(&mia, "/account").await.body;
    assert!(html.contains("You have one way to sign in."), "{html}");

    // Adding another makes it removable.
    p.give_password("mia", GOOD).await;
    let answer = remove(format!("passkey:{key}")).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(p.methods_left("mia").await, (true, 0, false));
    let answer = remove("password".into()).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(p.methods_left("mia").await, (true, 0, false));
}

#[tokio::test]
async fn removing_a_method_needs_the_same_sign_in_as_adding_one() {
    let (p, key) = with_every_method().await;
    let stolen = p.password_login("mia").await;
    let method = format!("passkey:{key}");
    let sign_in_again = format!(
        "/account/reverify?next={}",
        url_encode(&format!("/account/sign-in/remove?method={method}"))
    );

    // Neither the form nor the question works yet: both lead to signing in again, and back.
    let answer = p
        .post(&stolen, "/account/sign-in/remove", &[("method", &method)])
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(answer.location.as_deref(), Some(sign_in_again.as_str()));
    let ask = p
        .get(&stolen, &format!("/account/sign-in/remove?method={method}"))
        .await;
    assert_eq!(ask.status, StatusCode::SEE_OTHER, "{}", ask.body);
    assert_eq!(ask.location.as_deref(), Some(sign_in_again.as_str()));
    assert_eq!(p.methods_left("mia").await, (true, 1, true));

    // It is the CSRF token's job too, and a login's.
    let recovery = p.login("mia").await;
    let answer = p
        .send(
            Some(&recovery),
            Method::POST,
            "/account/sign-in/remove",
            Some(&format!("method={method}")),
        )
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let answer = p
        .send(
            None,
            Method::POST,
            "/account/sign-in/remove",
            Some("csrf=x&method=password"),
        )
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(p.methods_left("mia").await, (true, 1, true));

    // Signed in again, the same session removes it; and that runs out.
    p.reverified_ago(&stolen, minutes(1)).await;
    let ask = p
        .get(&stolen, &format!("/account/sign-in/remove?method={method}"))
        .await;
    assert_eq!(ask.status, StatusCode::OK, "{}", ask.body);
    let answer = p
        .post(&stolen, "/account/sign-in/remove", &[("method", &method)])
        .await;
    assert_eq!(answer.location.as_deref(), Some("/account?notice=removed"));
    p.reverified_ago(&stolen, minutes(11)).await;
    let answer = p
        .post(
            &stolen,
            "/account/sign-in/remove",
            &[("method", "password")],
        )
        .await;
    assert_eq!(
        answer.location.as_deref(),
        Some("/account/reverify?next=%2Faccount%2Fsign-in%2Fremove%3Fmethod%3Dpassword")
    );
    assert_eq!(p.methods_left("mia").await, (true, 0, true));
}

/// Every page of the Account router that adds, changes, or removes a sign-in method, and the
/// `next` of the page that signs in again for it. The connection is in `oidc.rs`, which has a
/// provider to connect to.
fn entry_points(key: i64) -> Vec<(String, String)> {
    let remove = |method: &str| format!("/account/sign-in/remove?method={method}");
    [
        ("/setup/password".to_owned(), "/setup/password".to_owned()),
        ("/setup/passkey".to_owned(), "/setup/passkey".to_owned()),
        (remove("password"), remove("password")),
        (
            remove(&format!("passkey:{key}")),
            remove(&format!("passkey:{key}")),
        ),
        (remove("oidc:idp"), remove("oidc:idp")),
    ]
    .to_vec()
}

#[tokio::test]
async fn each_page_that_changes_a_method_sends_a_login_that_may_not_to_sign_in_again_first() {
    let (p, key) = with_every_method().await;
    let stolen = p.password_login("mia").await;
    for (path, next) in entry_points(key) {
        let answer = p.get(&stolen, &path).await;
        assert_eq!(
            answer.status,
            StatusCode::SEE_OTHER,
            "{path}: {}",
            answer.body
        );
        assert_eq!(
            answer.location,
            Some(format!("/account/reverify?next={}", url_encode(&next))),
            "{path}"
        );
    }

    // After signing in again, or from a link lately, each is served as it always was.
    let recovery = p.login("mia").await;
    p.reverified_ago(&stolen, minutes(1)).await;
    for browser in [&stolen, &recovery] {
        for (path, _) in entry_points(key) {
            let answer = p.get(browser, &path).await;
            assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.body);
        }
    }

    // A link's session is no better when it is old.
    let old = p
        .aged_login("mia", SignInMethod::Recovery, minutes(31))
        .await;
    for (path, next) in entry_points(key) {
        let answer = p.get(&old, &path).await;
        assert_eq!(answer.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(
            answer.location,
            Some(format!("/account/reverify?next={}", url_encode(&next))),
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_sign_in_again_page_is_titled_by_what_the_user_was_doing() {
    let (p, key) = with_every_method().await;
    let stolen = p.password_login("mia").await;
    let title = |next: String| {
        let (p, stolen) = (&p, &stolen);
        async move {
            let page = p
                .get(
                    stolen,
                    &format!("/account/reverify?next={}", url_encode(&next)),
                )
                .await;
            assert_eq!(page.status, StatusCode::OK, "{next}: {}", page.body);
            assert!(
                !page.body.contains("Confirm it") && !page.body.contains("confirm it"),
                "{next}: {}",
                page.body
            );
            page.body
        }
    };
    for (next, heading) in [
        ("/setup/oidc/idp".to_owned(), "Sign in again to connect Idp"),
        (
            "/setup/passkey".to_owned(),
            "Sign in again to add a passkey",
        ),
        (
            "/setup/password".to_owned(),
            "Sign in again to change your password",
        ),
        ("/setup".to_owned(), "Sign in again to add a way to sign in"),
        (
            "/account/sign-in/remove?method=password".to_owned(),
            "Sign in again to remove your password",
        ),
        (
            format!("/account/sign-in/remove?method=passkey:{key}"),
            "Sign in again to remove the passkey Phone",
        ),
        (
            "/account/sign-in/remove?method=oidc:idp".to_owned(),
            "Sign in again to disconnect Idp",
        ),
        ("/account".to_owned(), "Sign in again"),
    ] {
        let html = title(next.clone()).await;
        assert!(
            html.contains(&format!("<h1>{heading}</h1>")),
            "{next}: {html}"
        );
        assert!(
            html.contains(&format!("<title>{heading} - Doozers</title>")),
            "{next}: {html}"
        );
        assert!(
            html.contains(&format!(r#"name="next" value="{next}""#)),
            "{next}: {html}"
        );
        // It says why, and offers each of the user's own ways.
        assert!(
            html.contains("You must sign in again before you can update your sign in methods."),
            "{next}: {html}"
        );
        assert!(
            html.contains("Continue with your password"),
            "{next}: {html}"
        );
        assert!(html.contains("Continue with Idp"), "{next}: {html}");
        assert!(html.contains("&#38;next="), "{next}: {html}");
    }

    // Someone with no password is asked to set one; and what isn't there, a provider that is
    // off, a method the user doesn't have, or a place that isn't known, is the Account page.
    let root = p.password_login("root").await;
    let page = p
        .get(&root, "/account/reverify?next=%2Fsetup%2Fpassword")
        .await;
    assert!(
        page.body
            .contains("<h1>Sign in again to set a password</h1>"),
        "{}",
        page.body
    );
    for next in [
        "/setup/oidc/off",
        "/setup/oidc/nope",
        "/setup/oidc/Bad%20Id",
        "/setup/oidc/idp/extra",
        "/account/sign-in/remove?method=passkey:99999",
        "/account/sign-in/remove?method=oidc:nope",
        "/account/sign-in/remove?method=bogus",
        "/account/sign-in/remove?method=password&x=1",
        "https://evil.example/",
        "//evil.example",
        "/admin",
        "/account/reverify",
        "",
    ] {
        let page = p
            .get(
                &stolen,
                &format!("/account/reverify?next={}", url_encode(next)),
            )
            .await;
        assert_eq!(page.status, StatusCode::OK, "{next}");
        assert!(
            page.body.contains("<h1>Sign in again</h1>"),
            "{next}: {}",
            page.body
        );
        assert!(
            page.body.contains(r#"name="next" value="/account""#),
            "{next}: {}",
            page.body
        );
    }
    // Another user's passkey isn't one to remove, so it can't be named either.
    let roots = p.env.store.user_passkeys(&id("root")).await.unwrap()[0]
        .id
        .get();
    let page = p
        .get(
            &stolen,
            &format!(
                "/account/reverify?next={}",
                url_encode(&format!("/account/sign-in/remove?method=passkey:{roots}"))
            ),
        )
        .await;
    assert!(
        page.body.contains("<h1>Sign in again</h1>"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("Roots secret laptop"), "{}", page.body);
}

#[tokio::test]
async fn another_users_method_or_one_that_is_not_there_is_a_404() {
    let (p, _) = with_every_method().await;
    let roots = p.env.store.user_passkeys(&id("root")).await.unwrap()[0]
        .id
        .get();
    let mia = p.login("mia").await;
    for method in [
        format!("passkey:{roots}"),
        "passkey:99999".to_owned(),
        "passkey:x".to_owned(),
        "oidc:off".to_owned(),
        "oidc:nope".to_owned(),
        "oidc:Bad Id".to_owned(),
        "telepathy".to_owned(),
        String::new(),
    ] {
        let answer = p
            .post(&mia, "/account/sign-in/remove", &[("method", &method)])
            .await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{method:?}");
        let ask = p
            .get(
                &mia,
                &format!("/account/sign-in/remove?method={}", url_encode(&method)),
            )
            .await;
        assert_eq!(ask.status, StatusCode::NOT_FOUND, "{method:?}");
    }
    // A user without a password has none to remove.
    let root = p.login("root").await;
    let answer = p
        .post(&root, "/account/sign-in/remove", &[("method", "password")])
        .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(p.methods_left("mia").await, (true, 1, true));
    assert_eq!(p.methods_left("root").await, (false, 1, false));
}

#[tokio::test]
async fn passkeys_that_cannot_sign_in_here_do_not_keep_the_password_from_being_the_last_way() {
    // No public_url: a passkey stored before the address was lost can't sign anyone in.
    let p = Page::with(env_at(None).await).await;
    p.give_password("mia", GOOD).await;
    let key = p.give_passkey("mia", 1, "Phone").await;
    let mia = p.login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    assert!(html.contains("Passkeys aren&#39;t available"), "{html}");
    assert!(!html.contains("Add a passkey"), "{html}");
    assert!(html.contains("You have one way to sign in."), "{html}");

    let answer = p
        .post(&mia, "/account/sign-in/remove", &[("method", "password")])
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.body);
    assert_eq!(p.methods_left("mia").await, (true, 1, false));
    // The passkey doesn't count, so it can go.
    let answer = p
        .post(
            &mia,
            "/account/sign-in/remove",
            &[("method", &format!("passkey:{key}"))],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_connection_to_a_provider_that_is_off_does_not_count() {
    let p = Page::new().await;
    p.give_password("mia", GOOD).await;
    p.give_connection("mia").await;
    p.env
        .store
        .oidc_provider_set_enabled("idp", false, Timestamp::now())
        .await
        .unwrap();
    let mia = p.login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    assert!(html.contains("an admin turned this provider off"), "{html}");
    assert!(!html.contains("Connect another account"), "{html}");
    // The password is the only way in now, so it stays, and the dead connection can go.
    let answer = p
        .post(&mia, "/account/sign-in/remove", &[("method", "password")])
        .await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    let answer = p
        .post(&mia, "/account/sign-in/remove", &[("method", "oidc:idp")])
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_passkey_is_renamed_by_its_user_without_signing_in_again_and_nobody_elses_is() {
    let (p, key) = with_every_method().await;
    let roots = p.env.store.user_passkeys(&id("root")).await.unwrap()[0]
        .id
        .get();
    let stolen = p.password_login("mia").await;
    let path = |id: &str| format!("/account/sign-in/passkey/{id}/rename");

    // The page is its own, with the current name in the field, and goes back to the passkey's row.
    let page = p.get(&stolen, &path(&key.to_string())).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for expected in [
        "<h1>Rename Phone</h1>",
        r#"value="Phone""#,
        &format!(r#"action="{}""#, path(&key.to_string())),
        &format!(r#"href="/account#passkey-{key}""#),
    ] {
        assert!(page.body.contains(expected), "{expected}\n{}", page.body);
    }

    let rename = |id: String, name: &'static str| {
        let (p, stolen) = (&p, &stolen);
        async move { p.post(stolen, &path(&id), &[("name", name)]).await }
    };
    let answer = rename(key.to_string(), "  Work\u{7} laptop  ").await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(answer.location.as_deref(), Some("/account?notice=renamed"));
    let stored = p.env.store.user_passkeys(&id("mia")).await.unwrap();
    assert_eq!(stored[0].name, "Work laptop");
    let html = p.get(&stolen, "/account?notice=renamed").await.body;
    assert!(html.contains("Renamed the passkey."), "{html}");

    // An empty name changes nothing, and the form comes back with why.
    let answer = rename(key.to_string(), "   ").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert!(
        answer.body.contains("Type a name for the passkey."),
        "{}",
        answer.body
    );
    assert!(
        answer.body.contains("<h1>Rename Work laptop</h1>"),
        "{}",
        answer.body
    );
    // Another user's passkey, or none, is a 404 on the page and on the post.
    for id_ in [roots.to_string(), "99999".to_owned(), "x".to_owned()] {
        let answer = p.get(&stolen, &path(&id_)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{id_}");
        let answer = rename(id_.clone(), "Mine").await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{id_}");
        let answer = p.post(&stolen, &path(&id_), &[("name", "  ")]).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{id_}");
    }
    let roots_key = &p.env.store.user_passkeys(&id("root")).await.unwrap()[0];
    assert_eq!(roots_key.name, "Roots secret laptop");
    assert_eq!(
        p.env.store.user_passkeys(&id("mia")).await.unwrap()[0].name,
        "Work laptop"
    );
    // The CSRF token is needed.
    let answer = p
        .send(
            Some(&stolen),
            Method::POST,
            &path(&key.to_string()),
            Some("name=Evil"),
        )
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    // And a login is needed to see the page.
    let answer = p
        .send(None, Method::GET, &path(&key.to_string()), None)
        .await;
    assert_ne!(answer.status, StatusCode::OK);
}

// --- Sessions ----------------------------------------------------------------------------------

impl Page {
    /// The ids of `user`'s sessions, newest first.
    async fn session_ids(&self, user: &str) -> Vec<String> {
        self.env
            .store
            .web_sessions_of(&id(user), Timestamp::now())
            .await
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect()
    }

    async fn revoke(&self, browser: &Browser, session: &str) -> Answer {
        self.post(browser, &format!("/account/sessions/{session}/revoke"), &[])
            .await
    }

    /// Whether the browser's session still logs in.
    async fn logged_in(&self, browser: &Browser) -> bool {
        self.send(Some(browser), Method::GET, "/account", None)
            .await
            .status
            == StatusCode::OK
    }
}

#[tokio::test]
async fn the_page_lists_the_users_own_logins_marks_this_one_and_shows_no_token_or_hash() {
    let p = Page::new().await;
    let recovery = p.login("mia").await;
    let password = p.password_login("mia").await;
    let roots = p.login("root").await;
    // Used once, so it has a time.
    p.get(&recovery, "/account").await;

    let html = p.get(&password, "/account").await.body;
    assert!(
        html.contains("<h2 id=\"sessions\">Login sessions</h2>"),
        "{html}"
    );
    assert_eq!(html.matches(r#"pill-ok">this login"#).count(), 1, "{html}");
    assert!(html.contains("Recovery link"), "{html}");
    assert!(html.contains(">Password"), "{html}");
    // Two logins of Mia's, and not Root's.
    let mine = p.session_ids("mia").await;
    assert_eq!(mine.len(), 2);
    assert_eq!(html.matches("/revoke\"").count(), 2, "{html}");
    for session in &mine {
        assert!(
            html.contains(&format!("/account/sessions/{session}/revoke")),
            "{html}"
        );
    }
    for session in p.session_ids("root").await {
        assert!(!html.contains(&session), "{html}");
    }
    // The current login's own row says so and offers to log out.
    let current_row = html
        .split("<tr>")
        .find(|row| row.contains(r#"pill-ok">this login"#))
        .unwrap();
    assert!(current_row.contains(">Password"), "{current_row}");
    assert!(current_row.contains("Log out"), "{current_row}");
    // Each row's button names the login it ends, and starts with the button's text.
    assert!(
        current_row.contains(r#"aria-label="Log out and end this login">Log out</button>"#),
        "{current_row}"
    );
    let ends = html
        .matches(r#"aria-label="End login: Recovery link, started "#)
        .count();
    assert_eq!(ends, 1, "{html}");

    // Never a token, or the hash of one, which would be as good as the token for anyone with a
    // copy of the database, and not the id of the session.
    use sha2::{Digest, Sha256};
    for browser in [&recovery, &password, &roots] {
        let hash: String = Sha256::digest(browser.token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(!html.contains(&browser.token), "token on the page");
        assert!(!html.contains(&hash), "hash on the page");
        assert!(!mine.contains(&browser.token));
        assert!(!mine.contains(&hash));
    }
}

#[tokio::test]
async fn a_user_ends_one_of_their_other_logins() {
    let p = Page::new().await;
    let here = p.login("mia").await;
    let there = p.password_login("mia").await;
    let ids = p.session_ids("mia").await;
    let mine = p.session_id_of(&here).await;
    let theirs = ids
        .iter()
        .find(|session| **session != mine)
        .unwrap()
        .clone();

    assert!(p.logged_in(&there).await);
    let answer = p.revoke(&here, &theirs).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);
    assert_eq!(answer.location.as_deref(), Some("/account?notice=revoked"));
    assert!(!p.logged_in(&there).await, "the other login ended");
    assert!(p.logged_in(&here).await, "this one stays");
    assert_eq!(p.session_ids("mia").await.len(), 1);
    let html = p.get(&here, "/account?notice=revoked").await.body;
    assert!(html.contains("Ended that login."), "{html}");
}

impl Page {
    async fn session_id_of(&self, browser: &Browser) -> String {
        self.env
            .store
            .web_session(&browser.token, Timestamp::now())
            .await
            .unwrap()
            .unwrap()
            .id
    }
}

#[tokio::test]
async fn ending_this_login_logs_out_and_deletes_the_cookie() {
    let p = Page::new().await;
    let here = p.login("mia").await;
    let me = p.session_id_of(&here).await;
    let response = call(
        p.router(),
        Method::POST,
        &format!("/account/sessions/{me}/revoke"),
        &[("cookie", &session(&here.token))],
        Some(&format!("csrf={}", here.csrf)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/");
    let cookie = set_cookie(&response);
    assert!(
        cookie.starts_with("doozers_session=;") && cookie.contains("Max-Age=0"),
        "{cookie}"
    );
    assert!(!p.logged_in(&here).await);
    assert!(p.session_ids("mia").await.is_empty());
}

#[tokio::test]
async fn another_users_login_or_none_at_all_is_a_404_and_ending_needs_the_csrf_token() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let roots = p.login("root").await;
    let root_session = p.session_ids("root").await[0].clone();

    for target in [
        root_session.clone(),
        "0".repeat(32),
        "nope".to_owned(),
        "A".repeat(32),
    ] {
        let answer = p.revoke(&mia, &target).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{target}");
    }
    assert!(p.logged_in(&roots).await, "Root's login is untouched");
    assert_eq!(
        p.session_ids("root").await,
        std::slice::from_ref(&root_session)
    );

    let answer = p
        .send(
            Some(&mia),
            Method::POST,
            &format!("/account/sessions/{}/revoke", p.session_id_of(&mia).await),
            Some("csrf=wrong"),
        )
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let answer = p
        .send(
            None,
            Method::POST,
            &format!("/account/sessions/{root_session}/revoke"),
            Some("csrf=x"),
        )
        .await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert!(p.logged_in(&mia).await);
    assert!(p.logged_in(&roots).await);
}

#[tokio::test]
async fn a_login_remembers_when_it_was_last_used_but_not_on_every_request() {
    let p = Page::new().await;
    let mia = p.login("mia").await;
    let seen = || async {
        p.env
            .store
            .web_session(&mia.token, Timestamp::now())
            .await
            .unwrap()
            .unwrap()
            .last_seen_at
    };
    assert_eq!(seen().await, None);
    // A login that was never used says so, and the one asking has just been used.
    let unused = p.password_login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    assert_eq!(html.matches("not since it began").count(), 1, "{html}");
    assert!(p.logged_in(&unused).await);
    let html = p.get(&mia, "/account").await.body;
    assert!(!html.contains("not since it began"), "{html}");
    let first = seen().await.expect("recorded by the first request");
    p.get(&mia, "/account").await;
    assert_eq!(seen().await, Some(first), "not written again so soon");

    // Eleven minutes after the last time, the next request records it again.
    let old = Timestamp::now()
        .checked_sub(super::reverify::minutes(11))
        .unwrap();
    p.env.store.web_session_seen(&mia.token, old).await.unwrap();
    p.get(&mia, "/account").await;
    assert!(seen().await.unwrap() > old);
    let html = p.get(&mia, "/account").await.body;
    assert!(!html.contains("not since it began"), "{html}");
}

// --- Logins that are not a plain cookie session -------------------------------------------------

/// Mia's login through the trusted proxy: no session of its own.
fn proxy_mia() -> WebUser {
    WebUser {
        user: id("mia"),
        role: doozers_store::Role::Member,
        display_name: "MIA".into(),
        sender: NativeId::new("mia").unwrap(),
        csrf: "csrf-of-proxy".into(),
        login: auth::Login::Proxy,
    }
}

impl Page {
    async fn as_proxy(&self, method: Method, path: &str, form: Option<&str>) -> Response {
        call(
            self.router().layer(Extension(proxy_mia())),
            method,
            path,
            &[],
            form,
        )
        .await
    }
}

#[tokio::test]
async fn a_proxy_login_is_told_why_it_cannot_change_methods_and_marks_no_login_as_its_own() {
    let (p, key) = with_every_method().await;
    let cookie_login = p.login("mia").await;
    let cookie_id = p.session_id_of(&cookie_login).await;

    // It sees the same controls as everyone, and each leads to what to do instead.
    let html = body_text(p.as_proxy(Method::GET, "/account", None).await).await;
    assert!(!html.contains("Confirm it"), "{html}");
    assert!(!html.contains("proxy in front of Doozers"), "{html}");
    for control in [
        r#"href="/setup/password">Change your password"#,
        r#"href="/setup/passkey">Add a passkey"#,
        "/account/sign-in/remove?method=password",
        "/account/sign-in/remove?method=oidc:idp",
        "/setup/oidc/idp?csrf=csrf-of-proxy",
    ] {
        assert!(html.contains(control), "{control}: {html}");
    }
    let response = p
        .as_proxy(Method::GET, "/account/sign-in/remove?method=password", None)
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[LOCATION],
        "/account/reverify?next=%2Faccount%2Fsign-in%2Fremove%3Fmethod%3Dpassword"
    );
    let explained = body_text(
        p.as_proxy(
            Method::GET,
            "/account/reverify?next=%2Faccount%2Fsign-in%2Fremove%3Fmethod%3Dpassword",
            None,
        )
        .await,
    )
    .await;
    assert!(
        explained.contains("<h1>Sign in again to remove your password</h1>"),
        "{explained}"
    );
    assert!(
        explained.contains("proxy in front of Doozers"),
        "{explained}"
    );
    assert!(
        explained.contains("doozers admin login-link"),
        "{explained}"
    );
    assert!(explained.contains("30 minutes"), "{explained}");
    assert!(
        !explained.contains("/account/reverify/password"),
        "{explained}"
    );
    // Its cookie logins are listed, and none is this one.
    assert!(
        html.contains(&format!("/account/sessions/{cookie_id}/revoke")),
        "{html}"
    );
    assert!(!html.contains(r#"pill-ok">this login"#), "{html}");

    let response = p
        .as_proxy(
            Method::POST,
            "/account/sign-in/remove",
            Some(&format!("csrf=csrf-of-proxy&method=passkey:{key}")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[LOCATION],
        format!("/account/reverify?next=%2Faccount%2Fsign-in%2Fremove%3Fmethod%3Dpasskey%3A{key}")
    );
    assert_eq!(p.methods_left("mia").await, (true, 1, true));

    // Revoking a cookie login ends it, and there is no cookie of the proxy's to delete.
    let response = p
        .as_proxy(
            Method::POST,
            &format!("/account/sessions/{cookie_id}/revoke"),
            Some("csrf=csrf-of-proxy"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[LOCATION], "/account?notice=revoked");
    assert!(response.headers().get(SET_COOKIE).is_none());
    assert!(!p.logged_in(&cookie_login).await);
}

#[tokio::test]
async fn a_links_session_older_than_thirty_minutes_is_sent_to_sign_in_again_like_any_other() {
    let (p, key) = with_every_method().await;
    let old = p
        .aged_login("mia", SignInMethod::Recovery, minutes(31))
        .await;
    let answer = p
        .post(
            &old,
            "/account/sign-in/remove",
            &[("method", &format!("passkey:{key}"))],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    // The page it sends to leads back to the removal, which asks first.
    assert_eq!(
        answer.location,
        Some(format!(
            "/account/reverify?next=%2Faccount%2Fsign-in%2Fremove%3Fmethod%3Dpasskey%3A{key}"
        ))
    );
    assert_eq!(p.methods_left("mia").await, (true, 1, true));
}

#[tokio::test]
async fn a_connection_whose_provider_changed_issuer_says_it_no_longer_signs_in() {
    let (p, _) = with_every_method().await;
    let mia = p.login("mia").await;
    let html = p.get(&mia, "/account").await.body;
    assert!(!html.contains("no longer signs you in"), "{html}");
    p.env
        .store
        .oidc_provider_update(
            "idp",
            OidcProviderSettings {
                display_name: "Idp".to_owned(),
                issuer: "https://moved.example.com".to_owned(),
                client_id: "client".to_owned(),
                client_secret: None,
                scopes: vec!["openid".to_owned()],
                enabled: true,
            },
            Timestamp::now(),
        )
        .await
        .unwrap();
    let html = p.get(&mia, "/account").await.body;
    assert!(
        html.contains("needs to reconnect because the provider changed"),
        "{html}"
    );
    assert!(html.contains("Connect another account"), "{html}");
}

#[tokio::test]
async fn ending_a_login_ends_the_live_streams_it_opened() {
    use std::time::Duration;
    let p = Page::new().await;
    let here = p.login("mia").await;
    let there = p.password_login("mia").await;
    let chat = "0123456789abcdef0123456789abcdef";
    let open = |browser: &Browser| {
        let path = format!("/chats/{chat}/events");
        let cookie = session(&browser.token);
        let router = p.router();
        async move {
            let response = call(router, Method::GET, &path, &[("cookie", &cookie)], None).await;
            assert_eq!(response.status(), StatusCode::OK);
            response.into_body().into_data_stream()
        }
    };
    let ended = |mut stream: axum::body::BodyDataStream| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.next().await.is_some() {}
        })
        .await
        .is_ok()
    };

    // Revoked from another browser.
    let mut revoked = open(&there).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(400), revoked.next())
            .await
            .is_err(),
        "the stream stays open"
    );
    let theirs = p.session_id_of(&there).await;
    assert_eq!(p.revoke(&here, &theirs).await.status, StatusCode::SEE_OTHER);
    assert!(ended(revoked).await, "revoking ends the stream");

    // Logged out.
    let third = p.password_login("mia").await;
    let logging_out = open(&third).await;
    let response = call(
        p.router(),
        Method::POST,
        "/logout",
        &[("cookie", &session(&third.token))],
        Some(&format!("csrf={}", third.csrf)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(ended(logging_out).await, "logging out ends the stream");

    // A login that wasn't ended keeps its stream.
    let mut kept = open(&here).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(400), kept.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_login_that_no_longer_logs_its_user_in_ends_its_live_streams() {
    use std::time::Duration;
    let p = Page::new().await;
    let chat = "0123456789abcdef0123456789abcdef";
    let path = format!("/chats/{chat}/events");
    let open = |router: axum::Router, headers: Vec<(&'static str, String)>| {
        let path = path.clone();
        async move {
            let sent: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
            let response = call(router, Method::GET, &path, &sent, None).await;
            assert_eq!(response.status(), StatusCode::OK);
            response.into_body().into_data_stream()
        }
    };
    let ended = |mut stream: axum::body::BodyDataStream| async move {
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.next().await.is_some() {}
        })
        .await
        .is_ok()
    };
    let cookie = async |user: &str| {
        let browser = p.login(user).await;
        open(p.router(), vec![("cookie", session(&browser.token))]).await
    };
    let proxy = async |sender: &str| {
        let mut who = proxy_mia();
        who.sender = NativeId::new(sender).unwrap();
        open(p.router().layer(Extension(who)), vec![]).await
    };
    let now = Timestamp::now;

    // The user is disabled: the session is still stored, and both kinds of login end.
    let (by_cookie, by_proxy) = (cookie("mia").await, proxy("mia").await);
    let mut other = cookie("root").await;
    p.users
        .set_state(&id("mia"), doozers_store::UserState::Disabled, now())
        .await
        .unwrap();
    assert!(ended(by_cookie).await, "a cookie login's stream ends");
    assert!(ended(by_proxy).await, "a proxy login's stream ends");
    // Another user's stream stays.
    assert!(
        tokio::time::timeout(Duration::from_millis(400), other.next())
            .await
            .is_err()
    );
    p.users
        .set_state(&id("mia"), doozers_store::UserState::Active, now())
        .await
        .unwrap();

    // An admin changes the proxy identity the proxy logs her in as: the browser behind the old
    // header stops, and the one behind the new header would be hers.
    p.users
        .set_proxy_identity(&id("mia"), Some("mia@corp.example"), now())
        .await
        .unwrap();
    let old = proxy("mia@corp.example").await;
    let mut kept = cookie("mia").await;
    p.users
        .set_proxy_identity(&id("mia"), Some("mia@new.example"), now())
        .await
        .unwrap();
    assert!(ended(old).await, "the old proxy identity's stream ends");
    // Her cookie login acts as `web:mia`, which a new proxy identity doesn't take away.
    assert!(
        tokio::time::timeout(Duration::from_millis(400), kept.next())
            .await
            .is_err()
    );

    // The user is removed: both kinds of login end.
    let (by_cookie, by_proxy) = (cookie("mia").await, proxy("mia").await);
    p.users.remove(&id("mia")).await.unwrap();
    assert!(
        ended(by_cookie).await,
        "a removed user's cookie stream ends"
    );
    assert!(ended(by_proxy).await, "a removed user's proxy stream ends");
}

#[tokio::test]
async fn the_login_sessions_show_times_in_the_users_zone_and_formats() {
    use crate::time_format::TimeStyle;

    let p = Page::new().await;
    let mia = p.login("mia").await;
    let answer = p
        .post(
            &mia,
            "/account/profile",
            &[
                ("display_name", "Mia"),
                ("timezone", "America/Los_Angeles"),
                ("date_format", "dd/mm/yyyy"),
                ("time_format", "HH:mm"),
            ],
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{}", answer.body);

    let sessions = p
        .env
        .store
        .web_sessions_of(&UserId::new("mia").unwrap(), Timestamp::now())
        .await
        .unwrap();
    assert_eq!(sessions.len(), 1);
    let style = TimeStyle::new(
        jiff::tz::TimeZone::get("America/Los_Angeles").unwrap(),
        DateFormat::DayFirst,
        TimeFormat::TwentyFourHour,
    );
    let html = without_now(&p.get(&mia, "/account").await.body);
    // The login began a moment ago, and ends in 30 days: a date, in the user's zone and formats,
    // with the exact time and the zone's offset on hover.
    let ends = sessions[0].expires_at;
    let absolute = style.absolute(ends);
    let expected = format!(
        r#"<time datetime="{ends}" title="{}" data-absolute="{absolute}">{absolute}</time>"#,
        style.tooltip(ends),
    );
    assert!(html.contains(&expected), "{expected}\n{html}");
    assert!(
        style.tooltip(ends).ends_with("-07:00") || style.tooltip(ends).ends_with("-08:00"),
        "{}",
        style.tooltip(ends)
    );
    assert!(html.contains(">just now</time>"), "{html}");
}

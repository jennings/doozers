//! Router-level tests of the Trusted proxy page (`/admin/trusted-proxy`), and of the import of a
//! `proxy.secret` that a table still has, over the secret store of the test root.

use axum::http::header::LOCATION;

use super::agents::guest;
use super::ssh_keys::url_encode;
use super::*;

const PAGE: &str = "/admin/trusted-proxy";
const SECRET: &str = "0123456789abcdef";
const HEADER: &str = "x-doozers-proxy-secret";

fn tcp() -> WebConfig {
    proxy_config(serde_json::json!({
        "identity_header": "x-user",
        "listen": "127.0.0.1:0",
    }))
}

/// What a request got back.
struct Answer {
    status: StatusCode,
    body: String,
    location: Option<String>,
}

async fn send(env: &Env, user: &WebUser, method: Method, form: Option<&str>) -> Answer {
    let path = if form.is_some() {
        format!("{PAGE}/secret")
    } else {
        PAGE.to_owned()
    };
    let app = env
        .app
        .install_trusted_proxy(env.app.install(RouterBuilder::new()), env.secrets.clone())
        .build()
        .layer(Extension(user.clone()));
    let response = call(app, method, &path, &[], form).await;
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    let status = response.status();
    let location = response
        .headers()
        .get(LOCATION)
        .map(|value| value.to_str().unwrap().to_owned());
    Answer {
        status,
        body: body_text(response).await,
        location,
    }
}

async fn get(env: &Env, user: &WebUser) -> Answer {
    send(env, user, Method::GET, None).await
}

/// Posts the shared secret `secret` as `user`.
async fn post(env: &Env, user: &WebUser, secret: &str) -> Answer {
    let form = format!("csrf={}&secret={}", user.csrf, url_encode(secret));
    send(env, user, Method::POST, Some(&form)).await
}

async fn stored(env: &Env) -> Option<String> {
    env.secrets
        .get(&super::super::proxy::secret_path())
        .await
        .unwrap()
        .map(|secret| secret.expose().to_owned())
}

/// The status of a request as the proxy `x-user: owner`, sending `secret` if given.
async fn through_proxy(env: &Env, secret: Option<&str>) -> StatusCode {
    let mut headers = vec![("x-user", "owner")];
    if let Some(secret) = secret {
        headers.push((HEADER, secret));
    }
    call(env.proxy_app(), Method::GET, "/", &headers, None)
        .await
        .status()
}

#[tokio::test]
async fn setting_the_shared_secret_in_the_page_lets_the_listener_accept_it() {
    let env = env_with(tcp(), &["web:owner"]).await;
    assert_eq!(
        through_proxy(&env, Some(SECRET)).await,
        StatusCode::FORBIDDEN
    );

    let page = get(&env, &owner()).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("127.0.0.1:0"), "{}", page.body);
    assert!(
        page.body.contains("x-doozers-proxy-secret"),
        "{}",
        page.body
    );
    assert!(page.body.contains("isn't set"), "{}", page.body);
    // The address and the two headers to configure in the proxy have copy buttons.
    for field in ["proxy-address", "identity-header", "secret-header"] {
        assert!(
            page.body.contains(&format!("data-copy-from=\"{field}\"")),
            "{field}: {}",
            page.body
        );
    }
    assert!(page.body.contains("/static/copy-button-"), "{}", page.body);

    let saved = post(&env, &owner(), SECRET).await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER);
    assert_eq!(
        saved.location.as_deref(),
        Some("/admin/trusted-proxy?saved=1")
    );
    assert_eq!(stored(&env).await.as_deref(), Some(SECRET));
    let by = env
        .secrets
        .metadata(&super::super::proxy::secret_path())
        .await
        .unwrap()
        .unwrap()
        .updated_by;
    assert_eq!(by, Some(owner().user));

    assert_eq!(through_proxy(&env, Some(SECRET)).await, StatusCode::OK);
    assert_eq!(through_proxy(&env, None).await, StatusCode::FORBIDDEN);

    // The page says a secret is set and never shows it.
    let page = get(&env, &owner()).await;
    assert!(
        page.body.contains("The shared secret is set"),
        "{}",
        page.body
    );
    assert!(!page.body.contains(SECRET), "{}", page.body);

    // Changing it applies at once.
    let changed = post(&env, &owner(), "another shared secret").await;
    assert_eq!(changed.status, StatusCode::SEE_OTHER);
    assert_eq!(
        through_proxy(&env, Some(SECRET)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        through_proxy(&env, Some("another shared secret")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_secret_that_cannot_be_one_is_refused_and_nothing_is_stored() {
    let env = env_with(tcp(), &["web:owner"]).await;
    for bad in ["short", " 0123456789abcdef", "0123456789abcdéf"] {
        let answer = post(&env, &owner(), bad).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{bad}");
        assert!(
            answer.body.contains("The shared secret "),
            "{}",
            answer.body
        );
        assert!(!answer.body.contains(bad.trim()), "{}", answer.body);
        assert_eq!(stored(&env).await, None);
    }
    let form = format!("secret={SECRET}");
    let answer = send(&env, &owner(), Method::POST, Some(&form)).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "no CSRF token");
    assert_eq!(stored(&env).await, None);
}

#[tokio::test]
async fn only_admins_see_the_page_or_set_the_secret() {
    let env = env_with(tcp(), &["web:owner"]).await;
    let member = guest();
    assert_eq!(get(&env, &member).await.status, StatusCode::FORBIDDEN);
    let answer = post(&env, &member, SECRET).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(stored(&env).await, None);
}

#[tokio::test]
async fn a_socket_listener_or_none_has_no_shared_secret_to_set() {
    let env = env().await;
    let page = get(&env, &owner()).await;
    assert!(
        page.body.contains("No trusted proxy is configured"),
        "{}",
        page.body
    );
    assert!(
        !page.body.contains("/admin/trusted-proxy/secret"),
        "{}",
        page.body
    );
    let answer = post(&env, &owner(), SECRET).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(stored(&env).await, None);

    let env = env_with(
        proxy_config(serde_json::json!({"identity_header": "x-user"})),
        &["web:owner"],
    )
    .await;
    let page = get(&env, &owner()).await;
    assert!(page.body.contains("run/proxy.sock"), "{}", page.body);
    assert!(
        !page.body.contains("/admin/trusted-proxy/secret"),
        "{}",
        page.body
    );
    assert_eq!(
        post(&env, &owner(), SECRET).await.status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn a_leftover_proxy_secret_in_the_table_is_imported_unless_the_store_has_one() {
    let table = |secret: &str| {
        WebConfig::from_json(&serde_json::json!({"proxy": {
            "identity_header": "x-user",
            "listen": "127.0.0.1:0",
            "secret": secret,
        }}))
        .unwrap()
    };
    let env = env_with(table(SECRET), &["web:owner"]).await;
    let config = env.channel.config().clone();

    // A table without one has nothing to import.
    assert_eq!(
        import_secret(env.secrets.as_ref(), &tcp()).await.unwrap(),
        None
    );
    assert_eq!(stored(&env).await, None);

    // The first start copies it, and the listener takes it.
    assert_eq!(
        import_secret(env.secrets.as_ref(), &config).await.unwrap(),
        Some(SecretImport::Imported)
    );
    assert_eq!(stored(&env).await.as_deref(), Some(SECRET));
    assert_eq!(through_proxy(&env, Some(SECRET)).await, StatusCode::OK);

    // An admin changes it. The table is ignored from then on: it doesn't take the new one back.
    post(&env, &owner(), "set in the web ui!").await;
    assert_eq!(
        import_secret(env.secrets.as_ref(), &config).await.unwrap(),
        Some(SecretImport::Ignored)
    );
    assert_eq!(stored(&env).await.as_deref(), Some("set in the web ui!"));
    assert_eq!(
        through_proxy(&env, Some(SECRET)).await,
        StatusCode::FORBIDDEN
    );

    // One that worked before the move is copied however it is spelled, as long as it is long
    // enough: the page won't take a secret with characters a header can't have, an import does.
    let accented = env_with(table("0123456789abcdéf"), &["web:owner"]).await;
    assert_eq!(
        import_secret(accented.secrets.as_ref(), accented.channel.config())
            .await
            .unwrap(),
        Some(SecretImport::Imported)
    );
    assert_eq!(stored(&accented).await.as_deref(), Some("0123456789abcdéf"));

    // One that is too short isn't copied.
    let short = env_with(table("short"), &["web:owner"]).await;
    assert_eq!(
        import_secret(short.secrets.as_ref(), short.channel.config())
            .await
            .unwrap(),
        Some(SecretImport::Refused)
    );
    assert_eq!(stored(&short).await, None);
}

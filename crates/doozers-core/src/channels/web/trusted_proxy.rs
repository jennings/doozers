//! The Trusted proxy page, `/admin/trusted-proxy`: how the trusted-proxy listener of the web
//! channel is set up, and the form that sets the shared secret of a TCP listener. The listener
//! itself is in [`proxy`](super::proxy), and the design in `Docs/technical/web-channel.md`.
//!
//! Like the other admin pages: behind the login, admins only, every answer `no-store`, and every
//! change a CSRF-checked form post that works without JavaScript. The shared secret is write-only:
//! it goes to the secret store, no page shows it, and the page says only whether one is set.

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, map_response};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use tracing::error;

use super::admin::{forbidden, may_administer};
use super::auth::{WebUser, check_csrf};
use super::config::{MIN_SECRET_LEN, ProxyListen, check_secret};
use super::pages::{WebApp, error_page, internal_error, no_store};
use super::proxy::secret_path;
use super::shell::{Nav, Shell};
use crate::config::Secret;
use crate::http::{self, RouterBuilder};
use crate::secrets::SecretProvider;

#[derive(Clone)]
struct ProxyPages {
    app: WebApp,
    secrets: Arc<dyn SecretProvider>,
}

impl WebApp {
    /// Adds the Trusted proxy page to `builder`, keeping the shared secret in `secrets`, behind
    /// the same authentication middleware as the chat pages. Every answer is `no-store`.
    pub fn install_trusted_proxy(
        &self,
        builder: RouterBuilder,
        secrets: Arc<dyn SecretProvider>,
    ) -> RouterBuilder {
        let auth = from_fn_with_state(self.clone(), super::login::authenticate);
        builder.merge(
            Router::new()
                .route("/admin/trusted-proxy", get(page))
                .route("/admin/trusted-proxy/secret", post(save_secret))
                .with_state(ProxyPages {
                    app: self.clone(),
                    secrets,
                })
                .route_layer(auth)
                .route_layer(map_response(async |response: Response| no_store(response))),
        )
    }
}

/// How the listener is set up, for the page.
enum Listener {
    /// `doozers.toml` configures no proxy.
    None,
    /// The Unix socket: no secret.
    Socket,
    /// A TCP address and the header the proxy sends the shared secret in.
    Tcp { addr: String, header: String },
}

#[derive(Template)]
#[template(path = "web/admin_trusted_proxy.html")]
struct ProxyPage<'a> {
    shell: Shell,
    csrf: &'a str,
    listener: Listener,
    /// The header the proxy sends the user's identity in.
    identity_header: String,
    /// Whether the secret store has the shared secret.
    secret_set: bool,
    min_len: usize,
    notice: Option<String>,
    error: Option<String>,
}

impl ProxyPages {
    async fn render(
        &self,
        user: &WebUser,
        notice: Option<String>,
        error: Option<String>,
        status: StatusCode,
    ) -> Response {
        let proxy = self.app.inner.channel.config().proxy.as_ref();
        let secret_set = match self.secrets.metadata(&secret_path()).await {
            Ok(found) => found.is_some(),
            Err(err) => return internal_error("cannot look up the trusted proxy's secret", &err),
        };
        let page = ProxyPage {
            shell: Shell::new(user, Nav::AdminTrustedProxy),
            csrf: &user.csrf,
            listener: match proxy.map(|proxy| &proxy.listen) {
                None => Listener::None,
                Some(ProxyListen::Unix) => Listener::Socket,
                Some(ProxyListen::Tcp {
                    addr,
                    secret_header,
                }) => Listener::Tcp {
                    addr: addr.to_string(),
                    header: secret_header.to_string(),
                },
            },
            identity_header: proxy
                .map_or_else(String::new, |proxy| proxy.identity_header.to_string()),
            secret_set,
            min_len: MIN_SECRET_LEN,
            notice,
            error,
        };
        let mut response = http::render(&page);
        if response.status().is_success() {
            *response.status_mut() = status;
        }
        response
    }
}

/// `?saved=1`, after the secret is saved.
#[derive(Debug, Default, Deserialize)]
struct Notice {
    #[serde(default)]
    saved: Option<String>,
}

/// `GET /admin/trusted-proxy`.
async fn page(
    State(pages): State<ProxyPages>,
    user: WebUser,
    Query(notice): Query<Notice>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    let notice = notice
        .saved
        .map(|_| "Saved the shared secret. The listener uses it from the next request.".to_owned());
    pages.render(&user, notice, None, StatusCode::OK).await
}

#[derive(Debug, Default, Deserialize)]
struct SecretForm {
    #[serde(default)]
    csrf: Option<String>,
    #[serde(default)]
    secret: String,
}

/// `POST /admin/trusted-proxy/secret` (CSRF-checked): sets the shared secret of a TCP listener.
async fn save_secret(
    State(pages): State<ProxyPages>,
    user: WebUser,
    headers: HeaderMap,
    Form(form): Form<SecretForm>,
) -> Response {
    if !may_administer(&user) {
        return forbidden();
    }
    if let Err(rejected) = check_csrf(&user, &headers, form.csrf.as_deref()) {
        return rejected.into_response();
    }
    let uses_secret = matches!(
        pages
            .app
            .inner
            .channel
            .config()
            .proxy
            .as_ref()
            .map(|proxy| &proxy.listen),
        Some(ProxyListen::Tcp { .. })
    );
    if !uses_secret {
        return pages
            .render(
                &user,
                None,
                Some(
                    "The trusted-proxy listener isn't a TCP listener, so it has no shared secret."
                        .to_owned(),
                ),
                StatusCode::CONFLICT,
            )
            .await;
    }
    if let Err(why) = check_secret(&form.secret) {
        return pages
            .render(
                &user,
                None,
                Some(format!("The shared secret {why}.")),
                StatusCode::BAD_REQUEST,
            )
            .await;
    }
    if let Err(err) = pages
        .secrets
        .put(&secret_path(), &Secret::new(form.secret), Some(&user.user))
        .await
    {
        error!(error = %err, "cannot store the trusted proxy's shared secret");
        return error_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong",
            "Doozers couldn't store the shared secret. The error is in its log.",
        );
    }
    Redirect::to("/admin/trusted-proxy?saved=1").into_response()
}

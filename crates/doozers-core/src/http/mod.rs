//! The core's HTTP server (PLAN section 9): web chat, admin pages, and login all share it.
//!
//! [`RouterBuilder`] assembles the application: the core routes (the home page and the embedded
//! static assets), routers merged in by other modules, a 404 page for everything else, and the
//! security headers on every response. [`bind`] opens the `core.http_listen` socket and [`serve`]
//! runs the server until the daemon's shutdown token is cancelled.
//!
//! Design notes, the header set, and the vendored asset versions are in
//! `Docs/technical/http.md`.

pub mod assets;
mod headers;
mod pages;
#[cfg(test)]
mod tests;

use std::fmt::Debug;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use axum::Router;
use axum::extract::connect_info::Connected;
use axum::middleware::map_response;
use axum::routing::{MethodRouter, get};
use axum::serve::{IncomingStream, Listener};
use tokio::net::{TcpListener, UnixListener};
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub use pages::render;

/// How long [`serve`] lets in-flight requests finish after shutdown begins before it returns
/// anyway. Long-lived responses (server-sent events) should end on the shutdown token themselves;
/// this bounds the ones that don't.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Assembles the HTTP application.
///
/// Other modules add their pages by building a [`Router`] with its state already applied
/// (`Router::new().route(..).with_state(state)`) and passing it to [`merge`](Self::merge). Merged
/// routers must not overlap the core routes or each other (axum panics on a duplicate route) and
/// must not set a fallback. [`build`](Self::build) adds the 404 fallback and the security headers
/// last, so they cover every merged route.
#[derive(Debug)]
pub struct RouterBuilder {
    router: Router,
    home: Option<MethodRouter>,
}

impl RouterBuilder {
    /// The core routes: the home page at `/` (a placeholder unless [`home`](Self::home) replaces
    /// it), the static assets under `/static/`, and `/favicon.ico`.
    pub fn new() -> Self {
        Self {
            router: Router::new().merge(assets::routes()),
            home: None,
        }
    }

    /// Serves `home` at `/` instead of the placeholder page (the web channel's chat list).
    pub fn home(mut self, home: MethodRouter) -> Self {
        self.home = Some(home);
        self
    }

    /// Adds `routes` to the application.
    pub fn merge(mut self, routes: Router) -> Self {
        self.router = self.router.merge(routes);
        self
    }

    /// The finished application: every route so far, a 404 page for any other path, and the
    /// security headers on every response, errors included.
    pub fn build(self) -> Router {
        let home = self.home.unwrap_or_else(|| get(pages::index));
        self.router
            .route("/", home)
            .fallback(pages::not_found)
            .layer(map_response(headers::add_security_headers))
    }
}

impl Default for RouterBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// The HTTP listener could not be opened.
#[derive(Debug, thiserror::Error)]
#[error("cannot listen for HTTP on {addr}")]
pub struct BindError {
    /// The address from `core.http_listen`.
    pub addr: SocketAddr,
    /// Why binding failed (address in use, permission denied, ...).
    #[source]
    pub source: io::Error,
}

/// Opens the HTTP listener on `addr` (`core.http_listen`). The daemon binds before it reports
/// itself started, so a busy port is a startup error.
pub async fn bind(addr: SocketAddr) -> Result<TcpListener, BindError> {
    TcpListener::bind(addr)
        .await
        .map_err(|source| BindError { addr, source })
}

/// The address of the peer of a connection, as a request extension (`ConnectInfo<PeerAddr>`)
/// that [`serve`] adds to every request.
///
/// It is the peer of the socket, whoever that is: on a listener behind a reverse proxy it is the
/// proxy. An IPv4-mapped IPv6 address is reported as the IPv4 address. It is `None` when the connection has no IP address (a Unix socket). Only [`serve`] adds
/// it, so a client can't send one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddr(pub Option<IpAddr>);

impl Connected<IncomingStream<'_, TcpListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self(Some(stream.remote_addr().ip().to_canonical()))
    }
}

impl Connected<IncomingStream<'_, UnixListener>> for PeerAddr {
    fn connect_info(_: IncomingStream<'_, UnixListener>) -> Self {
        Self(None)
    }
}

/// Serves `app` on `listener` (TCP, or a Unix socket) until `shutdown` is cancelled. Then it stops
/// accepting connections, lets in-flight requests finish for up to [`DRAIN_TIMEOUT`], and
/// returns. Every request carries the [`PeerAddr`] of its connection.
pub async fn serve<L>(listener: L, app: Router, shutdown: CancellationToken) -> io::Result<()>
where
    L: Listener,
    L::Addr: Debug,
    PeerAddr: for<'a> Connected<IncomingStream<'a, L>>,
{
    serve_with_drain(listener, app, shutdown, DRAIN_TIMEOUT).await
}

async fn serve_with_drain<L>(
    listener: L,
    app: Router,
    shutdown: CancellationToken,
    drain: Duration,
) -> io::Result<()>
where
    L: Listener,
    L::Addr: Debug,
    PeerAddr: for<'a> Connected<IncomingStream<'a, L>>,
{
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<PeerAddr>(),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let deadline = async {
        shutdown.cancelled().await;
        tokio::time::sleep(drain).await;
    };
    tokio::select! {
        result = server.into_future() => result,
        () = deadline => {
            warn!(
                timeout = ?drain,
                "HTTP requests still open at the shutdown deadline; dropping them",
            );
            Ok(())
        }
    }
}

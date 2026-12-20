//! The trusted-proxy listener (PLAN section 3.4): a reverse proxy that authenticates people
//! (Tailscale, oauth2-proxy, Authelia) connects here and names the user in a header.
//!
//! The header is believed only on this listener, never by source address: any local process,
//! network-enabled plugins included, can connect to the main listener from loopback. The listener
//! is either the Unix socket `run/proxy.sock` (mode 0600, in the 0700 socket directory, so only
//! Doozers' own user can connect) or a TCP address where every request must carry the shared
//! secret header the proxy adds. Requests that pass are marked [`TrustedProxy`] and then served by
//! the same application as the main listener.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderName, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, UnixListener};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::auth::TrustedProxy;
use super::config::{MIN_SECRET_LEN, ProxyListen, WebConfig};
use super::pages::WebApp;
use crate::http;
use crate::paths::{DataRoot, PathsError};
use crate::secrets::{SecretError, SecretPath, SecretProvider};

/// The trusted-proxy listener could not be opened.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProxyError {
    /// The socket directory is unsafe (its fallback under `$TMPDIR` is shared or not ours).
    #[error("cannot use the socket directory for the trusted-proxy socket")]
    SocketDir(#[source] PathsError),
    /// Another process is serving the socket: another Doozers on the same data root.
    #[error("{} is in use: is another doozers running with this data root?", .0.display())]
    InUse(PathBuf),
    /// Something other than a socket is at the socket's path.
    #[error("{} exists and is not a socket; remove it", .0.display())]
    NotASocket(PathBuf),
    /// Binding or setting up the listener failed.
    #[error("cannot listen for the trusted proxy on {at}")]
    Bind {
        /// The socket path or TCP address.
        at: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// An open trusted-proxy listener ([`WebApp::bind_proxy`]).
#[derive(Debug)]
pub enum ProxyListener {
    /// `run/proxy.sock`.
    Unix {
        /// The socket.
        listener: UnixListener,
        /// Its path, removed when serving ends.
        path: PathBuf,
    },
    /// A TCP listener requiring the shared secret.
    Tcp(TcpListener),
}

impl ProxyListener {
    /// Where the proxy connects, for logs: the socket path or `<ip>:<port>`.
    pub fn describe(&self) -> String {
        match self {
            Self::Unix { path, .. } => path.display().to_string(),
            Self::Tcp(listener) => listener
                .local_addr()
                .map_or_else(|_| "TCP".to_owned(), |addr| addr.to_string()),
        }
    }

    /// Serves `app` ([`WebApp::proxy_app`]) until `shutdown`, like [`http::serve`]; then removes
    /// the socket file.
    ///
    /// # Errors
    ///
    /// Only if accepting connections fails for good.
    pub async fn serve(self, app: Router, shutdown: CancellationToken) -> io::Result<()> {
        match self {
            Self::Unix { listener, path } => {
                let result = http::serve(listener, app, shutdown).await;
                if let Err(error) = fs::remove_file(&path)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    warn!(path = %path.display(), %error, "cannot remove the trusted-proxy socket");
                }
                result
            }
            Self::Tcp(listener) => http::serve(listener, app, shutdown).await,
        }
    }
}

/// Opens the Unix socket at `path` with mode 0600, replacing a stale socket a previous run left
/// behind, but never one that another process still serves.
fn bind_unix(path: &Path) -> Result<UnixListener, ProxyError> {
    let bind_error = |source| ProxyError::Bind {
        at: path.display().to_string(),
        source,
    };
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(ProxyError::NotASocket(path.to_owned()));
        }
        Ok(_) => {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(ProxyError::InUse(path.to_owned()));
            }
            fs::remove_file(path).map_err(bind_error)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(bind_error(error)),
    }
    let listener = std::os::unix::net::UnixListener::bind(path).map_err(bind_error)?;
    // The socket directory is 0700 already; the mode keeps the socket private if it isn't.
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(bind_error)?;
    listener.set_nonblocking(true).map_err(bind_error)?;
    UnixListener::from_std(listener).map_err(bind_error)
}

/// Where the shared secret of the TCP listener is in the secret store.
const SECRET_PATH: &str = "web/proxy-secret";

/// The secret store path of the trusted proxy's shared secret.
pub(super) fn secret_path() -> SecretPath {
    SecretPath::new(SECRET_PATH).expect("a valid secret path")
}

/// What [`import_secret`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretImport {
    /// `proxy.secret` is copied to the secret store.
    Imported,
    /// The store has a secret already, so `proxy.secret` is ignored.
    Ignored,
    /// `proxy.secret` is too short to be a shared secret, so it isn't imported.
    Refused,
}

/// Whether the secret store has the trusted proxy's shared secret.
///
/// # Errors
///
/// [`SecretError`] if the secret store fails.
pub async fn secret_is_set(secrets: &dyn SecretProvider) -> Result<bool, SecretError> {
    Ok(secrets.metadata(&secret_path()).await?.is_some())
}

/// Copies the `proxy.secret` that the web channel's table still has to the secret store, unless
/// the store has a shared secret already, and logs what became of it. `None` if the table has
/// none. A table of an install from before the shared secret moved has one, and its TCP listener
/// keeps working with it; an admin changes it on the Trusted proxy page from then on.
///
/// # Errors
///
/// [`SecretError`] if the secret store fails: nothing is lost, and the next start tries again.
pub async fn import_secret(
    secrets: &dyn SecretProvider,
    web: &WebConfig,
) -> Result<Option<SecretImport>, SecretError> {
    let Some(legacy) = web
        .proxy
        .as_ref()
        .and_then(|proxy| proxy.legacy_secret.as_ref())
    else {
        return Ok(None);
    };
    let path = secret_path();
    if secrets.metadata(&path).await?.is_some() {
        warn!(
            "`channel.web.config.proxy.secret` in doozers.toml is ignored: the trusted proxy's \
             shared secret is kept in the secret store and changed on the Trusted proxy page. \
             Remove it from the table"
        );
        return Ok(Some(SecretImport::Ignored));
    }
    // Only the length: a longer secret that worked before the move (one with characters the Trusted
    // proxy page won't take) goes on working.
    if legacy.expose().len() < MIN_SECRET_LEN {
        warn!(
            "`channel.web.config.proxy.secret` in doozers.toml isn't imported, because it is \
             shorter than {MIN_SECRET_LEN} bytes: set the trusted proxy's shared secret on the \
             Trusted proxy page and remove it from the table"
        );
        return Ok(Some(SecretImport::Refused));
    }
    secrets.put(&path, legacy, None).await?;
    info!(
        "imported the trusted proxy's shared secret from doozers.toml into the secret store; it \
         is changed on the Trusted proxy page from now on, so remove `proxy.secret` from the table"
    );
    Ok(Some(SecretImport::Imported))
}

/// What a TCP proxy listener checks each request against: the header the proxy sends, and the
/// secret store, read for every request so that a change on the Trusted proxy page applies at
/// once.
struct SharedSecret {
    header: HeaderName,
    secrets: Arc<dyn SecretProvider>,
    /// Whether the log already says that no secret is set: the warning is logged once for each
    /// time the secret goes from set to not set, not for every request (a proxy's health checks
    /// would fill the log).
    warned_unset: AtomicBool,
}

/// Marks requests through the socket as trusted.
async fn mark_trusted(mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert(TrustedProxy);
    next.run(request).await
}

/// Marks requests with the right secret header as trusted, and refuses the rest.
async fn require_secret(
    State(secret): State<Arc<SharedSecret>>,
    mut request: Request,
    next: Next,
) -> Response {
    let stored = match secret.secrets.get(&secret_path()).await {
        Ok(stored) => stored,
        Err(error) => {
            error!(%error, "cannot read the trusted proxy's shared secret");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "The trusted-proxy listener can't read its shared secret.\n",
            )
                .into_response();
        }
    };
    let Some(stored) = stored else {
        if !secret.warned_unset.swap(true, Ordering::Relaxed) {
            warn!(
                header = %secret.header,
                "refusing requests on the trusted-proxy listener: its shared secret isn't set; an \
                 admin sets it on the Trusted proxy page",
            );
        }
        return (
            StatusCode::FORBIDDEN,
            "The trusted-proxy listener has no shared secret yet.\n",
        )
            .into_response();
    };
    secret.warned_unset.store(false, Ordering::Relaxed);
    // Digests, so comparing takes the same time however much of the value matched.
    let given = request
        .headers()
        .get(&secret.header)
        .map(|value| <[u8; 32]>::from(Sha256::digest(value.as_bytes())));
    if given != Some(Sha256::digest(stored.expose().as_bytes()).into()) {
        warn!(
            header = %secret.header,
            "refused a request on the trusted-proxy listener without the shared secret",
        );
        return (
            StatusCode::FORBIDDEN,
            "The trusted-proxy listener needs the shared secret header.\n",
        )
            .into_response();
    }
    request.extensions_mut().insert(TrustedProxy);
    next.run(request).await
}

impl WebApp {
    /// Opens the trusted-proxy listener `[channel.<web>] config.proxy` configures, if any:
    /// `root`'s proxy socket (after [`DataRoot::check_socket_dir`]) or the TCP address. The daemon
    /// calls it before it reports itself started, so a failure is a startup error.
    ///
    /// # Errors
    ///
    /// [`ProxyError`].
    pub async fn bind_proxy(&self, root: &DataRoot) -> Result<Option<ProxyListener>, ProxyError> {
        let Some(proxy) = &self.inner.channel.config().proxy else {
            return Ok(None);
        };
        let listener = match &proxy.listen {
            ProxyListen::Unix => {
                root.check_socket_dir().map_err(ProxyError::SocketDir)?;
                let path = root.proxy_socket();
                ProxyListener::Unix {
                    listener: bind_unix(&path)?,
                    path,
                }
            }
            ProxyListen::Tcp { addr, .. } => {
                ProxyListener::Tcp(TcpListener::bind(addr).await.map_err(|source| {
                    ProxyError::Bind {
                        at: addr.to_string(),
                        source,
                    }
                })?)
            }
        };
        Ok(Some(listener))
    }

    /// `app` (the main listener's application) for the trusted-proxy listener: requests are
    /// marked trusted (`auth::TrustedProxy`), after the shared secret check on a TCP listener,
    /// whose secret is read from `secrets`. Without a configured proxy, `app` unchanged.
    pub fn proxy_app(&self, app: Router, secrets: Arc<dyn SecretProvider>) -> Router {
        let Some(proxy) = &self.inner.channel.config().proxy else {
            return app;
        };
        match &proxy.listen {
            ProxyListen::Unix => app.layer(axum::middleware::from_fn(mark_trusted)),
            ProxyListen::Tcp { secret_header, .. } => {
                let secret = Arc::new(SharedSecret {
                    header: secret_header.clone(),
                    secrets,
                    warned_unset: AtomicBool::new(false),
                });
                app.layer(from_fn_with_state(secret, require_secret))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[tokio::test]
    async fn the_socket_is_private_and_replaces_only_a_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.sock");

        let listener = bind_unix(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        // Served: a second bind refuses to take it over.
        assert!(matches!(bind_unix(&path), Err(ProxyError::InUse(p)) if p == path));
        drop(listener);

        // Left behind by a previous run: replaced.
        assert!(path.exists());
        let _listener = bind_unix(&path).unwrap();

        let file = dir.path().join("file");
        fs::write(&file, "not a socket").unwrap();
        assert!(matches!(bind_unix(&file), Err(ProxyError::NotASocket(_))));
        assert_eq!(fs::read_to_string(&file).unwrap(), "not a socket");
    }
}

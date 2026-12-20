//! A remote channel plugin's connections: each connection from a core gets a gRPC server of its
//! own, with its own component, event stream, blobs, and data directory (PLAN section 7.6).
//!
//! A core opens one connection per channel instance and sends it the instance's `Configure`. The
//! component built from it belongs to that connection alone, and ends with it: the connection
//! closing (or the plugin stopping) cancels the component's tasks and deletes its data directory.
//! Nothing carries over to the next connection, and nothing is visible across connections: one
//! connection can't fetch another's blobs, and one connection's event backlog never holds up
//! another's stream.

use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::stream::{self, Stream, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::task::JoinSet;
use tokio_util::sync::{CancellationToken, DropGuard};
use tonic::service::InterceptorLayer;
use tonic::transport::Server;
use tonic::transport::server::Connected;
use tracing::Instrument as _;

use super::{BuildPerConnection, DRAIN_TIMEOUT, Services, serve_error};
use crate::auth::RequireBearer;
use crate::base::OnShutdown;

/// The directory of the connections' data directories, inside the plugin's data directory.
const CONNECTIONS_DIR: &str = "connections";

/// How often an idle connection is pinged (HTTP/2 `PING`). A core that vanishes without closing
/// its connection (a network failure) would otherwise keep its instance, and the settings and
/// secrets in it, in the plugin's memory for good.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// How long a ping may go unanswered before the connection is closed.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Serves the connections from `incoming` until `ended` completes, each in its own server built by
/// `build`, every call checked by `check`. The data directory of a connection is deleted when it
/// closes, and those a crash left behind when the plugin starts. Connections still open when the
/// plugin stops get [`DRAIN_TIMEOUT`].
pub(super) async fn serve<IO>(
    data_dir: PathBuf,
    build: BuildPerConnection,
    check: RequireBearer,
    incoming: impl Stream<Item = io::Result<IO>> + Send + 'static,
    ended: impl Future<Output = ()>,
) -> io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
{
    let root = data_dir.join(CONNECTIONS_DIR);
    match std::fs::remove_dir_all(&root) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    create_private_dir(&root)?;

    let stop = CancellationToken::new();
    let mut connections = JoinSet::new();
    let mut incoming = std::pin::pin!(incoming);
    let mut ended = std::pin::pin!(ended);
    let mut next_id = 1_u64;
    let outcome = loop {
        tokio::select! {
            () = &mut ended => break Ok(()),
            accepted = incoming.next() => match accepted {
                Some(Ok(io)) => {
                    let id = next_id;
                    next_id += 1;
                    let span = tracing::info_span!("connection", id);
                    connections.spawn(
                        serve_connection(
                            io,
                            root.join(id.to_string()),
                            build.clone(),
                            check.clone(),
                            stop.clone(),
                        )
                        .instrument(span),
                    );
                }
                Some(Err(e)) => tracing::warn!("cannot accept a connection: {e}"),
                None => break Err(io::Error::other("the listener stopped by itself")),
            },
            Some(joined) = connections.join_next() => {
                if let Err(e) = joined {
                    tracing::error!("a connection's task failed: {e}");
                }
            }
        }
    };
    tracing::info!("shutting down");
    stop.cancel();
    // Each connection ends its own server within `DRAIN_TIMEOUT`.
    while let Some(joined) = connections.join_next().await {
        if let Err(e) = joined {
            tracing::error!("a connection's task failed: {e}");
        }
    }
    outcome
}

/// Serves one connection until it closes or `plugin_stop` is cancelled, then deletes its data
/// directory.
async fn serve_connection<IO>(
    io: IO,
    dir: PathBuf,
    build: BuildPerConnection,
    check: RequireBearer,
    plugin_stop: CancellationToken,
) where
    IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
{
    if let Err(e) = run_connection(io, &dir, build, check, plugin_stop).await {
        tracing::warn!("the connection ended with an error: {e}");
    }
    match tokio::fs::remove_dir_all(&dir).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            tracing::warn!(path = %dir.display(), "cannot delete a closed connection's state: {e}");
        }
        _ => {}
    }
    tracing::info!("the connection closed");
}

async fn run_connection<IO>(
    io: IO,
    dir: &Path,
    build: BuildPerConnection,
    check: RequireBearer,
    plugin_stop: CancellationToken,
) -> io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
{
    let closed = CancellationToken::new();
    let io = Tracked {
        io,
        _closed: closed.clone().drop_guard(),
    };
    create_private_dir(dir)?;
    // Cancelled when this connection ends, whatever the reason: it ends the component's tasks and
    // streams.
    let shutdown = plugin_stop.child_token();
    let services = Services::open(
        dir.to_owned(),
        OnShutdown::Detach,
        shutdown.clone(),
        |context| build(context),
    )
    .await
    .map_err(io::Error::other)?;

    let stop = CancellationToken::new();
    // The one connection, then a stream that stays open: the end of `incoming` would end the
    // server.
    let incoming = stream::iter([Ok::<_, io::Error>(io)]).chain(stream::pending());
    let mut server = tokio::spawn(
        Server::builder()
            .http2_keepalive_interval(Some(KEEPALIVE_INTERVAL))
            .http2_keepalive_timeout(Some(KEEPALIVE_TIMEOUT))
            .layer(InterceptorLayer::new(check))
            .add_routes(services.routes)
            .serve_with_incoming_shutdown(incoming, stop.clone().cancelled_owned()),
    );
    let finished = tokio::select! {
        () = closed.cancelled() => None,
        () = shutdown.cancelled() => None,
        result = &mut server => Some(result),
    };
    shutdown.cancel();
    stop.cancel();
    match finished {
        Some(result) => Err(io::Error::other(serve_error(result))),
        None => {
            if tokio::time::timeout(DRAIN_TIMEOUT, &mut server)
                .await
                .is_err()
            {
                tracing::warn!("calls still open after {DRAIN_TIMEOUT:?}; closing anyway");
                server.abort();
            }
            Ok(())
        }
    }
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// A connection that cancels a token when it's dropped, which hyper does when the HTTP/2
/// connection ends for any reason.
struct Tracked<IO> {
    io: IO,
    _closed: DropGuard,
}

impl<IO: Connected> Connected for Tracked<IO> {
    type ConnectInfo = IO::ConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.io.connect_info()
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for Tracked<IO> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for Tracked<IO> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

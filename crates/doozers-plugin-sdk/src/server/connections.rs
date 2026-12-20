//! A remote channel plugin's connections: each connection from a core gets a gRPC server of its
//! own, with its own channel and event stream (PLAN section 7.6).
//!
//! A core opens one connection per channel instance and sends it the instance's `Configure`. The
//! channel built from it belongs to that connection, and ends with it: the connection closing (or
//! the plugin stopping) cancels the channel's tasks and drops it. The instance's state doesn't end
//! with the connection. `Configure` opens it in the directory the instance's key names
//! ([`super::instances`]), so the next connection of the instance finds the events the core hadn't
//! acked, and a newer connection for the key takes it over from an older one. Nothing is visible
//! across instances: one connection can't fetch another's blobs, and one connection's event
//! backlog never holds up another's stream. Until a connection configures, it has no state at all.

use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures::stream::{self, Stream, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::task::JoinSet;
use tokio_util::sync::{CancellationToken, DropGuard};
use tonic::service::InterceptorLayer;
use tonic::transport::Server;
use tonic::transport::server::Connected;
use tracing::Instrument as _;

use super::instances::{Instances, SWEEP_EVERY};
use super::{BuildPerConnection, DRAIN_TIMEOUT, Services, serve_error};
use crate::auth::RequireBearer;

/// How often an idle connection is pinged (HTTP/2 `PING`). A core that vanishes without closing
/// its connection (a network failure) would otherwise keep its instance, and the settings and
/// secrets in it, in the plugin's memory for good.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// How long a ping may go unanswered before the connection is closed.
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Serves the connections from `incoming` until `ended` completes, each in its own server built by
/// `build`, every call checked by `check`. The data directories of connections that sent no key,
/// which a crash left behind, are deleted when the plugin starts, and the state of instances
/// nothing has used for a long time once a day. Connections still open when the plugin stops get
/// [`DRAIN_TIMEOUT`].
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
    let instances = Instances::open(data_dir)?;
    match instances.leftovers() {
        Ok(found) if !found.is_empty() => {
            let found: Vec<_> = found
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            tracing::warn!(
                "the data directory holds state from before instances were kept in instances/: {}. \
                 It isn't used. Delete it when nothing needs it.",
                found.join(", ")
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("cannot look for state from an earlier version: {e}"),
    }

    let stop = CancellationToken::new();
    let mut connections = JoinSet::new();
    let mut incoming = std::pin::pin!(incoming);
    let mut ended = std::pin::pin!(ended);
    let mut sweep = tokio::time::interval(SWEEP_EVERY);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
                            id,
                            Arc::clone(&instances),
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
            _ = sweep.tick() => {
                let instances = Arc::clone(&instances);
                tokio::task::spawn_blocking(move || instances.sweep(SystemTime::now()));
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

/// Serves one connection until it closes, a newer connection takes its instance, or `plugin_stop`
/// is cancelled, then ends its channel.
async fn serve_connection<IO>(
    io: IO,
    id: u64,
    instances: Arc<Instances>,
    build: BuildPerConnection,
    check: RequireBearer,
    plugin_stop: CancellationToken,
) where
    IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
{
    if let Err(e) = run_connection(io, id, instances, build, check, plugin_stop).await {
        tracing::warn!("the connection ended with an error: {e}");
    }
    tracing::info!("the connection closed");
}

async fn run_connection<IO>(
    io: IO,
    id: u64,
    instances: Arc<Instances>,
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
    // Cancelled when this connection ends, whatever the reason: it ends the channel's tasks and
    // streams.
    let shutdown = plugin_stop.child_token();
    let taken_over = CancellationToken::new();
    let services =
        Services::open_connection(&build, id, instances, shutdown.clone(), taken_over.clone())
            .await;
    let kind = Arc::clone(&services.kind);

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
        () = taken_over.cancelled() => {
            tracing::info!("a newer connection took this one's instance; closing");
            None
        }
        result = &mut server => Some(result),
    };
    shutdown.cancel();
    stop.cancel();
    let outcome = match finished {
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
    };
    // The channel's tasks are cancelled; what's left is waiting for them, and only then letting go
    // of the instance's state to the next connection.
    kind.ended().await;
    outcome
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

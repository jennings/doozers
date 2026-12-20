//! What the `Remote*` adapters that send blobs to a plugin do the same way: turning a failed call
//! into a component error, and uploading an outbound blob with `PutBlob` (PLAN section 8.3).

use std::io;
use std::sync::{Arc, Mutex};

use doozers_proto::MAX_BLOB_CHUNK_SIZE;
use doozers_proto::plugin::v1::{BlobChunk, PutBlobRequest, blob_chunk};
use doozers_proto::types::v1::BlobRef;
use doozers_store::{BlobReader, BlobStore};
use doozers_types::{Error, MediaRef, Result};
use futures::stream::{self, Stream, StreamExt as _};
use tokio::io::AsyncReadExt as _;
use tonic::{Code, Status};
use tracing::Instrument as _;

use super::{PluginConnection, Secrets, lock};

/// A failed call as a component error, its message scrubbed of `secrets`: `UNAVAILABLE` stays
/// [`Error::Unavailable`] (the caller retries it), and so do `CANCELLED`, `UNKNOWN`, and
/// `DEADLINE_EXCEEDED`, which a call gets when the plugin dies or drains for a restart mid-call.
/// A channel plugin's own generic errors (`Error::Other`) are sent as `UNKNOWN` (`status_from_error`
/// in the SDK), so those are retryable too. A provider plugin's own generic errors are sent as
/// `INTERNAL` (`provider_status`), which is [`Error::Other`] and isn't retryable. `INVALID_ARGUMENT`
/// is [`Error::InvalidRequest`], `NOT_FOUND` is [`Error::NotFound`].
pub(super) fn rpc_error(secrets: &Secrets, call: &str, status: &Status) -> Error {
    let message = secrets.scrub(status.message());
    match status.code() {
        Code::Unavailable => Error::unavailable(format!("{call}: {message}")),
        code @ (Code::Cancelled | Code::Unknown | Code::DeadlineExceeded) => {
            Error::unavailable(format!("{call} failed: {code:?}: {message}"))
        }
        Code::InvalidArgument => Error::InvalidRequest(format!("{call}: {message}")),
        Code::NotFound => Error::NotFound(format!("{call}: {message}")),
        code => Error::other(format!("{call} failed: {code:?}: {message}")),
    }
}

/// Uploads one outbound attachment with `PutBlob` and returns the plugin's handle. The header
/// carries the core's id (the content's SHA-256), so a plugin can check the bytes.
pub(super) async fn put_blob(
    connection: &PluginConnection,
    blobs: &BlobStore,
    secrets: &Secrets,
    span: &tracing::Span,
    media: MediaRef,
) -> Result<BlobRef> {
    let blob = blobs
        .get(&media.id)
        .await
        .map_err(|e| Error::other(format!("cannot read attachment {}: {e}", media.id)))?
        .ok_or_else(|| Error::NotFound(format!("attachment {} is not stored", media.id)))?;
    let header = PutBlobRequest {
        chunk: Some(BlobChunk {
            part: Some(blob_chunk::Part::Header(BlobRef {
                id: media.id.to_string(),
                media_type: media.media_type,
                size: blob.media.size,
                name: media.name,
            })),
        }),
    };
    let read_error = Arc::new(Mutex::new(None));
    let requests =
        stream::once(async move { header }).chain(put_chunks(blob.reader, Arc::clone(&read_error)));
    let response = connection
        .plugin()
        .put_blob(requests)
        .instrument(span.clone())
        .await;
    // A read failure (a damaged blob) cut the upload short; it is the real cause.
    if let Some(error) = lock(&read_error).take() {
        return Err(Error::other(format!(
            "cannot read attachment {}: {error}",
            media.id
        )));
    }
    response
        .map_err(|status| rpc_error(secrets, "PutBlob", &status))?
        .into_inner()
        .blob
        .ok_or_else(|| Error::other("the plugin's PutBlob returned no handle"))
}

/// `blob`'s data as `PutBlob` chunks of at most [`MAX_BLOB_CHUNK_SIZE`] bytes. A read error ends
/// the stream early (so the plugin refuses the short upload) and is kept in `error`.
fn put_chunks(
    reader: BlobReader,
    error: Arc<Mutex<Option<io::Error>>>,
) -> impl Stream<Item = PutBlobRequest> + Send + 'static {
    stream::unfold(Some(reader), move |reader| {
        let error = Arc::clone(&error);
        async move {
            let mut reader = reader?;
            let mut data = Vec::with_capacity(MAX_BLOB_CHUNK_SIZE);
            let limit = u64::try_from(MAX_BLOB_CHUNK_SIZE).expect("fits in u64");
            match (&mut reader).take(limit).read_to_end(&mut data).await {
                Ok(0) => None,
                Ok(_) => Some((
                    PutBlobRequest {
                        chunk: Some(BlobChunk {
                            part: Some(blob_chunk::Part::Data(data)),
                        }),
                    },
                    Some(reader),
                )),
                Err(e) => {
                    *lock(&error) = Some(e);
                    None
                }
            }
        }
    })
}

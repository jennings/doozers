//! The `RemoteProvider` adapter (PLAN sections 4.1 and 8.4): a plugin's `ProviderService` as a
//! [`Provider`].
//!
//! A completion first uploads the blobs its request names, each with `PutBlob` (PLAN section 8.3),
//! then sends `Complete` with the plugin's handles in place of the core's ids
//! ([`replace_media`]). The plugin keeps the blobs until the call ends, so the adapter doesn't
//! release them. Each completion holds one of the instance's permits until its response stream is
//! dropped, and has one deadline from the call to the end of the stream. A completion that fails or
//! runs out of time in a way that may pass (`UNAVAILABLE`, a timeout, a plugin that restarts or
//! dies mid-call) is [retryable](Error::is_retryable) ([`upload::rpc_error`]).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use doozers_plugin_sdk::convert::provider::{
    event_from_proto, model_from_proto, replace_media, request_media, request_to_proto,
};
use doozers_proto::provider::v1::{CompleteResponse, ListModelsRequest};
use doozers_store::BlobStore;
use doozers_types::{
    CompletionEvent, CompletionRequest, Error, MediaId, ModelInfo, Provider, Result,
};
use futures::stream::{self, BoxStream, StreamExt as _};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tonic::Streaming;
use tracing::{Instrument as _, debug};

use super::{LaunchedPlugin, PluginConnection, RemotePlugin, Secrets, upload};
use crate::config::{DEFAULT_COMPLETE_CONCURRENCY, DEFAULT_COMPLETE_DEADLINE, InstanceName};

/// How long a `ListModels` call may take.
pub const LIST_MODELS_TIMEOUT: Duration = Duration::from_secs(30);

/// The limits on the completions one provider instance makes through its plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderLimits {
    /// How long one completion may take, from the call (its uploads included) to the end of its
    /// response stream.
    pub deadline: Duration,
    /// How many completions are open at once.
    pub concurrency: usize,
}

impl Default for ProviderLimits {
    /// [`DEFAULT_COMPLETE_DEADLINE`] and [`DEFAULT_COMPLETE_CONCURRENCY`].
    fn default() -> Self {
        Self {
            deadline: DEFAULT_COMPLETE_DEADLINE,
            concurrency: DEFAULT_COMPLETE_CONCURRENCY as usize,
        }
    }
}

/// A plugin's provider service as a [`Provider`]. One per launch: a restarted plugin gets a new
/// one.
#[derive(Clone)]
pub struct RemoteProvider {
    shared: Arc<Shared>,
}

impl fmt::Debug for RemoteProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteProvider")
            .field("instance", &self.shared.instance)
            .finish_non_exhaustive()
    }
}

/// What the provider and its response streams share.
struct Shared {
    instance: InstanceName,
    connection: PluginConnection,
    blobs: BlobStore,
    deadline: Duration,
    /// Permits for the completions that may be open at once.
    permits: Arc<Semaphore>,
    secrets: Secrets,
    span: tracing::Span,
}

impl RemoteProvider {
    /// The provider of `plugin`, uploading the media of a request from `blobs`.
    pub fn new(plugin: &LaunchedPlugin, blobs: BlobStore, limits: ProviderLimits) -> Self {
        Self::from_parts(
            &plugin.instance,
            &plugin.connection,
            Secrets::new(Arc::clone(&plugin.secrets)),
            &plugin.span,
            blobs,
            limits,
        )
    }

    /// [`RemoteProvider::new`] for a remote plugin.
    pub fn from_remote(plugin: &RemotePlugin, blobs: BlobStore, limits: ProviderLimits) -> Self {
        Self::from_parts(
            &plugin.instance,
            &plugin.connection,
            plugin.secrets.clone(),
            &plugin.span,
            blobs,
            limits,
        )
    }

    /// [`RemoteProvider::new`] from parts.
    pub(super) fn from_parts(
        instance: &InstanceName,
        connection: &PluginConnection,
        secrets: Secrets,
        span: &tracing::Span,
        blobs: BlobStore,
        limits: ProviderLimits,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                instance: instance.clone(),
                connection: connection.clone(),
                blobs,
                deadline: limits.deadline,
                permits: Arc::new(Semaphore::new(limits.concurrency.max(1))),
                secrets,
                span: span.clone(),
            }),
        }
    }
}

impl Shared {
    /// A failed call as a component error, its message scrubbed ([`upload::rpc_error`]).
    fn rpc_error(&self, call: &str, status: &tonic::Status) -> Error {
        upload::rpc_error(&self.secrets, call, status)
    }

    /// Uploads the media of `request` and sends `Complete`.
    async fn start(&self, request: CompletionRequest) -> Result<Streaming<CompleteResponse>> {
        let mut handles = HashMap::<MediaId, _>::new();
        for media in request_media(&request) {
            let id = media.id.clone();
            let handle = upload::put_blob(
                &self.connection,
                &self.blobs,
                &self.secrets,
                &self.span,
                media,
            )
            .await?;
            handles.insert(id, handle);
        }
        let mut wire = request_to_proto(request)?;
        replace_media(&mut wire, &handles)?;
        let response = self
            .connection
            .provider()
            .complete(wire)
            .instrument(self.span.clone())
            .await
            .map_err(|status| self.rpc_error("Complete", &status))?;
        Ok(response.into_inner())
    }
}

#[async_trait]
impl Provider for RemoteProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let shared = &self.shared;
        let mut client = shared.connection.provider();
        let call = client
            .list_models(ListModelsRequest {})
            .instrument(shared.span.clone());
        let response = tokio::time::timeout(LIST_MODELS_TIMEOUT, call)
            .await
            .map_err(|_| {
                Error::unavailable(format!(
                    "ListModels: no answer within {LIST_MODELS_TIMEOUT:?}"
                ))
            })?
            .map_err(|status| shared.rpc_error("ListModels", &status))?;
        response
            .into_inner()
            .models
            .into_iter()
            .map(model_from_proto)
            .collect()
    }

    async fn complete(
        &self,
        req: CompletionRequest,
    ) -> Result<BoxStream<'static, Result<CompletionEvent>>> {
        let shared = Arc::clone(&self.shared);
        // The instance's own limit, so one that is slow doesn't take the others' completions. The
        // wait counts against the deadline too.
        let end = Instant::now() + shared.deadline;
        let permit = tokio::time::timeout_at(end, Arc::clone(&shared.permits).acquire_owned())
            .await
            .map_err(|_| expired(&shared))?
            .map_err(|_| Error::unavailable("the plugin's provider is closed"))?;
        let started = tokio::time::timeout_at(end, shared.start(req))
            .await
            .map_err(|_| expired(&shared))??;
        debug!(instance = %shared.instance, "completion started");
        let response = Response {
            shared,
            events: started,
            end,
            done: false,
            _permit: permit,
        };
        Ok(stream::unfold(response, |mut response| async move {
            let item = response.next().await?;
            Some((item, response))
        })
        .boxed())
    }
}

/// The error of a completion that didn't end within its deadline: unavailable.
fn expired(shared: &Shared) -> Error {
    Error::unavailable(format!("Complete: no answer within {:?}", shared.deadline))
}

/// One `Complete` response stream, which holds its completion's permit until it is dropped.
struct Response {
    shared: Arc<Shared>,
    events: Streaming<CompleteResponse>,
    /// When the completion runs out of time.
    end: Instant,
    done: bool,
    _permit: OwnedSemaphorePermit,
}

impl Response {
    /// The next event, an error that ends the stream, or `None` once the plugin has ended it.
    async fn next(&mut self) -> Option<Result<CompletionEvent>> {
        if self.done {
            return None;
        }
        let span = self.shared.span.clone();
        let item = tokio::time::timeout_at(self.end, self.events.message())
            .instrument(span)
            .await;
        let item = match item {
            Err(_) => Some(Err(expired(&self.shared))),
            Ok(Ok(Some(response))) => Some(event_from_proto(response).map_err(|error| {
                Error::other(format!(
                    "the plugin's Complete sent an invalid event: {}",
                    self.shared.secrets.scrub(&error.to_string())
                ))
            })),
            Ok(Ok(None)) => None,
            Ok(Err(status)) => Some(Err(self.shared.rpc_error("Complete", &status))),
        };
        if matches!(item, None | Some(Err(_))) {
            self.done = true;
        }
        item
    }
}

#[cfg(test)]
mod tests;

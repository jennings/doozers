//! Users' sign-ins to the toolset instances that sign each user in (`auth_method = "oauth"` of an
//! `mcp` instance): [`SignIns`].
//!
//! A sign-in has two halves. The first discovers the server's authorization server and makes the
//! URL to send the user to; it is remembered, by its `state`, for [`SIGN_IN_TTL`]. The second gets
//! the code back from the user's browser, exchanges it for tokens, and stores them in the user's
//! own space of the secret store, at `users/<user>/instances/<id>/oauth-token`. Either half may
//! wait on the network, so neither holds the instance manager's lock.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use doozers_types::{Timestamp, UserId};
use tracing::info;

use super::credentials;
use super::host::ToolsetHost;
use super::instances::ToolsetInstanceHost;
use super::oauth::{OAuthContext, SignIn};
use crate::config::{Auth, InstanceName, MCP_TOOLSET, ToolsetTransport};
use crate::instances::{InstanceError, InstanceManager, InstanceStatus};
use crate::registry::Registry;
use crate::secrets::{SecretError, SecretProvider};

/// How long a started sign-in waits for the user to come back.
pub const SIGN_IN_TTL: Duration = Duration::from_secs(10 * 60);

/// Sign-ins one user may have waiting at once; their oldest is dropped beyond it, so no user can
/// push out another's.
const MAX_PENDING_PER_USER: usize = 4;

/// Sign-ins waiting at once, across all users; the oldest is dropped beyond it.
const MAX_PENDING: usize = 256;

/// Why a sign-in step failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SignInError {
    /// No running instance has the name, or it doesn't exist.
    #[error("there is no such MCP server")]
    NotFound,
    /// The sign-in can't proceed, and why, for the user.
    #[error("{0}")]
    SignIn(String),
    /// The secret store failed.
    #[error("cannot keep the sign-in: {0}")]
    Secrets(#[from] SecretError),
    /// The instances couldn't be read.
    #[error("cannot read the MCP servers: {0}")]
    Instances(InstanceError),
}

impl From<InstanceError> for SignInError {
    fn from(error: InstanceError) -> Self {
        match error {
            InstanceError::NotFound => Self::NotFound,
            error => Self::Instances(error),
        }
    }
}

/// A started sign-in.
struct Pending {
    owner: Option<UserId>,
    user: UserId,
    toolset: String,
    sign_in: Arc<SignIn>,
    started: Instant,
}

/// A toolset instance that signs each user in, as one user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignInView {
    /// The instance's name.
    pub name: String,
    /// When the user's tokens were last stored (signing in, or a refresh), if they are signed in.
    pub signed_in: Option<Timestamp>,
    /// Why the instance can't be used at all, if it can't: it is disabled.
    pub failure: Option<String>,
}

/// The sign-ins of the toolset instances: who is signed in to which, and the two halves of a
/// sign-in.
pub struct SignIns {
    manager: Arc<InstanceManager<ToolsetInstanceHost>>,
    registry: Arc<Registry>,
    secrets: Arc<dyn SecretProvider>,
    host: Arc<ToolsetHost>,
    oauth: OAuthContext,
    pending: Mutex<BTreeMap<String, Pending>>,
}

impl std::fmt::Debug for SignIns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignIns").finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SignIns {
    /// The sign-ins of the instances `manager` keeps. A sign-in or a sign-out restarts the
    /// instance in `host`, so it lists its tools over a signed-in user's connection.
    pub fn new(
        manager: Arc<InstanceManager<ToolsetInstanceHost>>,
        registry: Arc<Registry>,
        secrets: Arc<dyn SecretProvider>,
        host: Arc<ToolsetHost>,
    ) -> Arc<Self> {
        Arc::new(Self {
            manager,
            registry,
            oauth: OAuthContext::new(secrets.clone()),
            secrets,
            host,
            pending: Mutex::default(),
        })
    }

    /// The global toolset instances that sign each user in ([`sign_ins_of`](Self::sign_ins_of)).
    ///
    /// # Errors
    ///
    /// [`SignInError::Instances`] or [`SignInError::Secrets`].
    pub async fn sign_ins(&self, user: &UserId) -> Result<Vec<SignInView>, SignInError> {
        self.sign_ins_of(None, user).await
    }

    /// [`begin_sign_in_of`](Self::begin_sign_in_of) for a global instance.
    ///
    /// # Errors
    ///
    /// As [`begin_sign_in_of`](Self::begin_sign_in_of).
    pub async fn begin_sign_in(
        &self,
        name: &str,
        user: &UserId,
        redirect_uri: &(dyn Fn(&str) -> String + Sync),
    ) -> Result<String, SignInError> {
        self.begin_sign_in_of(None, name, user, redirect_uri).await
    }

    /// [`finish_sign_in_of`](Self::finish_sign_in_of) for a global instance.
    ///
    /// # Errors
    ///
    /// As [`finish_sign_in_of`](Self::finish_sign_in_of).
    pub async fn finish_sign_in(
        &self,
        name: &str,
        user: &UserId,
        state: &str,
        code: &str,
        issuer: Option<&str>,
    ) -> Result<String, SignInError> {
        self.finish_sign_in_of(None, name, user, state, code, issuer)
            .await
    }

    /// [`sign_out_of`](Self::sign_out_of) for a global instance.
    ///
    /// # Errors
    ///
    /// As [`sign_out_of`](Self::sign_out_of).
    pub async fn sign_out(&self, name: &str, user: &UserId) -> Result<String, SignInError> {
        self.sign_out_of(None, name, user).await
    }

    /// The toolset instances that `owner` owns (`None`: the global ones) that sign each user in,
    /// ordered by name ignoring case, and whether `user` is signed in to each.
    ///
    /// # Errors
    ///
    /// [`SignInError::Instances`] or [`SignInError::Secrets`].
    pub async fn sign_ins_of(
        &self,
        owner: Option<&UserId>,
        user: &UserId,
    ) -> Result<Vec<SignInView>, SignInError> {
        let mut views = Vec::new();
        let listed = match owner {
            None => self.manager.list().await?,
            Some(owner) => self.manager.owned_by(owner).list().await?,
        };
        for view in listed {
            let oauth = view.plugin.eq_ignore_ascii_case(MCP_TOOLSET)
                && view.settings.get("auth_method").and_then(|m| m.as_str()) == Some("oauth");
            if !oauth {
                continue;
            }
            let signed_in = match credentials::user_token_path(user, view.id) {
                Ok(path) => self
                    .secrets
                    .metadata(&path)
                    .await?
                    .map(|metadata| metadata.updated_at),
                Err(_) => None,
            };
            views.push(SignInView {
                failure: match view.status {
                    InstanceStatus::Disabled(reason) => Some(reason),
                    _ => None,
                },
                name: view.name,
                signed_in,
            });
        }
        Ok(views)
    }

    /// Starts `user`'s sign-in to the running instance `name` that `owner` owns (`None`: a global
    /// one), coming back to `redirect_uri` of
    /// the instance's name. Each instance has a callback of its own, so a code from another
    /// instance's authorization server can't be finished as this one's (a mix-up). Returns the
    /// authorization server's URL to send the user's browser to.
    ///
    /// # Errors
    ///
    /// [`SignInError::NotFound`] if no running instance has the name; [`SignInError::SignIn`] if
    /// it doesn't sign users in, or the sign-in can't start.
    pub async fn begin_sign_in_of(
        &self,
        owner: Option<&UserId>,
        name: &str,
        user: &UserId,
        redirect_uri: &(dyn Fn(&str) -> String + Sync),
    ) -> Result<String, SignInError> {
        let (id, instance, url, addresses, oauth) = {
            let config = self.registry.config();
            let instance = config
                .toolsets
                .values()
                .chain(config.user_toolsets.values())
                .find(|instance| {
                    instance.owner.as_ref() == owner
                        && instance.name.as_str().eq_ignore_ascii_case(name)
                })
                .ok_or(SignInError::NotFound)?;
            let ToolsetTransport::Http(remote) = &instance.transport else {
                return Err(not_signing_in(&instance.name));
            };
            let Some(Auth::UserOAuth(oauth)) = &remote.auth else {
                return Err(not_signing_in(&instance.name));
            };
            (
                instance.id,
                instance.name.clone(),
                remote.url.clone(),
                instance.addresses.clone(),
                (**oauth).clone(),
            )
        };
        let sign_in = self
            .oauth
            .begin_sign_in(
                id,
                &url,
                &addresses,
                &oauth,
                user,
                &redirect_uri(instance.as_str()),
            )
            .await
            .map_err(SignInError::SignIn)?;
        let url = sign_in.url().to_owned();
        let mut pending = lock(&self.pending);
        pending.retain(|_, waiting| waiting.started.elapsed() < SIGN_IN_TTL);
        let oldest = |pending: &BTreeMap<String, Pending>, mine: bool| {
            pending
                .iter()
                .filter(|(_, waiting)| !mine || waiting.user == *user)
                .min_by_key(|(_, waiting)| waiting.started)
                .map(|(state, _)| state.clone())
        };
        while pending
            .values()
            .filter(|waiting| waiting.user == *user)
            .count()
            >= MAX_PENDING_PER_USER
            && let Some(state) = oldest(&pending, true)
        {
            pending.remove(&state);
        }
        while pending.len() >= MAX_PENDING
            && let Some(state) = oldest(&pending, false)
        {
            pending.remove(&state);
        }
        pending.insert(
            sign_in.state().to_owned(),
            Pending {
                owner: owner.cloned(),
                user: user.clone(),
                toolset: instance.to_string(),
                sign_in: Arc::new(sign_in),
                started: Instant::now(),
            },
        );
        Ok(url)
    }

    /// Finishes the sign-in that `state` names with the `code` the authorization server sent back
    /// to the callback of the instance `name` (and its `iss`, if any): stores `user`'s tokens and
    /// restarts the instance, so it lists its tools over a signed-in user's connection. Returns
    /// the instance's name.
    ///
    /// # Errors
    ///
    /// [`SignInError::SignIn`] if no sign-in of `user` to `name` waits under `state` (it expired,
    /// was finished, is another user's, or is another instance's), or the server refused the code.
    /// A sign-in that came back to another instance's callback is dropped.
    pub async fn finish_sign_in_of(
        &self,
        owner: Option<&UserId>,
        name: &str,
        user: &UserId,
        state: &str,
        code: &str,
        issuer: Option<&str>,
    ) -> Result<String, SignInError> {
        let waiting = {
            let mut pending = lock(&self.pending);
            match pending.remove(state) {
                Some(waiting)
                    if waiting.user == *user && waiting.started.elapsed() < SIGN_IN_TTL =>
                {
                    waiting
                }
                Some(other) if other.user != *user => {
                    // Someone else's: leave it for them.
                    pending.insert(state.to_owned(), other);
                    return Err(expired());
                }
                _ => return Err(expired()),
            }
        };
        if waiting.owner.as_ref() != owner || !waiting.toolset.eq_ignore_ascii_case(name) {
            return Err(SignInError::SignIn(format!(
                "this sign-in was for `{}`, but came back to the callback of `{name}`; start it \
                 again",
                waiting.toolset
            )));
        }
        waiting
            .sign_in
            .finish(code, issuer)
            .await
            .map_err(SignInError::SignIn)?;
        info!(toolset = %waiting.toolset, %user, "signed in to a toolset");
        self.restart(owner, &waiting.toolset);
        Ok(waiting.toolset)
    }

    /// Signs `user` out of the instance `name` that `owner` owns (`None`: a global one): deletes
    /// their tokens, and restarts the instance, which drops their connection. Returns the
    /// instance's name.
    ///
    /// # Errors
    ///
    /// [`SignInError::NotFound`] if no instance has the name; [`SignInError::Secrets`].
    pub async fn sign_out_of(
        &self,
        owner: Option<&UserId>,
        name: &str,
        user: &UserId,
    ) -> Result<String, SignInError> {
        let view = self.get(owner, name).await?;
        let path = credentials::user_token_path(user, view.id).map_err(SignInError::SignIn)?;
        if self.secrets.delete(&path).await? {
            info!(toolset = %view.name, %user, "signed out of a toolset");
            self.restart(owner, &view.name);
        }
        Ok(view.name)
    }

    /// The instance `name` that `owner` owns (`None`: a global one), as the manager has it.
    async fn get(
        &self,
        owner: Option<&UserId>,
        name: &str,
    ) -> Result<crate::instances::InstanceView, InstanceError> {
        match owner {
            None => self.manager.get(name).await,
            Some(owner) => self.manager.owned_by(owner).get(name).await,
        }
    }

    /// Restarts the instance `name` that `owner` owns, so it lists its tools over the signed-in
    /// users' connections.
    fn restart(&self, owner: Option<&UserId>, name: &str) {
        if let Ok(name) = InstanceName::new(name) {
            self.host.restart_of(owner, &name);
        }
    }
}

fn not_signing_in(name: &InstanceName) -> SignInError {
    SignInError::SignIn(format!(
        "the MCP server `{name}` doesn't sign users in: its authentication isn't OAuth"
    ))
}

fn expired() -> SignInError {
    SignInError::SignIn("this sign-in has expired or was already used; start it again".to_owned())
}

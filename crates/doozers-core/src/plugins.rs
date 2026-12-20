//! Remote-plugin connection credentials (PLAN sections 7.6 and 7.7): how the core authenticates to
//! a channel or environment plugin that someone else runs.
//!
//! `doozers.toml` says where a remote plugin is (`address`) and nothing about how to reach it. The
//! auth method, the bearer token, or the OAuth client credentials (client id, token URL, scopes,
//! client secret) are set on the plugin's page in the web UI. The settings the core owns are a row
//! in `plugins` ([`doozers_store::Store::plugin_set`]), and the secret values are in the secret
//! store at `plugins/<kind>/<name>/bearer-token` and `plugins/<kind>/<name>/oauth-client-secret`
//! (`<name>` in lower case: plugin names are unique ignoring case). Values are write-only: no
//! method here returns one to a page, a form says only whether one is set, and a blank value
//! keeps what is stored.
//!
//! A remote plugin with no row, or whose credentials are missing, has none yet: the plugin host
//! doesn't connect to it ([`ConnectionError::NeedsCredentials`]). A change to a plugin's
//! credentials makes the host reconnect it ([`Plugins::reconnect_through`]).
//!
//! The `auth` of the `doozers.toml` tables is imported once, on the first start ([`Plugins::open`]):
//! each remote plugin's table becomes a row, and its credentials become secrets. A table without
//! `auth` imports as "no authentication", which is what it did before, but only when upgrading an
//! existing install: on a fresh one it has no credentials yet. After that `auth` is
//! ignored, and [`Plugins::ignored_auth`] lists what is left of it, for a warning at every start.

use std::fmt;
use std::sync::{Arc, OnceLock, Weak};

use doozers_store::{NewPlugin, Store, StoredPlugin};
use doozers_types::{Kind, Timestamp, UserId};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tonic::metadata::{Ascii, MetadataValue};
use tracing::info;

use crate::admin::PluginControl;
use crate::config::parse_remote_url;
use crate::config::{
    Auth, Config, LegacyAuth, OAuthClientCredentials, Plugin, PluginLocation, Secret,
};
use crate::secrets::{SecretError, SecretPath, SecretProvider};
use crate::sessions::Clock;

/// The leaf of a remote plugin's static bearer token.
const BEARER_TOKEN: &str = "bearer-token";

/// The leaf of a remote plugin's OAuth client secret.
const OAUTH_CLIENT_SECRET: &str = "oauth-client-secret";

/// The leaves of a plugin's secrets, under `plugins/<kind>/<name>/`.
pub(crate) const SECRET_LEAVES: [&str; 2] = [BEARER_TOKEN, OAUTH_CLIENT_SECRET];

/// How the core authenticates to a remote plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMethod {
    /// No credentials: for a plugin on a network something else protects.
    None,
    /// A static bearer token.
    Bearer,
    /// OAuth 2.0 client credentials.
    OAuth,
}

impl AuthMethod {
    /// The method as a form field spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            AuthMethod::None => "none",
            AuthMethod::Bearer => "bearer",
            AuthMethod::OAuth => "oauth",
        }
    }

    /// The method a form field's text spells, if any.
    pub fn parse(text: &str) -> Option<Self> {
        [Self::None, Self::Bearer, Self::OAuth]
            .into_iter()
            .find(|method| method.as_str() == text)
    }
}

/// What a `plugins` row holds, as JSON: the settings the core owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    auth: AuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oauth: Option<StoredOAuth>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredOAuth {
    token_url: String,
    client_id: String,
    #[serde(default)]
    scopes: Vec<String>,
}

/// A remote plugin's credentials as a page shows them. Never a secret value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionView {
    /// The method, or `None` if no credentials have been set yet.
    pub method: Option<AuthMethod>,
    /// The OAuth token URL, empty unless the method is OAuth.
    pub token_url: String,
    /// The OAuth client id, empty unless the method is OAuth.
    pub client_id: String,
    /// The OAuth scopes.
    pub scopes: Vec<String>,
    /// Whether a bearer token is stored.
    pub bearer_token_set: bool,
    /// Whether an OAuth client secret is stored.
    pub client_secret_set: bool,
    /// When the settings were last changed.
    pub updated_at: Option<Timestamp>,
}

impl ConnectionView {
    /// Whether the plugin lacks what it needs to connect: no method yet, or a method whose
    /// secret isn't stored.
    pub fn needs_credentials(&self) -> bool {
        match self.method {
            None => true,
            Some(AuthMethod::None) => false,
            Some(AuthMethod::Bearer) => !self.bearer_token_set,
            Some(AuthMethod::OAuth) => !self.client_secret_set,
        }
    }
}

/// A change to a remote plugin's credentials, as a form posts it.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionUpdate {
    /// The method to use from now on.
    pub method: AuthMethod,
    /// The bearer token to store. `None` keeps the stored one.
    pub bearer_token: Option<String>,
    /// The OAuth settings, for [`AuthMethod::OAuth`].
    pub oauth: Option<OAuthUpdate>,
}

/// The OAuth client credentials of a [`ConnectionUpdate`].
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthUpdate {
    /// The token endpoint: `https`, or `http` to this machine.
    pub token_url: String,
    /// The client id.
    pub client_id: String,
    /// The client secret to store. `None` keeps the stored one.
    pub client_secret: Option<String>,
    /// The scopes to request.
    pub scopes: Vec<String>,
}

impl ConnectionUpdate {
    /// An update to `method` that changes no secret and has no OAuth settings.
    pub fn new(method: AuthMethod) -> Self {
        Self {
            method,
            bearer_token: None,
            oauth: None,
        }
    }
}

// The values are secrets: `Debug` leaves them out.
impl fmt::Debug for ConnectionUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionUpdate")
            .field("method", &self.method)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("oauth", &self.oauth)
            .finish()
    }
}

impl fmt::Debug for OAuthUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthUpdate")
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Why the core has no credentials to connect to a remote plugin with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ConnectionError {
    /// None are set, or they can't be read: the plugin isn't connected until an admin sets them.
    /// The message says what to do and never quotes a credential.
    #[error("{0}")]
    NeedsCredentials(String),
    /// The database or the secret store failed: connecting may work later.
    #[error("cannot read the connection credentials: {0}")]
    Unavailable(String),
}

/// A change to credentials, or the import, failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PluginsError {
    /// There is no such remote plugin in `doozers.toml`: credentials are for a channel or an
    /// environment with an `address`.
    #[error("there is no remote {kind} plugin `{name}`")]
    NotRemote {
        /// The kind asked for.
        kind: Kind,
        /// The name asked for.
        name: String,
    },
    /// A value isn't valid. `field` is the form field it belongs to (`token_url`, `client_id`,
    /// `bearer_token`, `client_secret`, `scopes`), empty if none. The reason never quotes a
    /// credential.
    #[error("{reason}")]
    Invalid {
        /// The field.
        field: &'static str,
        /// What is wrong.
        reason: String,
    },
    /// The `auth` of a table of `doozers.toml` can't be imported. Fix or remove it.
    #[error("cannot import {key}: {reason}")]
    Import {
        /// `channel.mail.auth`.
        key: String,
        /// Why.
        reason: String,
    },
    /// The secret store failed.
    #[error(transparent)]
    Secrets(#[from] SecretError),
    /// The database failed.
    #[error(transparent)]
    Store(#[from] doozers_store::Error),
}

/// An `auth` still in `doozers.toml` after the import: ignored, and worth a warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredAuth {
    /// The plugin's kind.
    pub kind: Kind,
    /// The plugin's name.
    pub name: String,
    /// Where it is, `channel.mail.auth`.
    pub key: String,
}

impl fmt::Display for IgnoredAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "doozers.toml: {} is ignored: the credentials of a remote plugin are set in the web UI \
             (Admin → Plugins), and `auth` was imported on the first start",
            self.key
        )
    }
}

/// Remote plugins' connection credentials. Cheap to clone.
#[derive(Clone)]
pub struct Plugins {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    secrets: Arc<dyn SecretProvider>,
    config: Arc<Config>,
    clock: Arc<dyn Clock>,
    /// Reconnects a plugin whose credentials changed. Weak: the plugin host holds this.
    reconnect: OnceLock<Weak<dyn PluginControl>>,
    /// Held for each change, so the secrets and the row of one plugin change together.
    changing: Mutex<()>,
    /// What `auth` is left in `doozers.toml` after the import.
    ignored: Vec<IgnoredAuth>,
}

impl fmt::Debug for Plugins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Plugins").finish_non_exhaustive()
    }
}

/// `plugins/<kind>/<name>/<leaf>`, `<name>` in lower case.
///
/// # Errors
///
/// The reason, if `name` can't be a path segment (it starts with `-`).
pub(crate) fn secret_path(kind: Kind, name: &str, leaf: &str) -> Result<SecretPath, String> {
    SecretPath::new(format!(
        "plugins/{kind}/{}/{leaf}",
        name.to_ascii_lowercase()
    ))
    .map_err(|_| {
        format!(
            "the plugin `{name}` can't keep secrets: a name that starts with `-` can't name a \
             secret; rename its table in doozers.toml"
        )
    })
}

fn needs(what: &str) -> ConnectionError {
    ConnectionError::NeedsCredentials(format!(
        "needs connection credentials: {what}; set them on the plugin's page in the web UI \
         (Admin → Plugins)"
    ))
}

impl Plugins {
    /// Opens the credentials of the remote plugins `config` defines, importing the `auth` of
    /// their tables if that never happened: each becomes a `plugins` row and its secrets, and the
    /// import is recorded, so it never runs again ([`doozers_store::Store::plugins_import`]).
    /// Nothing is recorded if it fails.
    ///
    /// # Errors
    ///
    /// [`PluginsError::Import`] if the import is due and an `auth` can't be read (a reference to a
    /// secret that doesn't exist, a malformed table), or a database or secret store error.
    pub async fn open(
        store: Store,
        secrets: Arc<dyn SecretProvider>,
        config: Arc<Config>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, PluginsError> {
        let mut ignored = Vec::new();
        if store.plugins_imported().await? {
            ignored = config
                .legacy_plugin_auth
                .iter()
                .map(|((kind, name), legacy)| IgnoredAuth {
                    kind: *kind,
                    name: name.to_string(),
                    key: legacy.key.to_string(),
                })
                .collect();
        } else {
            // A table without `auth` connected with no authentication before credentials moved to
            // the web UI, so on an install that ran before, it imports as that. On a fresh install
            // it has no credentials yet, which the page and the status say. An existing install
            // has imported `[owner]` already: `Users::open`, which records that, runs after this.
            let upgrading = store.users_imported().await?;
            let mut rows = Vec::new();
            for plugin in config.plugins().iter().filter(|plugin| plugin.is_remote()) {
                let legacy = config
                    .legacy_plugin_auth
                    .get(&(plugin.kind, plugin.name.clone()));
                if legacy.is_none() && !upgrading {
                    continue;
                }
                rows.push(import_one(&*secrets, plugin, legacy).await?);
            }
            let count = store.plugins_import(rows, clock.now()).await?;
            if let Some(count) = count.filter(|count| *count > 0) {
                info!(
                    count,
                    "imported the connection credentials of the remote plugins in doozers.toml; \
                     they are set in the web UI from now on, so remove `auth` from the tables"
                );
            }
        }
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                secrets,
                config,
                clock,
                reconnect: OnceLock::new(),
                changing: Mutex::new(()),
                ignored,
            }),
        })
    }

    /// The `auth` keys `doozers.toml` still has, which are ignored: the import ran before this
    /// start. `doozers serve` logs a warning for each at every start.
    pub fn ignored_auth(&self) -> &[IgnoredAuth] {
        &self.inner.ignored
    }

    /// Makes a change to a plugin's credentials reconnect it through `control` (the plugin host).
    /// Held weakly. Only the first call counts.
    pub fn reconnect_through(&self, control: Weak<dyn PluginControl>) {
        let _ = self.inner.reconnect.set(control);
    }

    /// The remote plugin `name` of `kind` (any case), as `doozers.toml` defines it.
    fn remote(&self, kind: Kind, name: &str) -> Result<Plugin, PluginsError> {
        self.inner
            .config
            .plugins()
            .into_iter()
            .find(|plugin| {
                plugin.kind == kind
                    && plugin.is_remote()
                    && plugin.name.as_str().eq_ignore_ascii_case(name)
            })
            .ok_or_else(|| PluginsError::NotRemote {
                kind,
                name: name.to_owned(),
            })
    }

    /// The credentials the core connects to the remote plugin `name` of `kind` with: `None` for
    /// "no authentication", or the bearer token or OAuth client credentials from the secret store.
    ///
    /// # Errors
    ///
    /// [`ConnectionError::NeedsCredentials`] if none are set or a secret is missing or damaged,
    /// [`ConnectionError::Unavailable`] if the database or the secret store failed.
    pub async fn connection(
        &self,
        kind: Kind,
        name: &str,
    ) -> Result<Option<Auth>, ConnectionError> {
        let unavailable =
            |error: &dyn fmt::Display| ConnectionError::Unavailable(error.to_string());
        let row = self
            .inner
            .store
            .plugin(kind, name)
            .await
            .map_err(|e| unavailable(&e))?
            .ok_or_else(|| needs("no authentication method is chosen"))?;
        let stored = parse(&row).map_err(|_| needs("the stored settings are damaged"))?;
        match stored.auth {
            AuthMethod::None => Ok(None),
            AuthMethod::Bearer => {
                let token = self
                    .secret(kind, name, BEARER_TOKEN, "bearer token")
                    .await?;
                Ok(Some(Auth::Bearer(token)))
            }
            AuthMethod::OAuth => {
                let oauth = stored
                    .oauth
                    .ok_or_else(|| needs("the OAuth settings are missing"))?;
                let token_url = parse_remote_url(&oauth.token_url, false)
                    .map_err(|_| needs("the OAuth token URL isn't valid"))?;
                let client_secret = self
                    .secret(kind, name, OAUTH_CLIENT_SECRET, "OAuth client secret")
                    .await?;
                Ok(Some(Auth::OAuth(Box::new(OAuthClientCredentials {
                    token_url,
                    client_id: oauth.client_id,
                    client_secret,
                    scopes: oauth.scopes,
                }))))
            }
        }
    }

    /// The stored secret `leaf` of a plugin.
    async fn secret(
        &self,
        kind: Kind,
        name: &str,
        leaf: &str,
        what: &str,
    ) -> Result<Secret, ConnectionError> {
        let path = secret_path(kind, name, leaf).map_err(ConnectionError::NeedsCredentials)?;
        match self.inner.secrets.get(&path).await {
            Ok(Some(secret)) => Ok(secret),
            Ok(None) | Err(SecretError::NotFound(_)) => {
                Err(needs(&format!("the {what} is missing")))
            }
            Err(SecretError::Damaged { .. }) => {
                Err(needs(&format!("the stored {what} can't be read")))
            }
            Err(error @ SecretError::Unavailable(_)) => {
                Err(ConnectionError::Unavailable(error.to_string()))
            }
        }
    }

    /// The credentials of the remote plugin `name` of `kind`, as a page shows them: which method,
    /// the OAuth settings, and whether each secret is stored. Never a value.
    ///
    /// # Errors
    ///
    /// [`PluginsError::NotRemote`] for a plugin that isn't a remote channel or environment of
    /// `doozers.toml`, or a database or secret store error.
    pub async fn view(&self, kind: Kind, name: &str) -> Result<ConnectionView, PluginsError> {
        let plugin = self.remote(kind, name)?;
        let name = plugin.name.as_str();
        let row = self.inner.store.plugin(kind, name).await?;
        let Some(row) = row else {
            return Ok(ConnectionView {
                method: None,
                token_url: String::new(),
                client_id: String::new(),
                scopes: Vec::new(),
                bearer_token_set: self.is_set(kind, name, BEARER_TOKEN).await?,
                client_secret_set: self.is_set(kind, name, OAUTH_CLIENT_SECRET).await?,
                updated_at: None,
            });
        };
        // A row that doesn't parse shows as unset: saving the form writes a new one.
        let stored = parse(&row).ok();
        let oauth = stored.as_ref().and_then(|stored| stored.oauth.clone());
        Ok(ConnectionView {
            method: stored.map(|stored| stored.auth),
            token_url: oauth
                .as_ref()
                .map(|o| o.token_url.clone())
                .unwrap_or_default(),
            client_id: oauth
                .as_ref()
                .map(|o| o.client_id.clone())
                .unwrap_or_default(),
            scopes: oauth.map(|o| o.scopes).unwrap_or_default(),
            bearer_token_set: self.is_set(kind, name, BEARER_TOKEN).await?,
            client_secret_set: self.is_set(kind, name, OAUTH_CLIENT_SECRET).await?,
            updated_at: Some(row.updated_at),
        })
    }

    async fn is_set(&self, kind: Kind, name: &str, leaf: &str) -> Result<bool, PluginsError> {
        let Ok(path) = secret_path(kind, name, leaf) else {
            return Ok(false);
        };
        Ok(self.inner.secrets.metadata(&path).await?.is_some())
    }

    /// Changes the credentials of the remote plugin `name` of `kind`, made by `by`: validates
    /// `update`, stores its secrets and the settings, and makes the plugin host reconnect the
    /// plugin with them ([`reconnect_through`](Self::reconnect_through)). A blank secret keeps the
    /// stored one; a secret the new method doesn't use is deleted.
    ///
    /// # Errors
    ///
    /// [`PluginsError::NotRemote`] for a plugin that isn't a remote channel or environment of
    /// `doozers.toml`, [`PluginsError::Invalid`] for a value that isn't valid (nothing changes),
    /// or a database or secret store error.
    pub async fn set(
        &self,
        kind: Kind,
        name: &str,
        update: ConnectionUpdate,
        by: Option<&UserId>,
    ) -> Result<(), PluginsError> {
        let plugin = self.remote(kind, name)?;
        let name = plugin.name.as_str();
        let invalid = |field, reason: String| PluginsError::Invalid { field, reason };
        let bearer = secret_path(kind, name, BEARER_TOKEN).map_err(|r| invalid("", r))?;
        let client_secret =
            secret_path(kind, name, OAUTH_CLIENT_SECRET).map_err(|r| invalid("", r))?;
        let _changing = self.inner.changing.lock().await;

        let blank = |value: &Option<String>| value.as_deref().is_none_or(str::is_empty);
        let mut puts: Vec<(&SecretPath, Secret)> = Vec::new();
        let mut deletes: Vec<&SecretPath> = Vec::new();
        let mut stored = Stored {
            auth: update.method,
            oauth: None,
        };
        match update.method {
            AuthMethod::None => deletes.extend([&bearer, &client_secret]),
            AuthMethod::Bearer => {
                if blank(&update.bearer_token) {
                    if self.inner.secrets.metadata(&bearer).await?.is_none() {
                        return Err(invalid("bearer_token", "enter the bearer token".to_owned()));
                    }
                } else {
                    let token = Secret::new(update.bearer_token.unwrap_or_default());
                    format!("Bearer {}", token.expose())
                        .parse::<MetadataValue<Ascii>>()
                        .map_err(|_| {
                            invalid(
                            "bearer_token",
                            "the token can't be sent as an HTTP header: it may only hold printable \
                             ASCII characters"
                                .to_owned(),
                        )
                        })?;
                    puts.push((&bearer, token));
                }
                deletes.push(&client_secret);
            }
            AuthMethod::OAuth => {
                let Some(oauth) = update.oauth else {
                    return Err(invalid("token_url", "enter the token URL".to_owned()));
                };
                let token_url = oauth.token_url.trim();
                if token_url.is_empty() {
                    return Err(invalid("token_url", "enter the token URL".to_owned()));
                }
                parse_remote_url(token_url, false)
                    .map_err(|reason| invalid("token_url", reason))?;
                let client_id = oauth.client_id.trim();
                if client_id.is_empty() {
                    return Err(invalid("client_id", "enter the client id".to_owned()));
                }
                if blank(&oauth.client_secret) {
                    if self.inner.secrets.metadata(&client_secret).await?.is_none() {
                        return Err(invalid(
                            "client_secret",
                            "enter the client secret".to_owned(),
                        ));
                    }
                } else {
                    puts.push((
                        &client_secret,
                        Secret::new(oauth.client_secret.unwrap_or_default()),
                    ));
                }
                deletes.push(&bearer);
                stored.oauth = Some(StoredOAuth {
                    token_url: token_url.to_owned(),
                    client_id: client_id.to_owned(),
                    scopes: oauth
                        .scopes
                        .into_iter()
                        .map(|scope| scope.trim().to_owned())
                        .filter(|scope| !scope.is_empty())
                        .collect(),
                });
            }
        }

        // The secrets first: a row never names one that isn't there.
        for (path, value) in puts {
            self.inner.secrets.put(path, &value, by).await?;
        }
        let json = serde_json::to_string(&stored)
            .map_err(|e| PluginsError::Store(doozers_store::Error::from(e)))?;
        self.inner
            .store
            .plugin_set(kind, name, &json, self.inner.clock.now())
            .await?;
        for path in deletes {
            self.inner.secrets.delete(path).await?;
        }
        drop(_changing);
        info!(kind = %kind, plugin = name, method = update.method.as_str(), "connection credentials changed; reconnecting");
        if let Some(control) = self.inner.reconnect.get().and_then(Weak::upgrade) {
            control.restart_plugin(kind, name);
        }
        Ok(())
    }
}

fn parse(row: &StoredPlugin) -> Result<Stored, serde_json::Error> {
    serde_json::from_str(&row.connection)
}

/// The row to import for `plugin`, with its secrets stored: what `legacy`, its table's `auth`,
/// says, or "no authentication" if the table has none.
async fn import_one(
    secrets: &dyn SecretProvider,
    plugin: &Plugin,
    legacy: Option<&LegacyAuth>,
) -> Result<NewPlugin, PluginsError> {
    debug_assert!(matches!(plugin.location, PluginLocation::Remote(_)));
    let (kind, name) = (plugin.kind, plugin.name.as_str());
    let import = |key: &str, reason: String| PluginsError::Import {
        key: key.to_owned(),
        reason,
    };
    let stored = match legacy {
        None => Stored {
            auth: AuthMethod::None,
            oauth: None,
        },
        Some(legacy) => {
            let key = legacy.key.to_string();
            match &legacy.auth {
                Err(reason) => return Err(import(&key, reason.clone())),
                Ok(Auth::Bearer(token)) => {
                    let path =
                        secret_path(kind, name, BEARER_TOKEN).map_err(|r| import(&key, r))?;
                    secrets.put(&path, token, None).await?;
                    Stored {
                        auth: AuthMethod::Bearer,
                        oauth: None,
                    }
                }
                Ok(Auth::OAuth(credentials)) => {
                    let path = secret_path(kind, name, OAUTH_CLIENT_SECRET)
                        .map_err(|r| import(&key, r))?;
                    secrets.put(&path, &credentials.client_secret, None).await?;
                    Stored {
                        auth: AuthMethod::OAuth,
                        oauth: Some(StoredOAuth {
                            token_url: credentials.token_url.to_string(),
                            client_id: credentials.client_id.clone(),
                            scopes: credentials.scopes.clone(),
                        }),
                    }
                }
                // The config reads these only in a remote toolset's spec.
                Ok(Auth::UserOAuth(_) | Auth::Basic { .. }) => {
                    return Err(import(
                        &key,
                        "a remote plugin can use only a bearer token or OAuth client credentials"
                            .to_owned(),
                    ));
                }
            }
        }
    };
    Ok(NewPlugin {
        kind,
        name: name.to_owned(),
        connection: serde_json::to_string(&stored).map_err(doozers_store::Error::from)?,
    })
}

#[cfg(test)]
mod tests;

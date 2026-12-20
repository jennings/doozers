//! The secrets of a toolset instance that the instance manager doesn't keep: each user's OAuth
//! tokens, and the names the toolsets' secrets had before instances had ids.
//!
//! An instance's own secrets (a bearer token, a stdio server's credentials) are at
//! `instances/<id>/<field>`, which the instance manager writes and deletes
//! ([`crate::instances`]). A remote MCP server that signs each user in (`auth_method = "oauth"`)
//! also has each user's tokens, at `users/<user>/instances/<id>/oauth-token`: secrets of the
//! user's own space, which the core writes when the user signs in and when a token is refreshed,
//! and deletes with the instance.
//!
//! Before instances had ids, a stored toolset `<name>` kept its secrets at
//! `toolsets/<name>/...` and its users' tokens at `users/<user>/toolsets/<name>/oauth-token`.
//! [`legacy`] reads them for the one-time import.

use doozers_store::InstanceId;
use doozers_types::UserId;

use crate::secrets::{SecretError, SecretPath, SecretProvider};

/// The leaf of a user's OAuth tokens for a toolset instance.
pub(crate) const OAUTH_TOKEN: &str = "oauth-token";

/// `users/<user>/instances/<id>/oauth-token`: the user's OAuth tokens for the toolset instance
/// `id`.
///
/// # Errors
///
/// The reason, if the user id can't be a path segment.
pub(crate) fn user_token_path(user: &UserId, id: InstanceId) -> Result<SecretPath, String> {
    SecretPath::new(format!(
        "users/{}/instances/{id}/{OAUTH_TOKEN}",
        user.as_str()
    ))
    .map_err(|_| {
        format!(
            "the user `{user}` can't keep a token: a user id must be lower case letters, \
                 digits, `-`, `_`, and `.` to name a secret"
        )
    })
}

/// The user and the instance whose OAuth tokens are kept at `path`.
fn token_owner(path: &SecretPath) -> Option<(UserId, InstanceId)> {
    match path.as_str().split('/').collect::<Vec<_>>()[..] {
        ["users", user, "instances", id, OAUTH_TOKEN] => {
            Some((UserId::new(user).ok()?, InstanceId::new(id.parse().ok()?)))
        }
        _ => None,
    }
}

/// Every OAuth token secret of a user, with its owner and instance.
async fn tokens(
    secrets: &dyn SecretProvider,
) -> Result<Vec<(UserId, InstanceId, SecretPath)>, SecretError> {
    let under = SecretPath::new("users").ok();
    Ok(secrets
        .list(under.as_ref())
        .await?
        .into_iter()
        .filter_map(|secret| {
            let (user, id) = token_owner(&secret.path)?;
            Some((user, id, secret.path))
        })
        .collect())
}

/// The users signed in to the toolset instance `id` (they have tokens for it), ordered by id.
///
/// # Errors
///
/// The secret store failed.
pub(crate) async fn signed_in(
    secrets: &dyn SecretProvider,
    id: InstanceId,
) -> Result<Vec<UserId>, SecretError> {
    let mut users: Vec<UserId> = tokens(secrets)
        .await?
        .into_iter()
        .filter(|(_, owned, _)| *owned == id)
        .map(|(user, _, _)| user)
        .collect();
    users.sort();
    users.dedup();
    Ok(users)
}

/// Deletes every user's tokens for the toolset instance `id`.
///
/// # Errors
///
/// The secret store failed.
pub(crate) async fn delete_tokens(
    secrets: &dyn SecretProvider,
    id: InstanceId,
) -> Result<(), SecretError> {
    for (_, owned, path) in tokens(secrets).await? {
        if owned == id {
            secrets.delete(&path).await?;
        }
    }
    Ok(())
}

/// The secrets of a stored toolset before instances had ids, named by the toolset's name.
pub(crate) mod legacy {
    use doozers_types::UserId;

    use crate::secrets::{SecretError, SecretPath, SecretProvider};

    /// The leaf of a toolset's static bearer token.
    pub(crate) const BEARER_TOKEN: &str = "bearer-token";

    /// The leaf of a toolset's basic authentication password.
    pub(crate) const BASIC_PASSWORD: &str = "basic-password";

    /// The leaf of a toolset's OAuth client secret.
    pub(crate) const OAUTH_CLIENT_SECRET: &str = "oauth-client-secret";

    /// The first segment of every toolset's own secrets.
    const TOOLSETS: &str = "toolsets";

    /// The path segment of the toolset `name`: the name in lower case.
    fn segment(name: &str) -> String {
        name.to_ascii_lowercase()
    }

    /// The users who have tokens for the toolset `name`, and where.
    ///
    /// # Errors
    ///
    /// The secret store failed.
    pub(crate) async fn user_tokens(
        secrets: &dyn SecretProvider,
        name: &str,
    ) -> Result<Vec<(UserId, SecretPath)>, SecretError> {
        let own = segment(name);
        let under = SecretPath::new("users").ok();
        Ok(secrets
            .list(under.as_ref())
            .await?
            .into_iter()
            .filter_map(
                |secret| match secret.path.as_str().split('/').collect::<Vec<_>>()[..] {
                    ["users", user, TOOLSETS, toolset, super::OAUTH_TOKEN] if toolset == own => {
                        Some((UserId::new(user).ok()?, secret.path))
                    }
                    _ => None,
                },
            )
            .collect())
    }

    /// Every legacy secret in the store, with the lower-cased name of the toolset that owned it:
    /// the toolset's own (`toolsets/<name>/...`) and its users' tokens.
    ///
    /// # Errors
    ///
    /// The secret store failed.
    pub(crate) async fn all(
        secrets: &dyn SecretProvider,
    ) -> Result<Vec<(String, SecretPath)>, SecretError> {
        let mut found = Vec::new();
        let under = SecretPath::new(TOOLSETS).ok();
        for secret in secrets.list(under.as_ref()).await? {
            if let ["toolsets", toolset, _] =
                secret.path.as_str().split('/').collect::<Vec<_>>()[..]
            {
                found.push((toolset.to_owned(), secret.path.clone()));
            }
        }
        let under = SecretPath::new("users").ok();
        for secret in secrets.list(under.as_ref()).await? {
            if let ["users", _, TOOLSETS, toolset, super::OAUTH_TOKEN] =
                secret.path.as_str().split('/').collect::<Vec<_>>()[..]
            {
                found.push((toolset.to_owned(), secret.path.clone()));
            }
        }
        Ok(found)
    }

    /// Every secret the toolset `name` owned: its own (`toolsets/<name>/...`) and its users'
    /// tokens.
    ///
    /// # Errors
    ///
    /// The secret store failed.
    pub(crate) async fn owned(
        secrets: &dyn SecretProvider,
        name: &str,
    ) -> Result<Vec<SecretPath>, SecretError> {
        let own = segment(name);
        let mut paths = Vec::new();
        let under = SecretPath::new(TOOLSETS).ok();
        for secret in secrets.list(under.as_ref()).await? {
            if let ["toolsets", toolset, _] =
                secret.path.as_str().split('/').collect::<Vec<_>>()[..]
                && toolset == own
            {
                paths.push(secret.path);
            }
        }
        paths.extend(
            user_tokens(secrets, name)
                .await?
                .into_iter()
                .map(|(_, path)| path),
        );
        Ok(paths)
    }

    /// The credential slots of a spec's `auth`: where each sits, and the leaf of its path.
    const SLOTS: &[(&[&str], &str)] = &[
        (&["bearer"], BEARER_TOKEN),
        (&["basic", "password"], BASIC_PASSWORD),
        (&["oauth", "client_secret"], OAUTH_CLIENT_SECRET),
    ];

    /// The value at `keys` in `auth`, mutably.
    fn slot_mut<'a>(auth: &'a mut toml::Value, keys: &[&str]) -> Option<&'a mut toml::Value> {
        keys.iter()
            .try_fold(auth, |value, key| value.as_table_mut()?.get_mut(*key))
    }

    /// The path of a `{ secret = "<path>" }` table, if `value` is one.
    fn referenced(value: &toml::Value) -> Option<&str> {
        let table = value.as_table()?;
        (table.len() == 1).then(|| table.get("secret")?.as_str())?
    }

    /// `spec` with each reference to a secret of the toolset `old` turned into one to the same
    /// secret of `new`.
    pub(crate) fn retarget(
        spec: &crate::config::ToolsetSpec,
        old: &str,
        new: &str,
    ) -> crate::config::ToolsetSpec {
        let mut spec = spec.clone();
        if let Some(auth) = spec.auth.as_mut() {
            for (keys, _) in SLOTS {
                let Some(value) = slot_mut(auth, keys) else {
                    continue;
                };
                if let Some(path) = referenced(value).and_then(|path| SecretPath::new(path).ok())
                    && let Some(moved) = moved(&path, old, new)
                {
                    *value = toml::Value::Table(toml::Table::from_iter([(
                        "secret".to_owned(),
                        toml::Value::String(moved.to_string()),
                    )]));
                }
            }
        }
        spec
    }

    /// Where `path`, a secret of the toolset `old`, goes when the toolset is renamed to `new`.
    /// `None` if it isn't one of `old`'s, or `new` can't name a secret.
    pub(crate) fn moved(path: &SecretPath, old: &str, new: &str) -> Option<SecretPath> {
        let segments: Vec<&str> = path.as_str().split('/').collect();
        let at = match segments[..] {
            [TOOLSETS, _, _] => 1,
            ["users", _, TOOLSETS, _, _] => 3,
            _ => return None,
        };
        if segments[at] != segment(old) {
            return None;
        }
        let new = segment(new);
        let mut renamed: Vec<&str> = segments.clone();
        renamed[at] = &new;
        SecretPath::new(renamed.join("/")).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_users_tokens_are_per_instance() {
        let user = UserId::new("owner").unwrap();
        let path = user_token_path(&user, InstanceId::new(7)).unwrap();
        assert_eq!(path.as_str(), "users/owner/instances/7/oauth-token");
        assert_eq!(token_owner(&path), Some((user.clone(), InstanceId::new(7))));
        assert!(user_token_path(&UserId::new("Bob").unwrap(), InstanceId::new(7)).is_err());
        let other = SecretPath::new("instances/7/oauth-token").unwrap();
        assert_eq!(token_owner(&other), None);
        let legacy = SecretPath::new("users/owner/toolsets/files/oauth-token").unwrap();
        assert_eq!(token_owner(&legacy), None);
    }
}

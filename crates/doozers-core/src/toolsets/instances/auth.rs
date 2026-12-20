//! What an `mcp` instance's authentication method decides: which credentials it keeps, and where a
//! stored credential may go.
//!
//! The method (`auth_method`) is one choice. The settings of the other methods are not used, so
//! they are dropped from what is stored, and their secrets are deleted: a credential left behind
//! after the method changed is one that nothing uses and nothing shows. A credential also goes
//! only to the server it was given for. An edit that points the URL at another scheme, host, or
//! port needs the bearer token or the basic password typed again, so a stolen web session can't
//! aim an instance at its own server and collect what is stored. The users' OAuth tokens were
//! issued by the old server and are deleted on such an edit.

use serde_json::Value;

use crate::instances::settings::{get, remove};
use crate::instances::{InstanceError, Settings};

/// The settings each authentication method uses, and whether each is a secret.
const METHODS: &[(&str, &[(&str, bool)])] = &[
    ("bearer", &[("bearer_token", true)]),
    (
        "basic",
        &[("basic.username", false), ("basic.password", true)],
    ),
    (
        "oauth",
        &[
            ("oauth.client_id", false),
            ("oauth.client_secret", true),
            ("oauth.scopes", false),
        ],
    ),
];

/// The authentication method `settings` choose: `none` if it names none.
pub(super) fn method(settings: &Value) -> &str {
    get(settings, "auth_method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|method| !method.is_empty())
        .unwrap_or("none")
}

fn url(settings: &Value) -> Option<&str> {
    get(settings, "url").and_then(Value::as_str).map(str::trim)
}

/// Whether two URLs reach different servers: another scheme, host, or port. A URL that doesn't
/// parse is a different server.
pub(super) fn other_server(old: Option<&str>, new: Option<&str>) -> bool {
    let origin = |url: Option<&str>| {
        url.and_then(|url| url::Url::parse(url).ok())
            .map(|url| url.origin())
            .filter(url::Origin::is_tuple)
    };
    match (origin(old), origin(new)) {
        (Some(old), Some(new)) => old != new,
        _ => true,
    }
}

/// Whether `settings` hold a typed `key`.
fn typed(settings: &Value, key: &str) -> bool {
    get(settings, key)
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

/// Drops what the chosen method doesn't use from `input`, with the secrets it leaves unused to be
/// deleted, and refuses an edit that moves the instance to another server without the credential
/// typed again. `previous` is the stored settings of the instance being edited.
///
/// # Errors
///
/// [`InstanceError::Invalid`] at the credential that has to be typed again.
pub(super) fn adjust(previous: Option<&Value>, input: &mut Settings) -> Result<(), InstanceError> {
    let chosen = method(&input.values).to_owned();
    for (name, keys) in METHODS {
        if *name == chosen {
            continue;
        }
        for (key, secret) in *keys {
            remove(&mut input.values, key);
            if *secret {
                input.clear.insert((*key).to_owned());
            }
        }
    }
    let Some(previous) = previous else {
        return Ok(());
    };
    // Only a credential that is stored for this method can be sent to the wrong server.
    if method(previous) != chosen || !other_server(url(previous), url(&input.values)) {
        return Ok(());
    }
    let key = match chosen.as_str() {
        "bearer" => "bearer_token",
        "basic" => "basic.password",
        "oauth" => {
            // The client secret is optional, so a stored one is dropped rather than refused.
            if !typed(&input.values, "oauth.client_secret") {
                input.clear.insert("oauth.client_secret".to_owned());
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    if typed(&input.values, key) || input.clear.contains(key) {
        return Ok(());
    }
    Err(InstanceError::Invalid {
        key: key.to_owned(),
        reason: "the URL now points at another server: enter the credential again, so the stored \
                 one isn't sent there"
            .to_owned(),
    })
}

/// Whether an edit from `previous` to `current` makes the tokens that users signed in with of no
/// use: the method isn't OAuth any more, or the server is another one.
pub(super) fn drops_tokens(previous: &Value, current: &Value) -> bool {
    method(previous) == "oauth"
        && (method(current) != "oauth" || other_server(url(previous), url(current)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn input(values: Value) -> Settings {
        Settings {
            values,
            ..Settings::default()
        }
    }

    #[test]
    fn a_server_is_its_scheme_host_and_port() {
        let other = |a: &str, b: &str| other_server(Some(a), Some(b));
        assert!(!other("https://x.example/mcp", "https://x.example/other"));
        assert!(!other("https://x.example/mcp", "https://X.example:443/mcp"));
        for (a, b) in [
            ("https://x.example/mcp", "https://y.example/mcp"),
            ("https://x.example/mcp", "http://x.example/mcp"),
            ("https://x.example/mcp", "https://x.example:8443/mcp"),
            ("https://x.example/mcp", "not a url"),
        ] {
            assert!(other(a, b), "{a} {b}");
        }
        assert!(other_server(None, Some("https://x.example/mcp")));
    }

    #[test]
    fn only_the_chosen_methods_settings_stay_and_the_others_secrets_are_cleared() {
        let mut settings = input(json!({
            "url": "https://x.example/mcp",
            "auth_method": "basic",
            "bearer_token": "tok",
            "basic": { "username": "alice", "password": "pw" },
            "oauth": { "client_id": "c", "client_secret": "s", "scopes": ["a"] },
        }));
        adjust(None, &mut settings).unwrap();
        assert_eq!(
            settings.values,
            json!({
                "url": "https://x.example/mcp",
                "auth_method": "basic",
                "basic": { "username": "alice", "password": "pw" },
            })
        );
        assert_eq!(
            settings
                .clear
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["bearer_token", "oauth.client_secret"]
        );

        let mut none = input(json!({ "url": "https://x.example/mcp", "bearer_token": "tok" }));
        adjust(None, &mut none).unwrap();
        assert_eq!(none.values, json!({ "url": "https://x.example/mcp" }));
        assert_eq!(none.clear.len(), 3);
    }

    #[test]
    fn another_server_needs_the_bearer_token_or_the_basic_password_typed_again() {
        let stored =
            |method: &str| json!({ "url": "https://x.example/mcp", "auth_method": method });
        for (method, key, values) in [
            ("bearer", "bearer_token", json!({ "bearer_token": "new" })),
            (
                "basic",
                "basic.password",
                json!({ "basic": { "username": "a", "password": "new" } }),
            ),
        ] {
            let mut blank = input(json!({
                "url": "https://y.example/mcp",
                "auth_method": method,
                "basic": { "username": "a" },
            }));
            let err = adjust(Some(&stored(method)), &mut blank).unwrap_err();
            assert!(
                matches!(&err, InstanceError::Invalid { key: found, .. } if found == key),
                "{method}: {err:?}"
            );
            let mut again = input(json!({
                "url": "https://y.example/mcp",
                "auth_method": method,
            }));
            again.values.as_object_mut().unwrap().extend(
                values
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            adjust(Some(&stored(method)), &mut again).unwrap();
            // The same server keeps the stored credential.
            let mut same = input(json!({
                "url": "https://x.example/other",
                "auth_method": method,
                "basic": { "username": "a" },
            }));
            adjust(Some(&stored(method)), &mut same).unwrap();
        }
    }

    #[test]
    fn a_stored_oauth_client_secret_is_dropped_on_another_server_and_tokens_go() {
        let stored = json!({ "url": "https://x.example/mcp", "auth_method": "oauth" });
        let mut moved = input(json!({
            "url": "https://y.example/mcp",
            "auth_method": "oauth",
            "oauth": { "client_id": "c" },
        }));
        adjust(Some(&stored), &mut moved).unwrap();
        assert!(moved.clear.contains("oauth.client_secret"));

        assert!(drops_tokens(
            &stored,
            &json!({ "url": "https://y.example/mcp", "auth_method": "oauth" })
        ));
        assert!(drops_tokens(
            &stored,
            &json!({ "url": "https://x.example/mcp" })
        ));
        assert!(!drops_tokens(
            &stored,
            &json!({ "url": "https://x.example/other", "auth_method": "oauth" })
        ));
        assert!(!drops_tokens(
            &json!({ "url": "https://x.example/mcp" }),
            &json!({ "url": "https://y.example/mcp" })
        ));
    }
}

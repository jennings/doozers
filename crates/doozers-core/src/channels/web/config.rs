//! The web channel's `config` table (`[channel.<instance>] config = { ... }`).

use std::net::SocketAddr;

use axum::http::HeaderName;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::config::{KeyPath, Secret};

/// The shared-secret header a TCP proxy listener requires unless `secret_header` names another.
pub const DEFAULT_SECRET_HEADER: &str = "x-doozers-proxy-secret";

/// The shortest shared secret a TCP proxy listener accepts, in bytes.
pub const MIN_SECRET_LEN: usize = 16;

/// Headers the identity or secret header may not be: they mean something else to Doozers or to
/// browsers.
const RESERVED_HEADERS: [&str; 6] = [
    "authorization",
    "cookie",
    "host",
    "x-csrf-token",
    "x-forwarded-proto",
    "last-event-id",
];

/// The web channel's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebConfig {
    /// The URL people reach Doozers at, as an origin without a trailing slash (e.g.
    /// `https://doozers.example.com`): invite and recovery links start with it, and an `https` URL makes the
    /// session cookie `Secure`. `None`: `http://<core.http_listen>`.
    pub public_url: Option<String>,
    /// The trusted-proxy listener, if configured.
    pub proxy: Option<ProxyConfig>,
    /// Keys of the config table that the web channel doesn't know, at any depth: ignored, and
    /// reported by the caller. Empty unless [`WebConfig::from_json`] found some.
    pub unknown_keys: Vec<KeyPath>,
}

/// A trusted reverse proxy (PLAN section 3.4): it authenticates people and names them in a header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    /// The header carrying the user's native id in the `web` namespace, e.g.
    /// `tailscale-user-login`. Honored only on the proxy listener.
    pub identity_header: HeaderName,
    /// Where the proxy connects.
    pub listen: ProxyListen,
    /// The `proxy.secret` the table still has, from before the shared secret moved to the secret
    /// store. The first start imports it ([`import_secret`](super::import_secret)), and it is
    /// ignored after that. `Debug` redacts it.
    pub legacy_secret: Option<Secret>,
}

/// The dedicated listener for the proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyListen {
    /// The Unix socket `run/proxy.sock` (mode 0600).
    Unix,
    /// A TCP address; every request must carry `secret_header` with the shared secret, which is
    /// kept in the secret store and set in the web UI.
    Tcp {
        /// The address.
        addr: SocketAddr,
        /// The header the proxy adds.
        secret_header: HeaderName,
    },
}

#[derive(Deserialize)]
struct Raw {
    public_url: Option<String>,
    proxy: Option<RawProxy>,
}

#[derive(Deserialize)]
struct RawProxy {
    identity_header: String,
    listen: Option<SocketAddr>,
    secret_header: Option<String>,
    secret: Option<String>,
}

impl WebConfig {
    /// Parses the instance's `config` table (`PluginConfig::to_json`). Unknown keys are not errors,
    /// at any depth: they are ignored and listed in [`unknown_keys`](Self::unknown_keys).
    ///
    /// # Errors
    ///
    /// The reason, naming the key at fault.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let mut unknown_keys = Vec::new();
        let mut record = |path: serde_ignored::Path<'_>| unknown_keys.push(KeyPath::from(&path));
        let raw: Raw =
            serde_path_to_error::deserialize(serde_ignored::Deserializer::new(value, &mut record))
                .map_err(|e| {
                    let path = e.path().to_string();
                    if path == "." {
                        e.into_inner().to_string()
                    } else {
                        format!("{path}: {}", e.into_inner())
                    }
                })?;
        Ok(Self {
            public_url: raw.public_url.as_deref().map(public_url).transpose()?,
            proxy: raw.proxy.map(proxy).transpose()?,
            unknown_keys,
        })
    }

    /// Whether the session cookie is `Secure` on every listener.
    pub fn https(&self) -> bool {
        self.public_url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"))
    }
}

fn public_url(text: &str) -> Result<String, String> {
    let fail = |why: &str| Err(format!("public_url: {why}"));
    let Ok(url) = Url::parse(text) else {
        return fail("not a URL");
    };
    if !matches!(url.scheme(), "http" | "https") {
        return fail("must be an http or https URL");
    }
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return fail("must name a host and no user");
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return fail("must be just the scheme, host, and port: Doozers is served at the root");
    }
    Ok(url.origin().ascii_serialization())
}

fn header(key: &str, name: &str) -> Result<HeaderName, String> {
    let header = HeaderName::try_from(name).map_err(|_| format!("{key}: not a header name"))?;
    if RESERVED_HEADERS.contains(&header.as_str()) {
        return Err(format!("{key}: `{header}` is reserved"));
    }
    Ok(header)
}

/// Checks a shared secret the way the proxy listener needs it: at least [`MIN_SECRET_LEN`] bytes,
/// and a value a proxy can send in a header (printable ASCII, no space at either end).
///
/// # Errors
///
/// What is wrong with it, never quoting it.
pub fn check_secret(secret: &str) -> Result<(), String> {
    if secret.len() < MIN_SECRET_LEN {
        return Err(format!("must be at least {MIN_SECRET_LEN} bytes"));
    }
    if secret != secret.trim() || !secret.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Err(
            "must be printable ASCII, with no space at either end: a proxy sends it in a header"
                .to_owned(),
        );
    }
    Ok(())
}

fn proxy(raw: RawProxy) -> Result<ProxyConfig, String> {
    let identity_header = header("proxy.identity_header", &raw.identity_header)?;
    let listen = match raw.listen {
        None => {
            if raw.secret.is_some() || raw.secret_header.is_some() {
                return Err(
                    "proxy.secret: only for a TCP listener (`proxy.listen`); the Unix socket \
                     needs none"
                        .to_owned(),
                );
            }
            ProxyListen::Unix
        }
        Some(addr) => {
            let secret_header = header(
                "proxy.secret_header",
                raw.secret_header
                    .as_deref()
                    .unwrap_or(DEFAULT_SECRET_HEADER),
            )?;
            if secret_header == identity_header {
                return Err(
                    "proxy.secret_header: must differ from `proxy.identity_header`".to_owned(),
                );
            }
            ProxyListen::Tcp {
                addr,
                secret_header,
            }
        }
    };
    Ok(ProxyConfig {
        identity_header,
        listen,
        legacy_secret: raw.secret.map(Secret::new),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn empty_table_is_the_default_and_unknown_keys_are_listed() {
        assert_eq!(WebConfig::from_json(&json!({})), Ok(WebConfig::default()));
        let config = WebConfig::from_json(&json!({
            "bogus": 1,
            "public_url": "https://doozers.example.com",
            "nested": {"a": 1},
        }))
        .unwrap();
        let mut keys: Vec<String> = config
            .unknown_keys
            .iter()
            .map(ToString::to_string)
            .collect();
        keys.sort();
        assert_eq!(keys, ["bogus", "nested"]);
        assert_eq!(
            config.public_url.as_deref(),
            Some("https://doozers.example.com")
        );
        // A known key with a bad value is an error, even next to an unknown key.
        let err = WebConfig::from_json(&json!({"bogus": 1, "public_url": 5})).unwrap_err();
        assert!(err.starts_with("public_url: "), "{err}");
        // In `proxy` too.
        let config =
            WebConfig::from_json(&json!({"proxy": {"identity_header": "x-user", "x": 1}})).unwrap();
        assert_eq!(config.unknown_keys[0].to_string(), "proxy.x");
        assert!(config.proxy.is_some());
    }

    #[test]
    fn public_url_is_an_origin() {
        let config =
            WebConfig::from_json(&json!({"public_url": "https://Doozers.Example.com/"})).unwrap();
        assert_eq!(
            config.public_url.as_deref(),
            Some("https://doozers.example.com")
        );
        assert!(config.https());
        let config = WebConfig::from_json(&json!({"public_url": "http://127.0.0.1:8080"})).unwrap();
        assert_eq!(config.public_url.as_deref(), Some("http://127.0.0.1:8080"));
        assert!(!config.https());
        for bad in [
            "doozers.example.com",
            "ftp://doozers.example.com",
            "https://user@doozers.example.com",
            "https://doozers.example.com/doozers",
            "https://doozers.example.com/?x",
        ] {
            let err = WebConfig::from_json(&json!({ "public_url": bad })).unwrap_err();
            assert!(err.starts_with("public_url: "), "{bad}: {err}");
        }
    }

    #[test]
    fn the_proxy_listens_on_the_socket_or_on_tcp() {
        let config =
            WebConfig::from_json(&json!({"proxy": {"identity_header": "Tailscale-User-Login"}}))
                .unwrap();
        let proxy = config.proxy.unwrap();
        assert_eq!(proxy.identity_header, "tailscale-user-login");
        assert_eq!(proxy.listen, ProxyListen::Unix);
        assert_eq!(proxy.legacy_secret, None);

        // The shared secret isn't in the table: `secret` is what a table had before the secret
        // store, kept for the import.
        let config = WebConfig::from_json(&json!({"proxy": {
            "identity_header": "x-user",
            "listen": "127.0.0.1:8081",
        }}))
        .unwrap();
        let proxy = config.proxy.unwrap();
        assert_eq!(
            proxy.listen,
            ProxyListen::Tcp {
                addr: "127.0.0.1:8081".parse().unwrap(),
                secret_header: HeaderName::from_static(DEFAULT_SECRET_HEADER),
            }
        );
        assert_eq!(proxy.legacy_secret, None);
        let config = WebConfig::from_json(&json!({"proxy": {
            "identity_header": "x-user",
            "listen": "127.0.0.1:8081",
            "secret": "0123456789abcdef",
        }}))
        .unwrap();
        assert_eq!(
            config.proxy.unwrap().legacy_secret,
            Some(Secret::new("0123456789abcdef"))
        );

        for (proxy, error) in [
            (
                json!({"identity_header": "bad header"}),
                "proxy.identity_header: not a header",
            ),
            (json!({"identity_header": "Cookie"}), "`cookie` is reserved"),
            (
                json!({"identity_header": "x-user", "secret": "0123456789abcdef"}),
                "proxy.secret: only for a TCP listener",
            ),
            (
                json!({"identity_header": "x-user", "listen": "127.0.0.1:1",
                       "secret_header": "X-User"}),
                "must differ",
            ),
            (
                json!({"identity_header": "x-user", "listen": "nowhere"}),
                "proxy.listen",
            ),
        ] {
            let err = WebConfig::from_json(&json!({ "proxy": proxy })).unwrap_err();
            assert!(err.contains(error), "{proxy}: {err}");
        }
    }

    #[test]
    fn a_shared_secret_is_long_enough_and_fits_in_a_header() {
        assert_eq!(check_secret("0123456789abcdef"), Ok(()));
        assert_eq!(check_secret("a long secret, with spaces"), Ok(()));
        assert!(check_secret("short").unwrap_err().contains("16 bytes"));
        for bad in [
            " 0123456789abcdef",
            "0123456789abcdef ",
            "0123456789abcdef\n",
            "0123456789abcdéf",
        ] {
            assert!(check_secret(bad).unwrap_err().contains("printable ASCII"));
        }
    }
}

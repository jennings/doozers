//! HTTP plumbing shared by the built-in providers: a `reqwest` client that trusts only the bundled
//! Mozilla roots, config values every HTTP API has (an API key, a base URL), and the mapping from
//! HTTP failures to [`doozers_types::Error`].

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use doozers_types::Error;
use futures::{Stream, TryStreamExt};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Response, StatusCode};

use crate::net::{AddressPolicy, Refusal};

/// How much of an error response body is read to find the error message.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Connection settings of a provider's HTTP client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpOptions {
    /// Limit on establishing a connection, TLS handshake included.
    pub connect_timeout: Duration,
    /// Limit on waiting for any single read: response headers, or the next chunk of a streamed
    /// body. Streams stay open as long as data keeps coming.
    pub read_timeout: Duration,
}

impl Default for HttpOptions {
    /// 10 seconds to connect; 5 minutes between reads, since a model may think for a while
    /// before the response headers arrive.
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(300),
        }
    }
}

/// An API key. `Debug` never shows it, and it has no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wraps a key.
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The key itself, for the authentication header.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

/// Validates a `base_url` config value: an `http(s)` URL with no credentials, query, or fragment.
/// Returns it without its trailing slash, or the reason it's invalid (naming `base_url`).
pub fn base_url(text: &str) -> Result<String, String> {
    let url =
        reqwest::Url::parse(text).map_err(|error| format!("`base_url` is not a URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("`base_url` must be an http or https URL".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("`base_url` must not contain credentials".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("`base_url` must not have a query or fragment".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Builds a provider client for the API at `base_url`:
/// [`tls_client_builder_for`](crate::net::tls_client_builder_for) (bundled roots only, no
/// redirects, so an API key header can't be forwarded to another host, and the limits of
/// `addresses`) with the provider's timeouts. `addresses` is
/// [`AddressPolicy::unrestricted`] for a provider an admin created, and the user policy for one a
/// user created.
///
/// # Errors
///
/// [`Error::InvalidRequest`] if `base_url` isn't a URL that `addresses` allows.
pub fn client(
    options: &HttpOptions,
    base_url: &str,
    addresses: &AddressPolicy,
) -> Result<reqwest::Client, Error> {
    if addresses.is_restricted() {
        let url = reqwest::Url::parse(base_url)
            .map_err(|error| Error::InvalidRequest(format!("`base_url` is not a URL: {error}")))?;
        addresses.check_url(&url).map_err(|refusal| {
            Error::InvalidRequest(format!("`base_url` is refused: {refusal}"))
        })?;
    }
    crate::net::tls_client_builder_for(addresses)?
        .connect_timeout(options.connect_timeout)
        .read_timeout(options.read_timeout)
        .build()
        .map_err(Error::other)
}

/// The `Retry-After` header as a delay. Only the delay-seconds form is understood (integer or
/// decimal, as model APIs send it); an HTTP date or a malformed value gives `None`.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let seconds: f64 = value.parse().ok()?;
    Duration::try_from_secs_f64(seconds).ok()
}

/// Maps an unsuccessful HTTP status to an error: 408, 429, and 5xx are
/// [`Error::Unavailable`] (worth retrying, with the server's `retry_after`), 404 is
/// [`Error::NotFound`], other 4xx are [`Error::InvalidRequest`], anything else is
/// [`Error::Other`].
pub fn status_error(status: StatusCode, retry_after: Option<Duration>, message: String) -> Error {
    match status.as_u16() {
        408 | 429 | 500..=599 => Error::Unavailable {
            message,
            retry_after,
        },
        404 => Error::NotFound(message),
        400..=499 => Error::InvalidRequest(message),
        _ => Error::other(message),
    }
}

/// Maps a transport failure (connect, TLS, timeout, reset) to [`Error::Unavailable`]. The message
/// includes the error's sources, which say what actually went wrong. An address that the
/// provider's [address policy](AddressPolicy) refuses, which the filtering resolver reports as a
/// source, is [`Error::InvalidRequest`]: retrying it won't help.
pub fn transport_error(error: reqwest::Error) -> Error {
    if error.is_builder() {
        return Error::other(error);
    }
    if let Some(refusal) = Refusal::in_chain(&error) {
        return Error::InvalidRequest(format!("`base_url` is refused: {refusal}"));
    }
    Error::unavailable(error_chain(&error))
}

/// Reads at most 64 KiB of an error response's body, as text. A body that fails to read gives
/// what was read so far.
pub async fn error_body(mut response: Response) -> String {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let room = MAX_ERROR_BODY - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() == MAX_ERROR_BODY {
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// A response body as a stream of chunks, with transport failures mapped by [`transport_error`].
pub fn body_stream(response: Response) -> impl Stream<Item = Result<Bytes, Error>> + Send {
    response.bytes_stream().map_err(transport_error)
}

/// `error: source: source...`, so a transport error says what failed underneath.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    fn headers(retry_after: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(retry_after).unwrap());
        headers
    }

    #[test]
    fn retry_after_seconds() {
        assert_eq!(retry_after(&headers("30")), Some(Duration::from_secs(30)));
        assert_eq!(retry_after(&headers(" 0 ")), Some(Duration::ZERO));
        assert_eq!(
            retry_after(&headers("1.5")),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(retry_after(&HeaderMap::new()), None);
        assert_eq!(retry_after(&headers("-1")), None);
        assert_eq!(retry_after(&headers("soon")), None);
        assert_eq!(retry_after(&headers("NaN")), None);
        assert_eq!(retry_after(&headers("Wed, 21 Oct 2015 07:28:00 GMT")), None);
    }

    #[test]
    fn status_classification() {
        let wait = Some(Duration::from_secs(5));
        for code in [408, 429, 500, 502, 503, 529, 599] {
            let error = status_error(StatusCode::from_u16(code).unwrap(), wait, "m".into());
            assert!(
                matches!(error, Error::Unavailable { retry_after, .. } if retry_after == wait),
                "{code}: {error:?}"
            );
        }
        for code in [400, 401, 403, 413, 422] {
            let error = status_error(StatusCode::from_u16(code).unwrap(), wait, "bad".into());
            assert!(
                matches!(&error, Error::InvalidRequest(m) if m == "bad"),
                "{code}"
            );
        }
        assert!(matches!(
            status_error(StatusCode::NOT_FOUND, None, "no model".into()),
            Error::NotFound(m) if m == "no model"
        ));
        let other = status_error(StatusCode::MULTIPLE_CHOICES, None, "redirect".into());
        assert!(matches!(other, Error::Other(_)));
        assert!(!other.is_retryable());
    }

    #[test]
    fn client_builds_with_bundled_roots() {
        client(
            &HttpOptions::default(),
            "https://api.example.com",
            &AddressPolicy::unrestricted(),
        )
        .unwrap();
    }

    fn user(networks: &[&str]) -> AddressPolicy {
        AddressPolicy::user(networks.iter().map(|network| network.parse().unwrap()))
    }

    #[test]
    fn a_user_provider_may_reach_only_public_https_addresses() {
        let options = HttpOptions::default();
        let public = user(&[]);
        client(&options, "https://api.example.com/v1", &public).unwrap();
        client(&options, "https://8.8.8.8/v1", &public).unwrap();
        for (base_url, reason) in [
            (
                "https://127.0.0.1:11434/v1",
                "127.0.0.1 is a loopback address",
            ),
            (
                "https://localhost:11434/v1",
                "localhost is 127.0.0.1, a loopback address",
            ),
            ("https://10.0.0.7/v1", "10.0.0.7 is a private address"),
            (
                "https://169.254.169.254/v1",
                "169.254.169.254 is a link-local address",
            ),
            ("https://[fd00::1]/v1", "fd00::1 is a private address"),
            ("http://api.example.com/v1", "must use `https://`"),
        ] {
            let error = client(&options, base_url, &public).unwrap_err();
            let Error::InvalidRequest(message) = error else {
                panic!("{base_url}: {error:?}");
            };
            assert!(message.starts_with("`base_url` is refused: "), "{message}");
            assert!(message.contains(reason), "{base_url}: {message}");
        }
        // An allowed network is reachable, but not over http.
        let lan = user(&["10.0.0.0/24"]);
        client(&options, "https://10.0.0.7/v1", &lan).unwrap();
        assert!(client(&options, "https://10.0.1.7/v1", &lan).is_err());
        assert!(client(&options, "http://10.0.0.7/v1", &lan).is_err());
    }

    #[test]
    fn a_global_provider_may_reach_any_address_over_http() {
        let global = AddressPolicy::unrestricted();
        for base_url in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:11434/v1",
            "http://10.0.0.7/v1",
            "http://169.254.169.254/v1",
        ] {
            client(&HttpOptions::default(), base_url, &global).unwrap();
        }
    }

    #[tokio::test]
    async fn a_name_the_resolver_refuses_is_invalid_not_unavailable() {
        // The user policy's resolver refuses `localhost`, inside the client's error.
        let client = user(&[])
            .apply(crate::net::tls_client_builder().unwrap())
            .https_only(false)
            .build()
            .unwrap();
        let error = transport_error(client.get("http://localhost:9/").send().await.unwrap_err());
        let Error::InvalidRequest(message) = &error else {
            panic!("expected InvalidRequest, got {error:?}");
        };
        assert!(message.contains("loopback"), "{message}");
        assert!(message.contains("`[core] user_networks`"), "{message}");
        assert!(!error.is_retryable());

        // A connection that fails for another reason is still retryable.
        let unreachable = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        assert!(transport_error(unreachable).is_retryable());
    }

    #[test]
    fn error_chain_skips_repeated_text() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "send failed")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let error = Outer(std::io::Error::other("connection reset"));
        assert_eq!(error_chain(&error), "send failed: connection reset");
    }
}

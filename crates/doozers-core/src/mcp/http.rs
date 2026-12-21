//! Remote MCP servers over streamable HTTP.

use std::collections::HashMap;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use doozers_types::{Error, Result};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::auth::{AuthClient, AuthorizationManager};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use url::Url;

use super::convert::Origin;
use crate::config::Secret;
use crate::net::AddressPolicy;

/// How the core authenticates every request to a remote MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpAuth {
    /// `Authorization: Bearer <token>` (`auth = { bearer = ... }`).
    Bearer(Secret),
    /// `Authorization: Basic <base64 of username:password>` (`auth = { basic = ... }`).
    Basic {
        /// The user name, which can't contain `:`.
        username: String,
        /// The password.
        password: Secret,
    },
}

/// `username:password` in base64, as HTTP basic authentication sends it.
fn basic_credentials(username: &str, password: &Secret) -> String {
    BASE64.encode(format!("{username}:{}", password.expose()))
}

/// A remote MCP server: a streamable HTTP endpoint (PLAN section 7.10). The deprecated HTTP+SSE
/// transport isn't supported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpServer {
    /// The MCP endpoint, an `http` or `https` URL.
    pub url: Url,
    /// Sent in the `Authorization` header of every request, and scrubbed from error messages.
    pub auth: Option<HttpAuth>,
    /// Limit on establishing a connection, TLS handshake included.
    pub connect_timeout: Duration,
    /// The addresses the server's connections may reach: [`AddressPolicy::unrestricted`] for a
    /// server an admin created, [`AddressPolicy::user`] for one a user created. A restricted
    /// server must use `https`, and connecting to it fails with the reason if its address isn't
    /// allowed.
    pub addresses: AddressPolicy,
}

impl HttpServer {
    /// A server at `url`, without credentials, with a 10 second connect timeout, whose
    /// connections `addresses` limits. There is no default: the policy of an instance comes from
    /// its owner ([`CoreConfig::addresses_for`](crate::config::CoreConfig::addresses_for)).
    pub fn new(url: Url, addresses: AddressPolicy) -> Self {
        Self {
            url,
            auth: None,
            connect_timeout: Duration::from_secs(10),
            addresses,
        }
    }

    /// The secrets to scrub from this server's messages.
    pub(crate) fn secrets(&self) -> Vec<Secret> {
        match &self.auth {
            Some(HttpAuth::Bearer(token)) => vec![token.clone()],
            // A server may echo the header, which holds the password only in base64.
            Some(HttpAuth::Basic { username, password }) => vec![
                password.clone(),
                Secret::new(basic_credentials(username, password)),
            ],
            None => Vec::new(),
        }
    }

    /// The `rmcp` transport for this server: a client from
    /// [`tls_client_builder_for`](crate::net::tls_client_builder_for) (bundled roots only, no
    /// redirects, so the token can't be forwarded to another host, and the limits of
    /// [`addresses`](Self::addresses)) with the connect timeout. There is no read timeout: the
    /// server's event stream may stay quiet between notifications.
    pub(crate) fn transport(
        &self,
        origin: &Origin,
    ) -> Result<StreamableHttpClientTransport<reqwest::Client>> {
        let client = self.client(origin)?;
        let mut config = StreamableHttpClientTransportConfig::with_uri(self.url.as_str());
        match &self.auth {
            Some(HttpAuth::Bearer(token)) => {
                // `reqwest` sends it with `bearer_auth`, which marks the header sensitive.
                config = config.auth_header(token.expose());
            }
            Some(HttpAuth::Basic { username, password }) => {
                let mut value = HeaderValue::from_str(&format!(
                    "Basic {}",
                    basic_credentials(username, password)
                ))
                .map_err(Error::other)?;
                value.set_sensitive(true);
                config = config.custom_headers(HashMap::from([(AUTHORIZATION, value)]));
            }
            None => {}
        }
        Ok(StreamableHttpClientTransport::with_client(client, config))
    }

    /// The `rmcp` transport for this server with a user's OAuth sign-in instead of `auth`: the
    /// client of [`transport`](Self::transport), with `auth` adding the user's access token to
    /// every request. `auth` reads the token from its credential store each time, refreshing it
    /// when it is about to expire or the server rejects it.
    pub(crate) fn oauth_transport(
        &self,
        origin: &Origin,
        auth: AuthorizationManager,
    ) -> Result<StreamableHttpClientTransport<AuthClient<reqwest::Client>>> {
        let client = self.client(origin)?;
        let config = StreamableHttpClientTransportConfig::with_uri(self.url.as_str());
        Ok(StreamableHttpClientTransport::with_client(
            AuthClient::new(client, auth),
            config,
        ))
    }

    /// Refuses the server if its URL, or an address its host name resolves to, isn't allowed
    /// ([`AddressPolicy::check_saved`]). It's the reason the connection would otherwise fail with,
    /// from deep in the HTTP client.
    pub(crate) async fn check_addresses(&self, origin: &Origin) -> Result<()> {
        self.addresses
            .check_saved(&self.url)
            .await
            .map_err(|refusal| Error::InvalidRequest(origin.message(refusal)))
    }

    fn client(&self, origin: &Origin) -> Result<reqwest::Client> {
        if !matches!(self.url.scheme(), "http" | "https") {
            return Err(Error::InvalidRequest(origin.message(format_args!(
                "the url must be http or https, not {}",
                self.url.scheme()
            ))));
        }
        self.addresses
            .check_url(&self.url)
            .map_err(|refusal| Error::InvalidRequest(origin.message(refusal)))?;
        crate::net::tls_client_builder_for(&self.addresses)?
            .connect_timeout(self.connect_timeout)
            .build()
            .map_err(Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Origin {
        Origin {
            instance: "remote".to_owned(),
            secrets: Vec::new(),
        }
    }

    #[test]
    fn the_token_is_redacted() {
        let mut server = HttpServer::new(
            "https://mcp.example.com/mcp".parse().unwrap(),
            AddressPolicy::unrestricted(),
        );
        server.auth = Some(HttpAuth::Bearer(Secret::new("s3cret-token")));
        let debug = format!("{server:?}");
        assert!(!debug.contains("s3cret-token"), "{debug}");
        assert_eq!(server.secrets(), [Secret::new("s3cret-token")]);
    }

    #[tokio::test]
    async fn only_http_urls_are_accepted() {
        for url in ["ftp://example.com/mcp", "file:///tmp/mcp"] {
            let server = HttpServer::new(url.parse().unwrap(), AddressPolicy::unrestricted());
            let error = server.transport(&origin()).err().unwrap();
            assert!(
                matches!(error, Error::InvalidRequest(_)),
                "{url}: {error:?}"
            );
        }
        let server = HttpServer::new(
            "https://example.com/mcp".parse().unwrap(),
            AddressPolicy::unrestricted(),
        );
        assert!(server.transport(&origin()).is_ok());
    }

    fn user_server(url: &str, networks: &[&str]) -> HttpServer {
        HttpServer::new(
            url.parse().unwrap(),
            AddressPolicy::user(networks.iter().map(|network| network.parse().unwrap())),
        )
    }

    #[tokio::test]
    async fn a_user_server_is_refused_an_address_that_isnt_public() {
        for (url, reason) in [
            (
                "https://127.0.0.1:8443/mcp",
                "127.0.0.1 is a loopback address",
            ),
            (
                "https://localhost/mcp",
                "localhost is 127.0.0.1, a loopback address",
            ),
            ("https://[::1]/mcp", "::1 is a loopback address"),
            ("https://10.0.0.5/mcp", "10.0.0.5 is a private address"),
            (
                "https://192.168.1.1/mcp",
                "192.168.1.1 is a private address",
            ),
            (
                "https://169.254.169.254/mcp",
                "169.254.169.254 is a link-local address",
            ),
            (
                "https://[::ffff:10.0.0.5]/mcp",
                "::ffff:10.0.0.5 is a private address",
            ),
        ] {
            let server = user_server(url, &[]);
            for error in [
                server.check_addresses(&origin()).await.unwrap_err(),
                server.transport(&origin()).err().unwrap(),
            ] {
                let Error::InvalidRequest(message) = error else {
                    panic!("{url}: {error:?}");
                };
                assert!(message.contains(reason), "{url}: {message}");
                assert!(
                    message.contains("`[core] user_networks`"),
                    "{url}: {message}"
                );
                assert!(
                    message.starts_with("MCP server remote: "),
                    "{url}: {message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_user_server_may_reach_a_network_the_admin_allows_and_public_addresses() {
        for (url, networks) in [
            ("https://10.20.0.5/mcp", &["10.20.0.0/16"][..]),
            ("https://localhost:8443/mcp", &["127.0.0.0/8"][..]),
            ("https://8.8.8.8/mcp", &[][..]),
            ("https://mcp.example.invalid./mcp", &["10.0.0.0/8"][..]),
        ] {
            let server = user_server(url, networks);
            assert!(server.transport(&origin()).is_ok(), "{url}");
        }
        // Not the rest of the private range.
        let server = user_server("https://10.21.0.5/mcp", &["10.20.0.0/16"]);
        assert!(server.transport(&origin()).is_err());
    }

    #[tokio::test]
    async fn a_user_server_must_use_https_even_in_an_allowed_network() {
        for url in ["http://10.20.0.5/mcp", "http://mcp.example.com/mcp"] {
            let server = user_server(url, &["10.20.0.0/16"]);
            let error = server.check_addresses(&origin()).await.unwrap_err();
            let Error::InvalidRequest(message) = error else {
                panic!("{url}: {error:?}");
            };
            assert!(message.contains("must use `https://`"), "{url}: {message}");
            assert!(server.transport(&origin()).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn a_global_server_may_reach_any_address_over_http() {
        for url in [
            "http://127.0.0.1:11434/mcp",
            "http://localhost/mcp",
            "http://10.0.0.5/mcp",
            "https://169.254.169.254/mcp",
        ] {
            let server = HttpServer::new(url.parse().unwrap(), AddressPolicy::unrestricted());
            server.check_addresses(&origin()).await.unwrap();
            assert!(server.transport(&origin()).is_ok(), "{url}");
        }
    }
}

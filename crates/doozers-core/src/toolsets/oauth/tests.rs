//! `OAuthHttp` and the sign-in, for an MCP server an admin created and one a user created.

use async_trait::async_trait;

use super::*;
use crate::secrets::SecretMetadata;

fn user(networks: &[&str]) -> AddressPolicy {
    AddressPolicy::user(networks.iter().map(|network| network.parse().unwrap()))
}

/// The reason `http` refuses a request to `url`, or the error it fails with otherwise.
async fn failure(http: &OAuthHttp, url: &str, follow: bool) -> String {
    let request = reqwest::Request::new(reqwest::Method::POST, url.parse().unwrap());
    match http.send(request, follow).await {
        Ok(response) => panic!("{url} got {}", response.status()),
        Err(error) => error.to_string(),
    }
}

#[tokio::test]
async fn a_user_servers_oauth_requests_may_not_reach_addresses_that_arent_public() {
    let server: Url = "https://mcp.example.com/mcp".parse().unwrap();
    let http = OAuthHttp::for_server(&server, &user(&[])).unwrap();
    for follow in [true, false] {
        for (url, reason) in [
            (
                "https://127.0.0.1:9000/token",
                "127.0.0.1 is a loopback address",
            ),
            (
                "https://localhost/token",
                "localhost is 127.0.0.1, a loopback address",
            ),
            ("https://[::1]/token", "::1 is a loopback address"),
            ("https://10.0.0.5/register", "10.0.0.5 is a private address"),
            (
                "https://192.168.1.1/token",
                "192.168.1.1 is a private address",
            ),
            (
                "https://169.254.169.254/latest/meta-data/",
                "169.254.169.254 is a link-local address",
            ),
            ("https://0.0.0.0/token", "0.0.0.0 is an unspecified address"),
            (
                "https://[::ffff:127.0.0.1]/token",
                "::ffff:127.0.0.1 is a loopback address",
            ),
            ("http://auth.example.com/token", "must use `https://`"),
        ] {
            let message = failure(&http, url, follow).await;
            assert!(message.contains(reason), "{url}: {message}");
            assert!(
                message.starts_with(&format!(
                    "an OAuth request to {} is refused: ",
                    url.parse::<Url>().unwrap()
                )),
                "{url}: {message}"
            );
            if !url.starts_with("http:") {
                assert!(
                    message.contains("`[core] user_networks`"),
                    "{url}: {message}"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_allowed_network_lets_a_user_servers_oauth_requests_through_the_check() {
    let server: Url = "https://mcp.example.com/mcp".parse().unwrap();
    let http = OAuthHttp::for_server(&server, &user(&["127.0.0.0/8"])).unwrap();
    // Nothing listens on port 1, so the request is allowed and then fails to connect.
    let message = failure(&http, "https://127.0.0.1:1/token", false).await;
    assert!(!message.contains("is refused"), "{message}");
    // Not the rest of the loopback range of IPv6, and still not plain http.
    let message = failure(&http, "https://[::1]:1/token", false).await;
    assert!(message.contains("::1 is a loopback address"), "{message}");
    let message = failure(&http, "http://127.0.0.1:1/token", false).await;
    assert!(message.contains("must use `https://`"), "{message}");
}

#[tokio::test]
async fn a_global_servers_oauth_requests_keep_the_rule_of_its_url() {
    // A server on loopback may send OAuth requests to loopback, over plain http, and nowhere else
    // that isn't public.
    let server: Url = "http://127.0.0.1:1/mcp".parse().unwrap();
    let http = OAuthHttp::for_server(&server, &AddressPolicy::unrestricted()).unwrap();
    for url in ["http://169.254.169.254/token", "http://10.0.0.5/token"] {
        let message = failure(&http, url, false).await;
        assert!(
            message.contains("the MCP server may not send Doozers there"),
            "{url}: {message}"
        );
    }
    // Nothing listens on port 1, so the request is allowed and then fails to connect.
    let message = failure(&http, "http://127.0.0.1:1/token", false).await;
    assert!(!message.contains("is refused"), "{message}");
}

#[derive(Debug)]
struct NoSecrets;

#[async_trait]
impl SecretProvider for NoSecrets {
    async fn get(&self, _: &SecretPath) -> std::result::Result<Option<Secret>, SecretError> {
        Ok(None)
    }

    async fn metadata(
        &self,
        _: &SecretPath,
    ) -> std::result::Result<Option<SecretMetadata>, SecretError> {
        Ok(None)
    }

    async fn list(
        &self,
        _: Option<&SecretPath>,
    ) -> std::result::Result<Vec<SecretMetadata>, SecretError> {
        Ok(Vec::new())
    }

    async fn put(
        &self,
        _: &SecretPath,
        _: &Secret,
        _: Option<&UserId>,
    ) -> std::result::Result<SecretMetadata, SecretError> {
        Err(SecretError::Unavailable("read only".into()))
    }

    async fn describe(
        &self,
        _: &SecretPath,
        _: &str,
        _: Option<&UserId>,
    ) -> std::result::Result<SecretMetadata, SecretError> {
        Err(SecretError::Unavailable("read only".into()))
    }

    async fn delete(&self, _: &SecretPath) -> std::result::Result<bool, SecretError> {
        Ok(false)
    }
}

#[tokio::test]
async fn a_sign_in_to_a_user_server_at_a_private_address_fails_naming_it() {
    let context = OAuthContext::new(Arc::new(NoSecrets));
    let oauth = UserOAuth {
        client_id: None,
        client_secret: None,
        scopes: Vec::new(),
    };
    let alice = UserId::new("alice").unwrap();
    for url in ["https://10.0.0.5/mcp", "https://169.254.169.254/mcp"] {
        let error = context
            .begin_sign_in(
                InstanceId::new(1),
                &url.parse().unwrap(),
                &user(&[]),
                &oauth,
                &alice,
                "https://doozers.example/callback",
            )
            .await
            .unwrap_err();
        let address = url.trim_start_matches("https://").trim_end_matches("/mcp");
        assert!(error.contains(address), "{url}: {error}");
        assert!(error.contains("`[core] user_networks`"), "{url}: {error}");
    }
}

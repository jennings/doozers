//! Outbound HTTP shared by the parts of the core that call remote services (the built-in
//! providers and remote MCP servers), and what kind of network an address is on ([`address`]).

use doozers_types::Error;

pub mod address;
mod policy;

pub use policy::{AddressPolicy, Cidr, Refusal};

/// A `reqwest` client builder with the core's fixed outbound settings:
///
/// - TLS is rustls trusting only the bundled Mozilla root certificates (`webpki-root-certs`),
///   never the OS trust store;
/// - redirects aren't followed, so a credential header can't be forwarded to another host;
/// - the user agent is `doozers/<version>`.
///
/// Callers add their own timeouts and build.
pub fn tls_client_builder() -> Result<reqwest::ClientBuilder, Error> {
    let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|der| reqwest::Certificate::from_der(der))
        .collect::<Result<Vec<_>, _>>()
        .map_err(Error::other)?;
    Ok(reqwest::Client::builder()
        .tls_certs_only(roots)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("doozers/", env!("CARGO_PKG_VERSION"))))
}

/// [`tls_client_builder`] for an instance whose connections `addresses` limits: for an instance
/// that a user created, this adds the filtering resolver, HTTPS only, and no proxy
/// ([`AddressPolicy::apply`]). The callers check the URL of the instance with
/// [`AddressPolicy::check_url`] before they connect.
pub fn tls_client_builder_for(addresses: &AddressPolicy) -> Result<reqwest::ClientBuilder, Error> {
    Ok(addresses.apply(tls_client_builder()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_with_bundled_roots() {
        tls_client_builder().unwrap().build().unwrap();
    }
}

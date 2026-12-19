//! Which addresses an instance's connections may reach.
//!
//! Instances that admins create are [unrestricted](AddressPolicy::unrestricted): admins often run
//! Ollama or an MCP server on the same host or LAN. Instances that users create get the
//! [user policy](AddressPolicy::user), which reaches public addresses only. Without it, a user could
//! make the core send requests to loopback services, the LAN, or a cloud metadata endpoint, and
//! read the answers or the errors (server-side request forgery). The admin can allow more networks
//! with `[core] user_networks`.
//!
//! The user policy is enforced in four places, so no one of them is the only line of defense:
//!
//! - [`check_url`](AddressPolicy::check_url) and [`check_saved`](AddressPolicy::check_saved) refuse
//!   a URL when a user saves an instance, or the core is about to connect to one: plain `http://`,
//!   and a host that is, or resolves to, an address that isn't allowed.
//! - [`resolver`](AddressPolicy::resolver) filters the addresses of every connection a client
//!   makes, as the name resolves, so a name that changes what it resolves to after it was checked
//!   still can't reach an address that isn't allowed.
//! - [`redirect_policy`](AddressPolicy::redirect_policy) checks the URL of each redirect, which
//!   `reqwest` connects to without asking the URL's creator again.
//! - [`apply`](AddressPolicy::apply) sets all of them on a client, and makes it use HTTPS only and
//!   no proxy: a proxy resolves names itself, where the core can't check the address.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use doozers_types::Error;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

use super::address::{AddressKind, embedded_v4, is_localhost, normalize_host};

/// How long a name is looked up when a URL is saved before the check gives up and leaves the
/// connection to refuse it.
const SAVE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// A range of IP addresses in CIDR notation, such as `10.0.0.0/8` or `fd00::/8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    /// The first address of the range: the host bits are zero.
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Whether `addr` is in this range. An address is never in a range of the other IP version.
    pub fn contains(&self, addr: IpAddr) -> bool {
        match (self.network, addr) {
            (IpAddr::V4(network), IpAddr::V4(addr)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                (u32::from(network) ^ u32::from(addr)) & mask == 0
            }
            (IpAddr::V6(network), IpAddr::V6(addr)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                (u128::from(network) ^ u128::from(addr)) & mask == 0
            }
            _ => false,
        }
    }
}

impl FromStr for Cidr {
    type Err = String;

    /// `<address>/<prefix length>`, or an address alone for a range of that one address. Host
    /// bits are cleared: `10.1.2.3/8` is `10.0.0.0/8`.
    fn from_str(text: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "`{text}` is not an IP range: write an address and a prefix length, such as \
                 `10.0.0.0/8` or `fd00::/8`"
            )
        };
        let (address, prefix) = match text.trim().split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text.trim(), None),
        };
        let address: IpAddr = address.parse().map_err(|_| invalid())?;
        let longest = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix.parse::<u8>().map_err(|_| invalid())?,
            None => longest,
        };
        if prefix > longest {
            return Err(format!(
                "`{text}` is not an IP range: the prefix length of {address} is at most {longest}"
            ));
        }
        let network = match address {
            IpAddr::V4(v4) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
                IpAddr::V4((u32::from(v4) & mask).into())
            }
            IpAddr::V6(v6) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
                IpAddr::V6((u128::from(v6) & mask).into())
            }
        };
        Ok(Self { network, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

/// The addresses the connections of one instance may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressPolicy {
    /// `None`: unrestricted. `Some`: public addresses and these networks, over HTTPS.
    user_networks: Option<Arc<[Cidr]>>,
}

impl AddressPolicy {
    /// No limit, for instances that admins create.
    pub fn unrestricted() -> Self {
        Self {
            user_networks: None,
        }
    }

    /// The limit on instances that users create: public addresses, and the addresses in
    /// `user_networks` (`[core] user_networks`), over HTTPS.
    pub fn user(user_networks: impl IntoIterator<Item = Cidr>) -> Self {
        Self {
            user_networks: Some(user_networks.into_iter().collect()),
        }
    }

    /// Whether this is the limit on user instances.
    pub fn is_restricted(&self) -> bool {
        self.user_networks.is_some()
    }

    /// Whether a connection to `addr` is allowed. A public address always is. Another address
    /// is only when it, or the IPv4 address an IPv6 address carries, is in one of the allowed
    /// networks.
    pub fn allows(&self, addr: IpAddr) -> bool {
        let Some(networks) = &self.user_networks else {
            return true;
        };
        if AddressKind::of(addr).is_public() {
            return true;
        }
        let carried = match addr {
            IpAddr::V6(v6) => embedded_v4(v6).map(IpAddr::V4),
            IpAddr::V4(_) => None,
        };
        networks
            .iter()
            .any(|network| network.contains(addr) || carried.is_some_and(|v4| network.contains(v4)))
    }

    /// The refusal for connecting to `addr`, reached through `host`, if it isn't allowed.
    fn check_addr(&self, host: &str, addr: IpAddr) -> Result<(), Refusal> {
        if self.allows(addr) {
            Ok(())
        } else {
            Err(Refusal::Address {
                host: host.to_owned(),
                refused: vec![(addr, AddressKind::of(addr))],
            })
        }
    }

    /// Checks `url` without resolving its host: a user instance must use `https`, and a host that
    /// is an IP address, or `localhost`, must be allowed. Other names are checked as they resolve
    /// ([`resolver`](Self::resolver)).
    ///
    /// # Errors
    ///
    /// Why a user instance may not connect to `url`.
    pub fn check_url(&self, url: &Url) -> Result<(), Refusal> {
        if !self.is_restricted() {
            return Ok(());
        }
        if url.scheme() != "https" {
            return Err(Refusal::Scheme(url.scheme().to_owned()));
        }
        match url.host() {
            Some(Host::Ipv4(v4)) => self.check_addr(&v4.to_string(), IpAddr::V4(v4)),
            Some(Host::Ipv6(v6)) => self.check_addr(&v6.to_string(), IpAddr::V6(v6)),
            Some(Host::Domain(domain)) if is_localhost(domain) => {
                // It resolves to the IPv4 or the IPv6 loopback address, whichever the system
                // gives first.
                if self.allows(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    || self.allows(IpAddr::V6(Ipv6Addr::LOCALHOST))
                {
                    Ok(())
                } else {
                    self.check_addr(&normalize_host(domain), IpAddr::V4(Ipv4Addr::LOCALHOST))
                }
            }
            Some(Host::Domain(_)) => Ok(()),
            None => Err(Refusal::NoHost),
        }
    }

    /// [`check_url`](Self::check_url), and then the addresses the host name resolves to, for when
    /// a user saves an instance. A name that doesn't resolve isn't refused: the connection
    /// reports that. The check at connection time doesn't rely on this one, since a name's
    /// addresses can change.
    ///
    /// # Errors
    ///
    /// Why a user instance may not connect to `url`.
    pub async fn check_saved(&self, url: &Url) -> Result<(), Refusal> {
        self.check_url(url)?;
        if self.is_restricted()
            && let Some(Host::Domain(domain)) = url.host()
            && !is_localhost(domain)
        {
            let host = normalize_host(domain);
            let port = url.port_or_known_default().unwrap_or(443);
            let lookup = tokio::time::timeout(
                SAVE_LOOKUP_TIMEOUT,
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await;
            if let Ok(Ok(addrs)) = lookup {
                self.filter(&host, addrs.collect())?;
            }
        }
        Ok(())
    }

    /// The addresses of `resolved`, the ones of `host` that are allowed.
    ///
    /// # Errors
    ///
    /// None are allowed.
    fn filter(&self, host: &str, resolved: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, Refusal> {
        if !self.is_restricted() || resolved.is_empty() {
            return Ok(resolved);
        }
        let (allowed, refused): (Vec<SocketAddr>, Vec<SocketAddr>) = resolved
            .into_iter()
            .partition(|addr| self.allows(addr.ip()));
        if !allowed.is_empty() {
            return Ok(allowed);
        }
        let mut refused: Vec<(IpAddr, AddressKind)> = refused
            .iter()
            .map(|addr| (addr.ip(), AddressKind::of(addr.ip())))
            .collect();
        refused.sort_by_key(|(addr, _)| *addr);
        refused.dedup();
        Err(Refusal::Address {
            host: host.to_owned(),
            refused,
        })
    }

    /// A resolver for a `reqwest` client that gives only the allowed addresses of a name.
    /// `reqwest` connects to an IP address in a URL without resolving, so also
    /// [`check_url`](Self::check_url) the URL, and each redirect
    /// ([`redirect_policy`](Self::redirect_policy)).
    pub fn resolver(&self) -> Arc<impl Resolve + use<>> {
        Arc::new(FilteringResolver(self.clone()))
    }

    /// A redirect policy that follows at most `max` redirects, and refuses one to a URL that
    /// [`check_url`](Self::check_url) refuses. Each redirect's host name is then resolved through
    /// [`resolver`](Self::resolver).
    pub fn redirect_policy(&self, max: usize) -> reqwest::redirect::Policy {
        let policy = self.clone();
        reqwest::redirect::Policy::custom(move |attempt| {
            if let Err(refusal) = policy.check_url(attempt.url()) {
                let redirect = Refusal::Redirect(Box::new(refusal));
                attempt.error(redirect)
            } else if attempt.previous().len() > max {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        })
    }

    /// `builder` with this policy: for the user policy, the [`resolver`](Self::resolver), HTTPS
    /// only (which also refuses a redirect to `http://`), and no proxy. The caller sets the
    /// redirect policy, and checks the URL ([`check_url`](Self::check_url)) of each request that
    /// isn't to a fixed, checked one.
    pub fn apply(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if self.is_restricted() {
            builder
                .dns_resolver(self.resolver())
                .https_only(true)
                .no_proxy()
        } else {
            builder
        }
    }
}

/// Resolves names with the system resolver, and gives only the addresses a policy allows.
struct FilteringResolver(AddressPolicy);

impl Resolve for FilteringResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.0.clone();
        Box::pin(async move {
            let host = normalize_host(name.as_str());
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed = policy.filter(&host, resolved)?;
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

/// Why a user instance may not connect to a URL or an address. The message says what is refused
/// and how an admin can allow it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// `host` is, or resolves only to, addresses that aren't allowed.
    Address {
        /// The host as written in the URL.
        host: String,
        /// The addresses refused, each with its kind.
        refused: Vec<(IpAddr, AddressKind)>,
    },
    /// The URL isn't `https`.
    Scheme(String),
    /// The URL has no host.
    NoHost,
    /// A redirect to a URL that is refused.
    Redirect(Box<Refusal>),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address { host, refused } => {
                match refused.as_slice() {
                    [(addr, kind)] if host == &addr.to_string() => write!(f, "{addr} is {kind}")?,
                    [(addr, kind)] => write!(f, "{host} is {addr}, {kind}")?,
                    _ => {
                        write!(f, "{host} resolves only to addresses that aren't allowed: ")?;
                        for (index, (addr, kind)) in refused.iter().enumerate() {
                            let separator = if index == 0 { "" } else { ", " };
                            write!(f, "{separator}{addr} ({})", kind.name())?;
                        }
                    }
                }
                f.write_str(
                    ". Instances that users create can reach only public addresses. An \
                     administrator can allow a network by adding it to `[core] user_networks` in \
                     doozers.toml",
                )
            }
            Self::Scheme(scheme) => write!(
                f,
                "instances that users create must use `https://`, not `{scheme}://`"
            ),
            Self::NoHost => f.write_str("the URL has no host"),
            Self::Redirect(refusal) => write!(f, "a redirect is refused: {refusal}"),
        }
    }
}

impl std::error::Error for Refusal {}

impl Refusal {
    /// The refusal that `error` is or has among its sources. The resolver's refusal and a
    /// redirect's reach the caller inside the HTTP client's error, so a caller that maps errors
    /// looks here to tell them from a failure to connect.
    pub fn in_chain<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Self> {
        let mut current = Some(error);
        while let Some(error) = current {
            if let Some(refusal) = error.downcast_ref::<Self>() {
                return Some(refusal);
            }
            current = error.source();
        }
        None
    }
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        Self::InvalidRequest(refusal.to_string())
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    fn user(networks: &[&str]) -> AddressPolicy {
        AddressPolicy::user(networks.iter().map(|text| text.parse::<Cidr>().unwrap()))
    }

    fn url(text: &str) -> Url {
        text.parse().unwrap()
    }

    fn refusal(policy: &AddressPolicy, text: &str) -> String {
        policy.check_url(&url(text)).unwrap_err().to_string()
    }

    #[test]
    fn ranges_parse_and_contain() {
        let net: Cidr = "10.1.2.3/8".parse().unwrap();
        assert_eq!(net.to_string(), "10.0.0.0/8");
        assert!(net.contains("10.255.0.1".parse().unwrap()));
        assert!(!net.contains("11.0.0.1".parse().unwrap()));
        assert!(!net.contains("::ffff:10.0.0.1".parse().unwrap()));
        let everything: Cidr = "0.0.0.0/0".parse().unwrap();
        assert!(everything.contains("203.0.113.9".parse().unwrap()));
        let one: Cidr = "192.168.1.7".parse().unwrap();
        assert_eq!(one.to_string(), "192.168.1.7/32");
        assert!(one.contains("192.168.1.7".parse().unwrap()));
        assert!(!one.contains("192.168.1.8".parse().unwrap()));
        let v6: Cidr = "fd00::/8".parse().unwrap();
        assert!(v6.contains("fd12:3456::1".parse().unwrap()));
        assert!(!v6.contains("fe80::1".parse().unwrap()));
        assert!(!v6.contains("10.0.0.1".parse().unwrap()));
        for bad in [
            "",
            "10.0.0.0/33",
            "fd00::/129",
            "10.0.0.0/",
            "nope",
            "10.0.0.0/8/8",
            "/8",
        ] {
            let error = bad.parse::<Cidr>().unwrap_err();
            assert!(error.contains("is not an IP range"), "{bad}: {error}");
        }
    }

    #[test]
    fn the_user_policy_allows_only_public_addresses() {
        let policy = AddressPolicy::user([]);
        for addr in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(policy.allows(addr.parse().unwrap()), "{addr}");
        }
        for addr in [
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "10.0.0.1",
            "172.16.5.5",
            "192.168.0.10",
            "100.64.0.1",
            "fd00::1",
            "169.254.169.254",
            "fe80::1",
            "0.0.0.0",
            "::",
            "255.255.255.255",
            "224.0.0.1",
            "ff02::1",
            "240.0.0.1",
            "192.0.2.1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:a00:1::1",
        ] {
            assert!(!policy.allows(addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn an_allowed_network_allows_its_addresses_and_only_those() {
        let policy = user(&["10.20.0.0/16", "fd00:1::/32"]);
        assert!(policy.allows("10.20.5.6".parse().unwrap()));
        assert!(policy.allows("fd00:1::9".parse().unwrap()));
        // The IPv4 address an IPv6 address carries is what counts.
        assert!(policy.allows("::ffff:10.20.5.6".parse().unwrap()));
        assert!(!policy.allows("10.21.0.1".parse().unwrap()));
        assert!(!policy.allows("::ffff:10.21.0.1".parse().unwrap()));
        assert!(!policy.allows("127.0.0.1".parse().unwrap()));
        assert!(!policy.allows("169.254.169.254".parse().unwrap()));
        assert!(!policy.allows("fd00:2::1".parse().unwrap()));
        // The admin can allow any address they name, cloud metadata included.
        assert!(user(&["169.254.169.254"]).allows("169.254.169.254".parse().unwrap()));
    }

    #[test]
    fn the_unrestricted_policy_allows_everything() {
        let policy = AddressPolicy::unrestricted();
        assert!(!policy.is_restricted());
        for addr in ["127.0.0.1", "10.0.0.1", "169.254.169.254", "::1", "0.0.0.0"] {
            assert!(policy.allows(addr.parse().unwrap()), "{addr}");
        }
        for text in [
            "http://127.0.0.1:11434/v1",
            "http://localhost/mcp",
            "http://10.0.0.5/mcp",
            "ftp://example.com/",
        ] {
            assert_eq!(policy.check_url(&url(text)), Ok(()), "{text}");
        }
    }

    #[test]
    fn a_url_with_an_address_that_isnt_allowed_is_refused_naming_it() {
        let policy = AddressPolicy::user([]);
        for (text, address, kind) in [
            ("https://127.0.0.1/mcp", "127.0.0.1", "loopback"),
            ("https://[::1]/mcp", "::1", "loopback"),
            ("https://10.0.0.5:8443/mcp", "10.0.0.5", "private"),
            ("https://192.168.1.1/", "192.168.1.1", "private"),
            ("https://[fd00::7]/", "fd00::7", "private"),
            (
                "https://169.254.169.254/latest/meta-data",
                "169.254.169.254",
                "link-local",
            ),
            ("https://[fe80::1]/", "fe80::1", "link-local"),
            ("https://0.0.0.0/", "0.0.0.0", "unspecified"),
            ("https://255.255.255.255/", "255.255.255.255", "broadcast"),
            ("https://224.0.0.1/", "224.0.0.1", "multicast"),
            ("https://240.0.0.1/", "240.0.0.1", "reserved"),
            // Forms of 127.0.0.1 that the URL parser reads as that address.
            ("https://2130706433/", "127.0.0.1", "loopback"),
            ("https://0x7f.1/", "127.0.0.1", "loopback"),
            ("https://[::ffff:7f00:1]/", "::ffff:127.0.0.1", "loopback"),
            (
                "https://[::ffff:169.254.169.254]/",
                "::ffff:169.254.169.254",
                "link-local",
            ),
        ] {
            let message = refusal(&policy, text);
            assert!(message.contains(address), "{text}: {message}");
            assert!(message.contains(kind), "{text}: {message}");
            assert!(
                message.contains("`[core] user_networks`"),
                "{text}: {message}"
            );
        }
        let message = refusal(&policy, "https://localhost:8080/mcp");
        assert!(
            message.contains("localhost is 127.0.0.1, a loopback"),
            "{message}"
        );
        let message = refusal(&policy, "https://api.localhost./mcp");
        assert!(message.contains("api.localhost"), "{message}");
        for public in [
            "https://8.8.8.8/",
            "https://example.com/mcp",
            "https://[2606:4700::1]/",
        ] {
            assert_eq!(policy.check_url(&url(public)), Ok(()), "{public}");
        }
    }

    #[test]
    fn plain_http_is_refused() {
        let policy = user(&["10.0.0.0/8"]);
        for text in [
            "http://example.com/mcp",
            "http://10.0.0.5/mcp",
            "ftp://example.com/",
        ] {
            let message = refusal(&policy, text);
            assert!(message.contains("must use `https://`"), "{text}: {message}");
        }
        assert_eq!(policy.check_url(&url("https://10.0.0.5/mcp")), Ok(()));
    }

    #[test]
    fn an_allowed_network_allows_urls_in_it() {
        let policy = user(&["10.20.0.0/16", "127.0.0.0/8"]);
        assert_eq!(policy.check_url(&url("https://10.20.1.2/mcp")), Ok(()));
        assert_eq!(policy.check_url(&url("https://localhost/mcp")), Ok(()));
        assert!(refusal(&policy, "https://10.21.1.2/mcp").contains("10.21.1.2"));
        assert!(refusal(&policy, "https://169.254.169.254/").contains("link-local"));
        // Allowing `::1` is enough for `localhost`: it resolves to both.
        assert_eq!(user(&["::1"]).check_url(&url("https://localhost/")), Ok(()));
    }

    #[test]
    fn a_resolved_address_that_isnt_allowed_is_dropped() {
        let policy = user(&["10.20.0.0/16"]);
        let socket = |addr: &str| SocketAddr::new(addr.parse().unwrap(), 0);
        // Only some are allowed: the others are never connected to.
        let resolved = vec![socket("10.0.0.5"), socket("10.20.0.5"), socket("8.8.8.8")];
        assert_eq!(
            policy.filter("db.example.com", resolved).unwrap(),
            [socket("10.20.0.5"), socket("8.8.8.8")]
        );
        // None are: the connection is refused, naming the addresses.
        let resolved = vec![socket("10.0.0.5"), socket("127.0.0.1"), socket("10.0.0.5")];
        let refusal = policy.filter("intranet.example.com", resolved).unwrap_err();
        let message = refusal.to_string();
        assert!(
            message.contains("intranet.example.com resolves only to"),
            "{message}"
        );
        assert!(message.contains("10.0.0.5 (private)"), "{message}");
        assert!(message.contains("127.0.0.1 (loopback)"), "{message}");
        assert!(message.contains("`[core] user_networks`"), "{message}");
        let single = policy
            .filter("intranet.example.com", vec![socket("10.0.0.5")])
            .unwrap_err()
            .to_string();
        assert!(
            single.contains("intranet.example.com is 10.0.0.5, a private address"),
            "{single}"
        );
        // The unrestricted policy keeps all of them.
        let all = vec![socket("10.0.0.5")];
        assert_eq!(
            AddressPolicy::unrestricted()
                .filter("x", all.clone())
                .unwrap(),
            all
        );
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_an_address_that_isnt_allowed_is_refused() {
        // `localhost` resolves to loopback addresses, by the system resolver.
        let policy = AddressPolicy::user([]);
        let resolver = policy.resolver();
        let error = match resolver.resolve("localhost".parse().unwrap()).await {
            Ok(_) => panic!("localhost resolved for the user policy"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("loopback"), "{error}");
        assert!(error.contains("`[core] user_networks`"), "{error}");

        let allowed = user(&["127.0.0.0/8", "::1/128"]);
        assert!(
            allowed
                .resolver()
                .resolve("localhost".parse().unwrap())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn saving_a_url_refuses_what_check_url_refuses() {
        let policy = AddressPolicy::user([]);
        let error = policy
            .check_saved(&url("https://localhost/mcp"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("loopback"), "{error}");
        let error = policy
            .check_saved(&url("http://example.com/mcp"))
            .await
            .unwrap_err();
        assert!(matches!(error, Refusal::Scheme(_)), "{error}");
        let error = policy
            .check_saved(&url("https://10.0.0.5/mcp"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("10.0.0.5"), "{error}");
        assert_eq!(
            policy.check_saved(&url("https://8.8.8.8/mcp")).await,
            Ok(())
        );
        // A global instance is never refused.
        let global = AddressPolicy::unrestricted();
        assert_eq!(
            global.check_saved(&url("http://127.0.0.1:11434/v1")).await,
            Ok(())
        );
        assert_eq!(
            global.check_saved(&url("http://localhost/mcp")).await,
            Ok(())
        );
    }

    /// A server on loopback that answers each connection's first request with `response`.
    async fn serve(response: String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        port
    }

    fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    /// A client for the user policy with `networks` allowed, but over `http` so it can reach the
    /// test server: the resolver and the redirect policy, without [`AddressPolicy::apply`]'s HTTPS
    /// only.
    fn plain_client(networks: &[&str], redirects: bool) -> reqwest::Client {
        let policy = user(networks);
        let redirect = if redirects {
            policy.redirect_policy(5)
        } else {
            reqwest::redirect::Policy::none()
        };
        reqwest::Client::builder()
            .dns_resolver(policy.resolver())
            .redirect(redirect)
            .no_proxy()
            .build()
            .unwrap()
    }

    fn chain(error: &dyn std::error::Error) -> String {
        let mut text = error.to_string();
        let mut source = error.source();
        while let Some(error) = source {
            text.push_str(": ");
            text.push_str(&error.to_string());
            source = error.source();
        }
        text
    }

    #[tokio::test]
    async fn a_client_refuses_a_name_that_resolves_to_an_address_that_isnt_allowed() {
        let port =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into())
                .await;
        let error = plain_client(&[], false)
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap_err();
        let text = chain(&error);
        assert!(text.contains("loopback"), "{text}");
        assert!(text.contains("`[core] user_networks`"), "{text}");
        assert!(matches!(
            Refusal::in_chain(&error),
            Some(Refusal::Address { .. })
        ));

        let response = plain_client(&["127.0.0.0/8", "::1/128"], false)
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_redirect_to_an_address_that_isnt_allowed_is_refused() {
        // The server is on loopback, which this client allows. What it redirects to isn't.
        for (location, expected) in [
            ("https://10.0.0.5/admin", "10.0.0.5"),
            ("https://169.254.169.254/latest/meta-data/", "link-local"),
            ("https://[::1]/", "loopback"),
            ("http://203.0.113.9/", "must use `https://`"),
        ] {
            let port = serve(redirect_to(location)).await;
            let error = plain_client(&["127.0.0.0/8"], true)
                .get(format!("http://127.0.0.1:{port}/"))
                .send()
                .await
                .unwrap_err();
            let text = chain(&error);
            assert!(error.is_redirect(), "{location}: {text}");
            assert!(text.contains("a redirect is refused"), "{location}: {text}");
            assert!(text.contains(expected), "{location}: {text}");
        }
    }

    #[tokio::test]
    async fn apply_installs_the_resolver_and_https_only_on_a_user_client() {
        let port =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into())
                .await;
        let builder = || crate::net::tls_client_builder().unwrap();

        // `https_only` is turned off so the request is made, and the resolver is what refuses.
        let client = user(&[])
            .apply(builder())
            .https_only(false)
            .build()
            .unwrap();
        let error = client
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap_err();
        let text = chain(&error);
        assert!(text.contains("loopback"), "{text}");
        assert!(text.contains("`[core] user_networks`"), "{text}");
        assert!(Refusal::in_chain(&error).is_some(), "{text}");

        // Left as `apply` sets it, the client refuses `http` itself.
        let client = user(&["127.0.0.0/8", "::1/128"])
            .apply(builder())
            .build()
            .unwrap();
        let error = client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(error.is_builder(), "{}", chain(&error));

        // A global client is not filtered.
        let client = AddressPolicy::unrestricted()
            .apply(builder())
            .build()
            .unwrap();
        let response = client
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
    }
}

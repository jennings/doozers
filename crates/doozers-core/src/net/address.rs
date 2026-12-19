//! What kind of network an IP address is on, and the host name forms that always mean one.
//!
//! The rules about which addresses Doozers may connect to are built on this: an address is public
//! unless it is loopback, private, link-local (which includes the cloud instance metadata
//! address), unspecified, broadcast, multicast, or otherwise reserved. IPv6 addresses that carry an
//! IPv4 address (IPv4-mapped, NAT64, IPv4-compatible, and 6to4 forms) are classed by the IPv4
//! address they carry.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// What kind of network an address is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AddressKind {
    /// Anything not listed below: reachable over the Internet.
    Public,
    /// `127.0.0.0/8` and `::1`.
    Loopback,
    /// RFC 1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), carrier-grade NAT
    /// (`100.64.0.0/10`), and IPv6 unique local addresses (`fc00::/7`).
    Private,
    /// `169.254.0.0/16`, which holds the cloud instance metadata address, and `fe80::/10`.
    LinkLocal,
    /// `0.0.0.0` and `::`.
    Unspecified,
    /// `255.255.255.255`.
    Broadcast,
    /// `224.0.0.0/4` and `ff00::/8`.
    Multicast,
    /// Set aside by the IETF, or used for documentation or benchmarking.
    Reserved,
}

impl AddressKind {
    /// The kind of network `addr` is on.
    pub fn of(addr: IpAddr) -> Self {
        match addr {
            IpAddr::V4(v4) => Self::of_v4(v4),
            IpAddr::V6(v6) => match embedded_v4(v6) {
                Some(v4) => Self::of_v4(v4),
                None => Self::of_v6(v6),
            },
        }
    }

    fn of_v4(addr: Ipv4Addr) -> Self {
        let [a, b, c, _] = addr.octets();
        if addr.is_loopback() {
            Self::Loopback
        } else if addr.is_private() || (a == 100 && (64..=127).contains(&b)) {
            Self::Private
        } else if addr.is_link_local() {
            Self::LinkLocal
        } else if addr.is_unspecified() {
            Self::Unspecified
        } else if addr.is_broadcast() {
            Self::Broadcast
        } else if addr.is_multicast() {
            Self::Multicast
        } else if addr.is_documentation()
            || a == 0
            || a >= 240
            || (a == 198 && matches!(b, 18 | 19))
            || (a == 192 && b == 0 && c == 0)
            || (a == 192 && b == 88 && c == 99)
        {
            Self::Reserved
        } else {
            Self::Public
        }
    }

    fn of_v6(addr: Ipv6Addr) -> Self {
        let segments = addr.segments();
        if addr.is_loopback() {
            Self::Loopback
        } else if (segments[0] & 0xfe00) == 0xfc00 {
            Self::Private
        } else if (segments[0] & 0xffc0) == 0xfe80 {
            Self::LinkLocal
        } else if addr.is_unspecified() {
            Self::Unspecified
        } else if addr.is_multicast() {
            Self::Multicast
        } else if (segments[0] & 0xffc0) == 0xfec0 {
            // Site-local, deprecated: used like a private network where it is used at all.
            Self::Private
        } else if (segments[0] & 0xe000) != 0x2000
            || segments[..2] == [0x2001, 0x0db8]
            || segments[..2] == [0x2001, 0]
            || (segments[0] == 0x3fff && segments[1] & 0xf000 == 0)
        {
            // Outside `2000::/3`, which holds every global unicast address assigned so far, or
            // documentation, or Teredo, which carries an obfuscated IPv4 address.
            Self::Reserved
        } else {
            Self::Public
        }
    }

    /// Whether this is [`Public`](Self::Public).
    pub fn is_public(self) -> bool {
        self == Self::Public
    }
}

impl AddressKind {
    /// What the kind is called in an error message: `loopback`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Loopback => "loopback",
            Self::Private => "private",
            Self::LinkLocal => "link-local",
            Self::Unspecified => "unspecified",
            Self::Broadcast => "broadcast",
            Self::Multicast => "multicast",
            Self::Reserved => "reserved",
        }
    }
}

impl fmt::Display for AddressKind {
    /// `a loopback address`, `an unspecified address`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let article = if *self == Self::Unspecified {
            "an"
        } else {
            "a"
        };
        write!(f, "{article} {} address", self.name())
    }
}

/// The IPv4 address an IPv6 address carries (mapped, NAT64, compatible, 6to4), if any.
pub(crate) fn embedded_v4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let [a, b, c, d, e, f, g, h] = addr.segments();
    let low = Ipv4Addr::from((u32::from(g) << 16) | u32::from(h));
    match [a, b, c, d, e, f] {
        [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => Some(low),
        [0, 0, 0, 0, 0, 0] if !addr.is_loopback() && !addr.is_unspecified() => Some(low),
        [0x2002, ..] => Some(Ipv4Addr::from((u32::from(b) << 16) | u32::from(c))),
        _ => None,
    }
}

/// A host name in the form it is compared in: no trailing dot, lower case.
pub(crate) fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether `domain` is `localhost` or a name under it, which always means loopback.
pub(crate) fn is_localhost(domain: &str) -> bool {
    let domain = normalize_host(domain);
    domain == "localhost" || domain.ends_with(".localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(addr: &str) -> AddressKind {
        AddressKind::of(addr.parse().unwrap())
    }

    #[test]
    fn classifies_ipv4() {
        for (addr, expected) in [
            ("8.8.8.8", AddressKind::Public),
            ("1.1.1.1", AddressKind::Public),
            ("127.0.0.1", AddressKind::Loopback),
            ("127.255.255.254", AddressKind::Loopback),
            ("10.0.0.1", AddressKind::Private),
            ("172.16.0.1", AddressKind::Private),
            ("172.31.255.255", AddressKind::Private),
            ("172.32.0.1", AddressKind::Public),
            ("192.168.1.1", AddressKind::Private),
            ("100.64.0.1", AddressKind::Private),
            ("100.127.255.255", AddressKind::Private),
            ("100.128.0.1", AddressKind::Public),
            ("169.254.169.254", AddressKind::LinkLocal),
            ("0.0.0.0", AddressKind::Unspecified),
            ("255.255.255.255", AddressKind::Broadcast),
            ("224.0.0.1", AddressKind::Multicast),
            ("239.255.255.250", AddressKind::Multicast),
            ("0.1.2.3", AddressKind::Reserved),
            ("240.0.0.1", AddressKind::Reserved),
            ("192.0.2.1", AddressKind::Reserved),
            ("198.18.0.1", AddressKind::Reserved),
            ("192.0.0.8", AddressKind::Reserved),
            ("192.88.99.1", AddressKind::Reserved),
        ] {
            assert_eq!(kind(addr), expected, "{addr}");
        }
    }

    #[test]
    fn classifies_ipv6() {
        for (addr, expected) in [
            ("2606:4700:4700::1111", AddressKind::Public),
            ("::1", AddressKind::Loopback),
            ("fd00::1", AddressKind::Private),
            ("fc00::1", AddressKind::Private),
            ("fe80::1", AddressKind::LinkLocal),
            ("::", AddressKind::Unspecified),
            ("ff02::1", AddressKind::Multicast),
            ("2001:db8::1", AddressKind::Reserved),
            ("2001::1", AddressKind::Reserved),
            ("3fff::1", AddressKind::Reserved),
            ("fec0::1", AddressKind::Private),
            ("100::1", AddressKind::Reserved),
            ("64:ff9b:1::1", AddressKind::Reserved),
            ("5f00::1", AddressKind::Reserved),
        ] {
            assert_eq!(kind(addr), expected, "{addr}");
        }
    }

    #[test]
    fn an_ipv6_address_that_carries_an_ipv4_address_is_classed_by_it() {
        for (addr, expected) in [
            ("::ffff:127.0.0.1", AddressKind::Loopback),
            ("::ffff:10.0.0.1", AddressKind::Private),
            ("::ffff:169.254.169.254", AddressKind::LinkLocal),
            ("::ffff:8.8.8.8", AddressKind::Public),
            ("64:ff9b::7f00:1", AddressKind::Loopback),
            ("64:ff9b::a9fe:a9fe", AddressKind::LinkLocal),
            ("::127.0.0.1", AddressKind::Loopback),
            ("2002:7f00:1::1", AddressKind::Loopback),
            ("2002:a00:1::1", AddressKind::Private),
        ] {
            assert_eq!(kind(addr), expected, "{addr}");
        }
    }

    #[test]
    fn localhost_names() {
        for name in ["localhost", "LOCALHOST.", "api.localhost", "a.b.localhost."] {
            assert!(is_localhost(name), "{name}");
        }
        for name in ["example.com", "localhost.example.com", "notlocalhost"] {
            assert!(!is_localhost(name), "{name}");
        }
    }
}

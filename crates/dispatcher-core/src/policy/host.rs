//! Host patterns of policy rules: exact names, `*.suffix` wildcards, IP
//! addresses and CIDR ranges, and the `loopback` and `private` keywords.
//!
//! Hostnames are never resolved: `private` matches IP literals only, so a
//! name can't be made to match by pointing its DNS at a private address
//! (and checking a rule costs no lookup).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

/// One entry of a rule's `host` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    /// `*`: any host the request names (not an unresolved one).
    Any,
    /// `loopback`: `localhost`, `*.localhost`, `127.0.0.0/8` and `::1`.
    Loopback,
    /// `private`: RFC 1918 (`10/8`, `172.16/12`, `192.168/16`), link-local
    /// (`169.254/16`, `fe80::/10`) and unique local IPv6 (`fc00::/7`)
    /// addresses.
    Private,
    /// `*.example.com`: any subdomain of `example.com`, at any depth (not
    /// `example.com` itself).
    Suffix(String),
    /// `api.example.com`: this name only.
    Exact(String),
    /// `10.1.0.0/16` (an address alone is a /32 or /128).
    Cidr(IpAddr, u8),
}

/// A host pattern that doesn't parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostPatternError {
    #[error("empty host pattern")]
    Empty,
    #[error(
        "{0:?}: ports aren't matched; write the host alone (e.g. \"localhost\" instead of \"localhost:3000\")"
    )]
    Port(String),
    #[error("{0:?}: `*` is only allowed alone or as a leading `*.` (e.g. \"*.example.com\")")]
    Wildcard(String),
    #[error("{0:?}: invalid CIDR range (expected e.g. \"10.0.0.0/8\" or \"fd00::/8\")")]
    Cidr(String),
    #[error("{0:?}: not a host name, IP address, CIDR range, `loopback`, `private` or `*`")]
    Invalid(String),
}

impl FromStr for HostPattern {
    type Err = HostPatternError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let p = s.trim().to_ascii_lowercase();
        if p.is_empty() {
            return Err(HostPatternError::Empty);
        }
        match p.as_str() {
            "*" => return Ok(Self::Any),
            "loopback" => return Ok(Self::Loopback),
            "private" => return Ok(Self::Private),
            _ => {}
        }
        if p.contains("://") {
            return Err(HostPatternError::Invalid(s.to_owned()));
        }
        if let Some((addr, bits)) = p.split_once('/') {
            let addr: IpAddr = strip_brackets(addr)
                .parse()
                .map_err(|_| HostPatternError::Cidr(s.to_owned()))?;
            let bits: u8 = bits
                .parse()
                .map_err(|_| HostPatternError::Cidr(s.to_owned()))?;
            let max = if addr.is_ipv4() { 32 } else { 128 };
            if bits > max {
                return Err(HostPatternError::Cidr(s.to_owned()));
            }
            return Ok(Self::Cidr(addr, bits));
        }
        if let Ok(ip) = strip_brackets(&p).parse::<IpAddr>() {
            let bits = if ip.is_ipv4() { 32 } else { 128 };
            return Ok(Self::Cidr(ip, bits));
        }
        if p.contains(':') {
            return Err(HostPatternError::Port(s.to_owned()));
        }
        if let Some(suffix) = p.strip_prefix("*.") {
            if suffix.contains('*') || !is_host_name(suffix) {
                return Err(HostPatternError::Wildcard(s.to_owned()));
            }
            return Ok(Self::Suffix(suffix.to_owned()));
        }
        if p.contains('*') {
            return Err(HostPatternError::Wildcard(s.to_owned()));
        }
        if !is_host_name(&p) {
            return Err(HostPatternError::Invalid(s.to_owned()));
        }
        Ok(Self::Exact(p.trim_end_matches('.').to_owned()))
    }
}

impl fmt::Display for HostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str("*"),
            Self::Loopback => f.write_str("loopback"),
            Self::Private => f.write_str("private"),
            Self::Suffix(s) => write!(f, "*.{s}"),
            Self::Exact(h) => f.write_str(h),
            Self::Cidr(ip, bits) if (ip.is_ipv4() && *bits == 32) || *bits == 128 => {
                write!(f, "{ip}")
            }
            Self::Cidr(ip, bits) => write!(f, "{ip}/{bits}"),
        }
    }
}

impl HostPattern {
    /// Whether `host` (lowercase, IPv6 without brackets, as
    /// [`normalize_host`] returns it) matches.
    pub fn matches(&self, host: &str) -> bool {
        let ip = host.parse::<IpAddr>().ok();
        match self {
            Self::Any => true,
            Self::Loopback => match ip {
                Some(ip) => is_loopback(ip),
                None => host == "localhost" || host.ends_with(".localhost"),
            },
            Self::Private => ip.is_some_and(is_private),
            Self::Suffix(suffix) => {
                ip.is_none()
                    && host.len() > suffix.len() + 1
                    && host.ends_with(suffix.as_str())
                    && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
            }
            Self::Exact(name) => host == name,
            Self::Cidr(net, bits) => ip.is_some_and(|ip| in_cidr(ip, *net, *bits)),
        }
    }
}

/// A URL host as rules see it: lowercase, without a trailing dot, IPv6
/// without brackets, IPv4-mapped IPv6 as IPv4.
pub fn normalize_host(host: &str) -> String {
    let host = strip_brackets(host)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match host.parse::<Ipv6Addr>() {
        Ok(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
        Err(_) => host,
    }
}

fn strip_brackets(s: &str) -> &str {
    s.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(s)
}

fn is_host_name(s: &str) -> bool {
    let s = s.trim_end_matches('.');
    !s.is_empty()
        && s.split('.').all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_v4(v4);
            }
            let first = v6.segments()[0];
            // fc00::/7 (unique local) and fe80::/10 (link-local).
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

fn is_private_v4(v4: Ipv4Addr) -> bool {
    v4.is_private() || v4.is_link_local()
}

fn in_cidr(ip: IpAddr, net: IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            (u32::from(ip) & mask) == (u32::from(net) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            (u128::from(ip) & mask) == (u128::from(net) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V4(_)) => ip
            .to_ipv4_mapped()
            .is_some_and(|v4| in_cidr(IpAddr::V4(v4), net, bits)),
        (IpAddr::V4(_), IpAddr::V6(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, host: &str) -> bool {
        pattern
            .parse::<HostPattern>()
            .unwrap()
            .matches(&normalize_host(host))
    }

    #[test]
    fn keywords() {
        for host in [
            "localhost",
            "api.localhost",
            "127.0.0.1",
            "127.8.9.1",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(m("loopback", host), "{host}");
        }
        for host in ["localhost.example.com", "10.0.0.1", "example.com"] {
            assert!(!m("loopback", host), "{host}");
        }
        for host in [
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.1",
            "192.168.1.20",
            "169.254.10.10",
            "fd12:3456::1",
            "[fc00::1]",
            "fe80::1",
            "::ffff:192.168.0.1",
        ] {
            assert!(m("private", host), "{host}");
        }
        for host in [
            "172.32.0.1",
            "11.0.0.1",
            "8.8.8.8",
            "2001:db8::1",
            "127.0.0.1",
            "internal.corp",
            "100.64.0.1",
        ] {
            assert!(!m("private", host), "{host}");
        }
    }

    #[test]
    fn names_and_wildcards() {
        assert!(m("api.example.com", "API.Example.com"));
        assert!(m("api.example.com", "api.example.com."));
        assert!(!m("api.example.com", "x.api.example.com"));
        assert!(m("*.example.com", "api.example.com"));
        assert!(m("*.example.com", "a.b.example.com"));
        assert!(!m("*.example.com", "example.com"));
        assert!(!m("*.example.com", "badexample.com"));
        assert!(m("*.local", "printer.local"));
        assert!(m("*.test", "myapp.test"));
        assert!(m("*", "anything.example"));
    }

    #[test]
    fn cidr() {
        assert!(m("10.1.0.0/16", "10.1.200.3"));
        assert!(!m("10.1.0.0/16", "10.2.0.1"));
        assert!(m("100.64.0.0/10", "100.100.1.1"));
        assert!(m("0.0.0.0/0", "8.8.8.8"));
        assert!(m("203.0.113.7", "203.0.113.7"));
        assert!(!m("203.0.113.7", "203.0.113.8"));
        assert!(m("fd00::/8", "fd00:1::2"));
        assert!(m("10.0.0.0/8", "::ffff:10.0.0.1"));
        assert!(!m("10.0.0.0/8", "example.com"));
    }

    #[test]
    fn errors() {
        assert_eq!(
            "localhost:3000".parse::<HostPattern>(),
            Err(HostPatternError::Port("localhost:3000".into()))
        );
        assert!(matches!(
            "api.*.com".parse::<HostPattern>(),
            Err(HostPatternError::Wildcard(_))
        ));
        assert!(matches!(
            "10.0.0.0/33".parse::<HostPattern>(),
            Err(HostPatternError::Cidr(_))
        ));
        assert!(matches!(
            "http://x".parse::<HostPattern>(),
            Err(HostPatternError::Invalid(_))
        ));
        assert!(matches!(
            "a b".parse::<HostPattern>(),
            Err(HostPatternError::Invalid(_))
        ));
        assert_eq!("".parse::<HostPattern>(), Err(HostPatternError::Empty));
    }

    #[test]
    fn display_round_trips() {
        for p in [
            "*",
            "loopback",
            "private",
            "*.example.com",
            "api.example.com",
            "10.0.0.0/8",
            "::1",
            "1.2.3.4",
        ] {
            assert_eq!(p.parse::<HostPattern>().unwrap().to_string(), p);
        }
    }
}

//! CIDR helpers used for trusted proxies.

use std::net::IpAddr;

use ipnet::IpNet;

use crate::error::ConfigError;

/// Parses a CIDR specification such as `192.168.0.0/24` or `::1/128`.
pub fn parse_cidr(input: &str) -> Result<IpNet, ConfigError> {
    input.parse().map_err(|_| {
        ConfigError::Validation(format!(
            "invalid CIDR '{input}': expected an address with a prefix length, e.g. '10.0.0.0/8'"
        ))
    })
}

/// Returns `true` when `address` is contained in any of `networks`.
pub fn address_in_cidrs(networks: &[IpNet], address: IpAddr) -> bool {
    networks.iter().any(|network| network.contains(&address))
}

/// Semantics of the proxy-protocol trust list: an empty list trusts every
/// proxy.
pub fn proxy_is_trusted(networks: &[IpNet], address: IpAddr) -> bool {
    networks.is_empty() || address_in_cidrs(networks, address)
}

/// Semantics of the forwarded client certificate trust list: an empty list
/// trusts no proxy.
pub fn forwarded_proxy_is_trusted(networks: &[IpNet], address: IpAddr) -> bool {
    !networks.is_empty() && address_in_cidrs(networks, address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ipv6() {
        let cidr = parse_cidr("2a02:4780:12:368b::1/128").unwrap();
        assert!(cidr.contains(&"2a02:4780:12:368b::1".parse::<IpAddr>().unwrap()));
        assert!(!cidr.contains(&"2a02:4780:12:368b::2".parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn prefix_matching() {
        let cidr = parse_cidr("192.168.0.0/24").unwrap();
        assert!(cidr.contains(&"192.168.0.55".parse::<IpAddr>().unwrap()));
        assert!(!cidr.contains(&"192.168.1.1".parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn trust_semantics() {
        let none: Vec<IpNet> = Vec::new();
        let addr: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(proxy_is_trusted(&none, addr));
        assert!(!forwarded_proxy_is_trusted(&none, addr));
    }
}

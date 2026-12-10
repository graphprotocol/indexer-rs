// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Finds the caller's address for the DIPs per-IP rate limit, including behind a reverse proxy.

use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

use axum::http::{HeaderMap, Request};
use ipnet::IpNet;
use tonic::transport::server::TcpConnectInfo;
use tower_governor::{errors::GovernorError, key_extractor::KeyExtractor};

/// Keys the DIPs per-IP limit on the caller's address. That is the connection's peer, from the
/// `TcpConnectInfo` tonic adds to TCP connections, unless the peer is a trusted proxy. An IPv6
/// caller is keyed on its /64, the block a single host is usually given and can send from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CallerIpKeyExtractor {
    pub(super) trusted_proxies: Arc<[IpNet]>,
}

impl KeyExtractor for CallerIpKeyExtractor {
    type Key = IpAddr;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, GovernorError> {
        let peer = req
            .extensions()
            .get::<TcpConnectInfo>()
            .and_then(|ci| ci.remote_addr())
            .map(|addr| addr.ip())
            .ok_or(GovernorError::UnableToExtractKey)?;
        Ok(rate_limit_key(caller_ip(
            peer,
            req.headers(),
            &self.trusted_proxies,
        )))
    }
}

/// The caller's /64 for IPv6. IPv4 callers, including IPv4-mapped ones, which `caller_ip` has
/// already turned into IPv4, keep their own address.
fn rate_limit_key(caller: IpAddr) -> IpAddr {
    match caller {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << 64))),
        v4 => v4,
    }
}

/// The caller behind `peer`. For a trusted proxy, that is the last `X-Forwarded-For` entry that
/// is not itself a trusted proxy: a caller can add entries in front, but not change the one its
/// proxy appended. Without a readable entry, the request counts as the last proxy's own.
fn caller_ip(peer: IpAddr, headers: &HeaderMap, trusted_proxies: &[IpNet]) -> IpAddr {
    let trusted = |ip: &IpAddr| trusted_proxies.iter().any(|net| net.contains(ip));
    let mut caller = peer.to_canonical();
    if !trusted(&caller) {
        return caller;
    }
    let entries: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .collect();
    for entry in entries.into_iter().rev() {
        // Whoever wrote an unreadable entry is not trusted, so nothing before it is either.
        let Some(ip) = parse_entry(entry) else {
            break;
        };
        caller = ip;
        if !trusted(&caller) {
            break;
        }
    }
    caller
}

/// Reads 1 `X-Forwarded-For` entry: an address, which some proxies write with a port.
fn parse_entry(entry: &[u8]) -> Option<IpAddr> {
    let entry = std::str::from_utf8(entry).ok()?.trim();
    let ip = entry
        .parse::<IpAddr>()
        .or_else(|_| entry.parse::<SocketAddr>().map(|addr| addr.ip()))
        .ok()?;
    Some(ip.to_canonical())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use rstest::rstest;

    use super::*;

    fn forwarded_for(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[rstest]
    #[case::untrusted_peer_cannot_name_a_caller("203.0.113.7", &["10.0.0.0/8"], &["198.51.100.1"], "203.0.113.7")]
    #[case::trusted_proxy_names_the_caller("10.0.0.1", &["10.0.0.1"], &["203.0.113.7"], "203.0.113.7")]
    #[case::caller_cannot_add_its_own_entry("10.0.0.1", &["10.0.0.1"], &["198.51.100.1, 203.0.113.7"], "203.0.113.7")]
    #[case::chained_trusted_proxies_are_skipped("10.0.0.1", &["10.0.0.0/8"], &["203.0.113.7, 10.0.0.2"], "203.0.113.7")]
    #[case::header_lines_are_read_in_order("10.0.0.1", &["10.0.0.1"], &["198.51.100.1", "203.0.113.7"], "203.0.113.7")]
    #[case::no_header_counts_as_the_proxy("10.0.0.1", &["10.0.0.1"], &[], "10.0.0.1")]
    #[case::unreadable_entry_counts_as_the_last_proxy("10.0.0.1", &["10.0.0.0/8"], &["203.0.113.7, unknown, 10.0.0.2"], "10.0.0.2")]
    #[case::entry_with_a_port("10.0.0.1", &["10.0.0.1"], &["203.0.113.7:4711"], "203.0.113.7")]
    #[case::ipv6_caller("10.0.0.1", &["10.0.0.1"], &["2001:db8::1"], "2001:db8::1")]
    #[case::ipv4_peer_on_a_dual_stack_socket("::ffff:10.0.0.1", &["10.0.0.0/8"], &["203.0.113.7"], "203.0.113.7")]
    fn test_caller_ip(
        #[case] peer: &str,
        #[case] trusted: &[&str],
        #[case] header_values: &[&str],
        #[case] expected: &str,
    ) {
        // Arrange
        let trusted: Vec<IpNet> = trusted
            .iter()
            .map(|entry| {
                entry
                    .parse()
                    .unwrap_or_else(|_| IpNet::from(entry.parse::<IpAddr>().unwrap()))
            })
            .collect();
        let headers = forwarded_for(header_values);

        // Act
        let caller = caller_ip(peer.parse().unwrap(), &headers, &trusted);

        // Assert
        assert_eq!(caller, expected.parse::<IpAddr>().unwrap());
    }

    /// Bytes a caller puts before its proxy's entry must not change the key, even when they are
    /// not text, or a caller could fall back into the proxy's shared limit on purpose.
    #[test]
    fn test_caller_ip_ignores_unreadable_bytes_before_the_caller() {
        // Arrange
        let mut headers = HeaderMap::new();
        let value = HeaderValue::from_bytes(b"\xff\xfe, 203.0.113.7").unwrap();
        headers.append("x-forwarded-for", value);
        let trusted = ["10.0.0.1/32".parse().unwrap()];

        // Act
        let caller = caller_ip("10.0.0.1".parse().unwrap(), &headers, &trusted);

        // Assert
        assert_eq!(caller, "203.0.113.7".parse::<IpAddr>().unwrap());
    }

    fn request_from(peer: &str) -> Request<()> {
        let mut req = Request::new(());
        req.extensions_mut().insert(TcpConnectInfo {
            local_addr: None,
            remote_addr: Some(SocketAddr::new(peer.parse().unwrap(), 4711)),
        });
        req
    }

    /// A host is usually given a whole /64 of IPv6 addresses and can send from any of them, so
    /// the limit must give that block 1 key rather than 1 per address.
    #[rstest]
    #[case::same_ipv6_block_shares_a_key(
        "2001:db8:1:2::1",
        "2001:db8:1:2:ffff:ffff:ffff:fffe",
        true
    )]
    #[case::neighbouring_ipv6_blocks_do_not("2001:db8:1:2::1", "2001:db8:1:3::1", false)]
    #[case::ipv4_callers_keep_their_own_key("203.0.113.7", "203.0.113.8", false)]
    #[case::ipv4_mapped_callers_keep_their_own_key(
        "::ffff:203.0.113.7",
        "::ffff:203.0.113.8",
        false
    )]
    fn test_key_groups_ipv6_callers_by_block(
        #[case] first: &str,
        #[case] second: &str,
        #[case] shared: bool,
    ) {
        // Arrange
        let extractor = CallerIpKeyExtractor {
            trusted_proxies: Arc::from(Vec::new()),
        };

        // Act
        let first = extractor.extract(&request_from(first)).unwrap();
        let second = extractor.extract(&request_from(second)).unwrap();

        // Assert
        assert_eq!(first == second, shared);
    }

    /// Callers a trusted proxy names are grouped the same way as callers that connect directly.
    #[test]
    fn test_key_groups_forwarded_ipv6_callers_by_block() {
        // Arrange
        let extractor = CallerIpKeyExtractor {
            trusted_proxies: Arc::from(vec!["10.0.0.1/32".parse().unwrap()]),
        };
        let mut req = request_from("10.0.0.1");
        req.headers_mut()
            .extend(forwarded_for(&["2001:db8:1:2::7"]));

        // Act
        let key = extractor.extract(&req).unwrap();

        // Assert
        assert_eq!(key, "2001:db8:1:2::".parse::<IpAddr>().unwrap());
    }
}

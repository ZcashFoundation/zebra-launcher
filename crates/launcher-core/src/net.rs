//! The address rules: which IPs are public, which ones Zeal may dial, and a peer's address that
//! never prints itself ([SECURITY.md](../../../docs/SECURITY.md#untrusted-input)).

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use crate::peers::usable;

/// A peer's address. Its `Debug` prints the family only and it has no `Display`, so no log, error
/// or panic message carries the IP; only the connect call reads it, with [`PeerAddr::to_connect`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerAddr(SocketAddr);

impl PeerAddr {
    /// `ip:port` as Zeal keeps a peer's address, an IPv4-mapped IP as the IPv4 one; `None` when
    /// the IP is unspecified or the port 0.
    pub fn new(ip: IpAddr, port: u16) -> Option<Self> {
        usable(ip, port).map(Self)
    }

    /// The raw address, for the connect call and the crawl table's keys only.
    pub fn to_connect(self) -> SocketAddr {
        self.0
    }
}

impl fmt::Debug for PeerAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let family = if self.0.is_ipv4() { "IPv4" } else { "IPv6" };
        write!(f, "PeerAddr({family})")
    }
}

/// Whether `ip` is public: in no range of IANA's iana-ipv4-special-registry and
/// iana-ipv6-special-registry, not multicast, and for IPv6 within 2000::/3, outside which the other
/// IPv6 ranges lie. 224.. is multicast and 240/4; 192.0.0/24 and 2001::/23 cover the entries within
/// them, Teredo among them. Map an IPv4-mapped IP first.
pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224.., ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 31, 196, _]
                | [192, 52, 193, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [192, 175, 48, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => !matches!(
            ip.segments(),
            [..=0x1fff | 0x4000.., ..]
                | [0x2001, ..=0x1ff | 0xdb8, ..]
                | [0x2002, ..]
                | [0x2620, 0x4f, 0x8000, ..]
                | [0x3fff, ..=0xfff, ..]
        ),
    }
}

/// Whether Zeal may dial `ip`: a [`public`] one, which refuses each form that embeds IPv4, so no
/// translator turns a gossiped address into a LAN one (RFC 6052 §3.1): NAT64 64:ff9b::/96 and /48
/// and IPv4-compatible ::/96 lie outside 2000::/3; 6to4 2002::/16 and Teredo 2001::/32 are special.
pub fn dialable(ip: IpAddr) -> bool {
    public(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test per range: `$rule` refuses its first and last address.
    macro_rules! refused {
        ($rule:ident: $($name:ident $first:literal $last:literal,)*) => {$(
            #[test]
            fn $name() {
                for ip in [$first, $last] {
                    assert!(!$rule(ip.parse().expect("a test address")), "{ip}");
                }
            }
        )*};
    }

    refused!(public:
        v4_this_network_0_8 "0.0.0.0" "0.255.255.255",
        v4_private_10_8 "10.0.0.0" "10.255.255.255",
        v4_shared_100_64_10 "100.64.0.0" "100.127.255.255",
        v4_loopback_127_8 "127.0.0.0" "127.255.255.255",
        v4_link_local_169_254_16 "169.254.0.0" "169.254.255.255",
        v4_private_172_16_12 "172.16.0.0" "172.31.255.255",
        v4_ietf_assignments_192_0_0_24 "192.0.0.0" "192.0.0.255",
        v4_documentation_192_0_2_24 "192.0.2.0" "192.0.2.255",
        v4_as112_192_31_196_24 "192.31.196.0" "192.31.196.255",
        v4_amt_192_52_193_24 "192.52.193.0" "192.52.193.255",
        v4_6to4_relay_192_88_99_24 "192.88.99.0" "192.88.99.255",
        v4_private_192_168_16 "192.168.0.0" "192.168.255.255",
        v4_as112_delegation_192_175_48_24 "192.175.48.0" "192.175.48.255",
        v4_benchmarking_198_18_15 "198.18.0.0" "198.19.255.255",
        v4_documentation_198_51_100_24 "198.51.100.0" "198.51.100.255",
        v4_documentation_203_0_113_24 "203.0.113.0" "203.0.113.255",
        v4_multicast_224_4 "224.0.0.0" "239.255.255.255",
        v4_reserved_240_4_and_broadcast "240.0.0.0" "255.255.255.255",
        v6_unspecified "::" "::",
        v6_loopback "::1" "::1",
        v6_ipv4_mapped "::ffff:0.0.0.0" "::ffff:255.255.255.255",
        v6_nat64_64_ff9b_96 "64:ff9b::" "64:ff9b::ffff:ffff",
        v6_local_nat64_64_ff9b_1_48 "64:ff9b:1::" "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
        v6_discard_100_64 "100::" "100::ffff:ffff:ffff:ffff",
        v6_dummy_100_0_0_1_64 "100:0:0:1::" "100:0:0:1:ffff:ffff:ffff:ffff",
        v6_ietf_assignments_2001_23 "2001::" "2001:1ff:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_teredo_2001_32 "2001::" "2001:0:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_benchmarking_2001_2_48 "2001:2::" "2001:2:0:ffff:ffff:ffff:ffff:ffff",
        v6_amt_2001_3_32 "2001:3::" "2001:3:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_as112_2001_4_112_48 "2001:4:112::" "2001:4:112:ffff:ffff:ffff:ffff:ffff",
        v6_orchid_v2_2001_20_28 "2001:20::" "2001:2f:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_drone_id_2001_30_28 "2001:30::" "2001:3f:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_documentation_2001_db8_32 "2001:db8::" "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_6to4_2002_16 "2002::" "2002:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_as112_delegation_2620_4f_8000_48 "2620:4f:8000::" "2620:4f:8000:ffff:ffff:ffff:ffff:ffff",
        v6_documentation_3fff_20 "3fff::" "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_segment_routing_5f00_16 "5f00::" "5f00:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_unique_local_fc00_7 "fc00::" "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_link_local_fe80_10 "fe80::" "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        v6_multicast_ff00_8 "ff00::" "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
    );

    refused!(dialable:
        embeds_v4_nat64_64_ff9b_96 "64:ff9b::a00:1" "64:ff9b::c0a8:101",
        embeds_v4_local_nat64_64_ff9b_1_48 "64:ff9b:1::a00:1" "64:ff9b:1:ffff::c0a8:101",
        embeds_v4_6to4_2002_16 "2002:a00:1::" "2002:c0a8:101:ffff::1",
        embeds_v4_teredo_2001_32 "2001:0:a00:1::" "2001:0:ffff:ffff::f5ff:fefe",
        embeds_v4_compatible_96 "::a00:1" "::c0a8:101",
    );

    #[test]
    fn the_addresses_beside_each_range_are_public_and_dialable() {
        let beside = [
            "1.0.0.0",
            "9.255.255.255",
            "11.0.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "126.255.255.255",
            "128.0.0.0",
            "169.253.255.255",
            "169.255.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "191.255.255.255",
            "192.0.1.0",
            "192.0.3.0",
            "192.31.195.255",
            "192.31.197.0",
            "192.52.192.255",
            "192.52.194.0",
            "192.88.98.255",
            "192.88.100.0",
            "192.167.255.255",
            "192.169.0.0",
            "192.175.47.255",
            "192.175.49.0",
            "198.17.255.255",
            "198.20.0.0",
            "198.51.99.255",
            "198.51.101.0",
            "203.0.112.255",
            "203.0.114.0",
            "223.255.255.255",
            "2000::",
            "2001:200::",
            "2001:db7:ffff:ffff:ffff:ffff:ffff:ffff",
            "2001:db9::",
            "2003::",
            "2620:4f:7fff:ffff:ffff:ffff:ffff:ffff",
            "2620:4f:8001::",
            "3ffe:ffff::",
            "3fff:1000::",
        ];
        for ip in beside {
            let ip = ip.parse().expect("a test address");
            assert!(public(ip) && dialable(ip), "{ip}");
        }
    }

    #[test]
    fn a_peer_address_prints_its_family_only() {
        let at = |ip: &str, port| PeerAddr::new(ip.parse().expect("a test address"), port);
        let v4 = at("203.0.113.7", 8233).expect("a usable address");
        let v6 = at("2001:db8::7", 8233).expect("a usable address");
        assert_eq!(format!("{v4:?} {v6:?}"), "PeerAddr(IPv4) PeerAddr(IPv6)");
        assert_eq!(
            format!("{:#?}", [v4, v6]),
            "[\n    PeerAddr(IPv4),\n    PeerAddr(IPv6),\n]"
        );

        assert_eq!(at("::ffff:203.0.113.7", 8233), Some(v4));
        assert_eq!(
            v4.to_connect(),
            "203.0.113.7:8233".parse().expect("a test address")
        );
        assert_eq!(
            [at("0.0.0.0", 8233), at("::", 8233), at("203.0.113.7", 0)],
            [None; 3]
        );
    }
}

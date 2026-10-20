//! 图片下载和网页工具共用的公网地址判定。
//!
//! 两边曾经各写一份。图片侧会把 IPv4 映射地址按里面的 IPv4 判断，但漏了
//! `2001::/23` 和 `3fff::/20`。工具侧拦住了这两段，却把所有
//! `::ffff:x.x.x.x` 都当成内网，连 `::ffff:8.8.8.8` 也会被拒。
//! 合并后取更严的排除表，映射地址仍按里面的 IPv4 判断。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub(crate) fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => match address.to_ipv4_mapped() {
            Some(mapped) => is_public_ipv4(mapped),
            None => is_public_ipv6(address),
        },
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    ![
        (Ipv4Addr::new(0, 0, 0, 0), 8),
        (Ipv4Addr::new(10, 0, 0, 0), 8),
        (Ipv4Addr::new(100, 64, 0, 0), 10),
        (Ipv4Addr::new(127, 0, 0, 0), 8),
        (Ipv4Addr::new(169, 254, 0, 0), 16),
        (Ipv4Addr::new(172, 16, 0, 0), 12),
        (Ipv4Addr::new(192, 0, 0, 0), 24),
        (Ipv4Addr::new(192, 0, 2, 0), 24),
        (Ipv4Addr::new(192, 88, 99, 0), 24),
        (Ipv4Addr::new(192, 168, 0, 0), 16),
        (Ipv4Addr::new(198, 18, 0, 0), 15),
        (Ipv4Addr::new(198, 51, 100, 0), 24),
        (Ipv4Addr::new(203, 0, 113, 0), 24),
        (Ipv4Addr::new(224, 0, 0, 0), 4),
        (Ipv4Addr::new(240, 0, 0, 0), 4),
    ]
    .into_iter()
    .any(|(network, prefix)| ipv4_in_network(address, network, prefix))
}

fn ipv4_in_network(address: Ipv4Addr, network: Ipv4Addr, prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    u32::from(address) & mask == u32::from(network) & mask
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    // 只接受当前分配的全球单播，再排除协议分配、文档、6to4 和文档前缀。
    segments[0] & 0xe000 == 0x2000
        && !(segments[0] == 0x2001 && segments[1] < 0x0200)
        && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        && segments[0] != 0x2002
        && !(segments[0] == 0x3fff && segments[1] & 0xf000 == 0)
}

#[cfg(test)]
mod tests {
    use super::is_public_ip;
    use std::net::IpAddr;

    fn parse(address: &str) -> IpAddr {
        address
            .parse()
            .unwrap_or_else(|_| panic!("测试 IP 应有效: {address}"))
    }

    #[test]
    fn public_space_stays_public_and_reserved_space_stays_blocked() {
        for address in ["1.1.1.1", "8.8.8.8", "192.0.1.1"] {
            assert!(is_public_ip(parse(address)), "应放行 {address}");
        }
        for address in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
        ] {
            assert!(!is_public_ip(parse(address)), "应拒绝 {address}");
        }
    }

    #[test]
    fn ipv6_uses_the_stricter_exclusions_and_unwraps_mapped_ipv4() {
        for address in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            // 刚好在 2001::/23 外面。
            "2001:0200::1",
            // 刚好在 3fff::/20 外面。
            "3fff:1000::1",
            "::ffff:1.1.1.1",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public_ip(parse(address)), "应放行 {address}");
        }
        for address in [
            "::1",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "2001::1",
            "2001:01ff::1",
            "2002::1",
            "3fff::1",
            "3fff:0fff::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public_ip(parse(address)), "应拒绝 {address}");
        }
    }
}

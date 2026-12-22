use std::net::IpAddr;

// LAN media sources may use private addresses. Never dial the loopback,
// link-local or cloud metadata endpoints, including through mapped IPv6.
pub(crate) fn allowed_ip(ip: IpAddr, allow_public: bool) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, d] = ip.octets();
            ip.is_private()
                || (allow_public
                    && (1..=223).contains(&a)
                    && a != 127
                    && !ip.is_link_local()
                    && !ip.is_documentation()
                    && !(a == 100 && (64..=127).contains(&b))
                    && !(a == 198 && (b == 18 || b == 19))
                    && [a, b, c] != [192, 0, 0]
                    && [a, b, c, d] != [168, 63, 129, 16])
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return allowed_ip(IpAddr::V4(ip), allow_public);
            }
            let segments = ip.segments();
            !matches!(
                segments,
                [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] | [0xfd20, 0x00ce, 0, 0, 0, 0, 0, 0x0254]
            ) && (ip.is_unique_local()
                || (allow_public
                    && segments[0] & 0xe000 == 0x2000
                    && segments[0] != 0x2002
                    && segments[..2] != [0x2001, 0x0db8]))
        }
    }
}

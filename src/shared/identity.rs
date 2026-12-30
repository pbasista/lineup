use std::{ffi::CStr, mem::size_of_val, net::IpAddr, ptr};

const MAX_DNS_NAME: usize = 253;
// Leave room for a trailing root dot and NUL.
const NAME_BUFFER_LEN: usize = MAX_DNS_NAME + 2;

pub(crate) fn valid_dns_name(name: &str) -> bool {
    name.len() <= MAX_DNS_NAME
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && name.parse::<IpAddr>().is_err()
}

pub(crate) fn normalize_host(input: &str) -> Option<String> {
    let name = input.trim();
    let name = name.strip_suffix('.').unwrap_or(name);
    if !valid_dns_name(name) {
        return None;
    }
    let first = name.split('.').next()?;
    if [
        "localhost",
        "localhost4",
        "localhost6",
        "ip6-localhost",
        "android",
        "android-tv",
        "androidtv",
        "unknown",
    ]
    .iter()
    .any(|placeholder| first.eq_ignore_ascii_case(placeholder))
        || name.rsplit('.').next()?.eq_ignore_ascii_case("localhost")
    {
        return None;
    }
    Some(name.to_ascii_lowercase())
}

fn decode_name(buffer: &[u8]) -> Option<String> {
    normalize_host(CStr::from_bytes_until_nul(buffer).ok()?.to_str().ok()?)
}

pub(crate) fn local_hostname() -> Option<String> {
    let mut name = [0; NAME_BUFFER_LEN];
    // SAFETY: name is a writable buffer of the supplied length.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
        return None;
    }
    decode_name(&name)
}

fn lan_ip(ip: IpAddr) -> Option<IpAddr> {
    let ip = ip.to_canonical();
    match ip {
        IpAddr::V4(v4) if v4.is_private() || v4.is_link_local() => Some(ip),
        IpAddr::V6(v6) if v6.is_unique_local() || v6.is_unicast_link_local() => Some(ip),
        _ => None,
    }
}

/// Resolve the player's own bound LAN address via the OS. This call can block.
pub(crate) fn reverse_name(ip: IpAddr) -> Option<String> {
    let (v4, v6);
    let (addr, len) = match lan_ip(ip)? {
        IpAddr::V4(ip) => {
            v4 = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: 0,
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(ip.octets()),
                },
                sin_zero: [0; 8],
            };
            (ptr::from_ref(&v4).cast(), size_of_val(&v4))
        }
        IpAddr::V6(ip) => {
            v6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: 0,
                sin6_flowinfo: 0,
                sin6_addr: libc::in6_addr {
                    s6_addr: ip.octets(),
                },
                sin6_scope_id: 0,
            };
            (ptr::from_ref(&v6).cast(), size_of_val(&v6))
        }
    };
    let mut name = [0; NAME_BUFFER_LEN];
    // SAFETY: addr points to the live, initialized sockaddr of the supplied
    // family and length. name is writable, and no service name is requested.
    let result = unsafe {
        libc::getnameinfo(
            addr,
            len as libc::socklen_t,
            name.as_mut_ptr().cast(),
            name.len() as _,
            ptr::null_mut(),
            0,
            libc::NI_NAMEREQD,
        )
    };
    if result != 0 {
        return None;
    }
    decode_name(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_dns_names_without_accepting_placeholders_or_authorities() {
        assert_eq!(
            normalize_host(" \tMedia-TV.Home.Arpa.\n").as_deref(),
            Some("media-tv.home.arpa")
        );
        for name in [
            "",
            "(none)",
            "localhost.localdomain",
            "speaker.localhost",
            "Android.local",
            "android-tv",
            "192.168.1.20.",
            "[fd00::12]",
            "tv.local:8080",
            "tv.local..",
            "bad_name.local",
            "-tv.local",
        ] {
            assert_eq!(normalize_host(name), None, "{name}");
        }
    }

    #[test]
    fn reverse_lookup_is_limited_to_lan_addresses() {
        for address in ["192.168.1.20", "169.254.1.1", "fd00::12", "fe80::12"] {
            let ip = address.parse().unwrap();
            assert_eq!(lan_ip(ip), Some(ip));
        }
        assert_eq!(
            lan_ip("::ffff:192.168.1.20".parse().unwrap()),
            Some("192.168.1.20".parse().unwrap())
        );
        for address in [
            "0.0.0.0",
            "127.0.0.1",
            "8.8.8.8",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "2001:4860:4860::8888",
            "ff02::1",
        ] {
            assert_eq!(lan_ip(address.parse().unwrap()), None, "{address}");
        }
    }
}

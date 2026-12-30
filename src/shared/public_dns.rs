use std::{
    io,
    net::{IpAddr, SocketAddr},
};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::net::lookup_host;

pub(super) fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 168, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            matches!(ip.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x01ff | 0x0db8, ..] | [0x2002 | 0x3fff, ..]
                )
        }
    }
}

pub(super) async fn public_addresses(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let mut addrs = Vec::new();
    for addr in lookup_host((host, port)).await?.take(32) {
        if !public(addr.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Non-public DNS result",
            ));
        }
        addrs.push(addr);
    }
    if addrs.is_empty() {
        return Err(io::Error::other("No public DNS results"));
    }
    Ok(addrs)
}

pub(crate) struct PublicDns(pub(crate) &'static str);

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = self.0;
        Box::pin(async move {
            if name.as_str() != host {
                return Err(io::Error::other("Unexpected HTTPS host").into());
            }
            // reqwest supplies the port when it connects.
            Ok(Box::new(public_addresses(name.as_str(), 0).await?.into_iter()) as Addrs)
        })
    }
}

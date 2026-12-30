//! The OS resolver can stop at an empty answer from a router even when the
//! network also advertises a DNS server with local records.
use std::{net::Ipv4Addr, time::Duration};

use serde_json::Value;
use simple_dns::{CLASS, Name, Packet, PacketFlag, Question, RCODE, TYPE, rdata::RData};
use tokio::{
    net::{UdpSocket, lookup_host},
    time::timeout,
};

use crate::identity;

const SYSTEM_TIMEOUT: Duration = Duration::from_secs(2);
const LAN_TIMEOUT: Duration = Duration::from_millis(650);
const MAX_DNS_SERVERS: usize = 3;
const MAX_UDP_REPLY: usize = 512; // The queries do not advertise EDNS.

pub(super) async fn lookup(ip: Ipv4Addr, servers: &Value) -> Option<String> {
    let system = tokio::task::spawn_blocking(move || identity::reverse_name(ip.into()));
    if let Ok(Ok(Some(name))) = timeout(SYSTEM_TIMEOUT, system).await {
        return Some(name);
    }
    let [a, b, c, d] = ip.octets();
    let reverse = format!("{d}.{c}.{b}.{a}.in-addr.arpa");
    lookup_lan(ip, servers, &reverse, TYPE::PTR, ptr_target).await
}

/// A display name is eligible for HTTP only if its forward lookup agrees.
pub(super) async fn confirms(ip: Ipv4Addr, name: &str, servers: &Value) -> bool {
    // Resolve the normalized PTR name itself, not a search-domain expansion.
    let absolute = format!("{name}.");
    if let Ok(Ok(mut addresses)) =
        timeout(SYSTEM_TIMEOUT, lookup_host((absolute.as_str(), 0))).await
        && addresses.any(|addr| addr.ip() == ip)
    {
        return true;
    }
    lookup_lan(ip, servers, name, TYPE::A, |data| {
        matching_address(data, ip)
    })
    .await
    .is_some()
}

async fn lookup_lan<T>(
    ip: Ipv4Addr,
    servers: &Value,
    name: &str,
    kind: TYPE,
    select: impl Fn(&RData<'_>) -> Option<T>,
) -> Option<T> {
    // One extra byte distinguishes an oversized datagram from one that fits.
    let mut reply = [0; MAX_UDP_REPLY + 1];
    for server in servers.as_array()?.iter().take(MAX_DNS_SERVERS) {
        let Some(server) = server.as_str().and_then(|s| s.parse::<Ipv4Addr>().ok()) else {
            continue;
        };
        if !server.is_private() {
            continue;
        }
        let packet = request(name, kind)?;
        if let Ok(Some(n)) = timeout(LAN_TIMEOUT, query(ip, server, &packet, &mut reply)).await
            && let Some(result) = answer(&packet, &reply[..n], &select)
        {
            return Some(result);
        }
    }
    None
}

fn request(name: &str, kind: TYPE) -> Option<Packet<'_>> {
    let mut packet = Packet::new_query(rand::random());
    packet.set_flags(PacketFlag::RECURSION_DESIRED);
    packet.questions.push(Question::new(
        Name::new(name).ok()?,
        kind.into(),
        CLASS::IN.into(),
        false,
    ));
    Some(packet)
}

async fn query(
    ip: Ipv4Addr,
    server: Ipv4Addr,
    packet: &Packet<'_>,
    reply: &mut [u8],
) -> Option<usize> {
    let socket = UdpSocket::bind((ip, 0)).await.ok()?;
    socket.connect((server, 53)).await.ok()?;
    socket.send(&packet.build_bytes_vec().ok()?).await.ok()?;
    socket.recv(reply).await.ok()
}

fn answer<T>(
    query: &Packet<'_>,
    bytes: &[u8],
    select: impl Fn(&RData<'_>) -> Option<T>,
) -> Option<T> {
    if bytes.len() > MAX_UDP_REPLY {
        return None;
    }
    let reply = Packet::parse(bytes).ok()?;
    let question = &query.questions[0];
    if reply.id() != query.id()
        || !reply.has_flags(PacketFlag::RESPONSE)
        || reply.has_flags(PacketFlag::TRUNCATION)
        || reply.opcode() != query.opcode()
        || reply.rcode() != RCODE::NoError
        || reply.questions.len() != 1
        || reply.questions[0].qname != question.qname
        || reply.questions[0].qclass != question.qclass
        || reply.questions[0].qtype != question.qtype
    {
        return None;
    }
    reply
        .answers
        .iter()
        .filter(|record| record.name == question.qname && record.class == CLASS::IN)
        .find_map(|record| select(&record.rdata))
}

fn ptr_target(data: &RData<'_>) -> Option<String> {
    let RData::PTR(host) = data else {
        return None;
    };
    identity::normalize_host(&host.0.to_string())
}

fn matching_address(data: &RData<'_>, ip: Ipv4Addr) -> Option<()> {
    matches!(data, RData::A(a) if a.address == u32::from(ip)).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use simple_dns::ResourceRecord;

    fn bytes(packet: &Packet<'_>) -> Vec<u8> {
        packet.build_bytes_vec_compressed().unwrap()
    }

    #[test]
    fn accepts_only_a_matching_lan_ptr_answer() {
        let query = request("20.1.168.192.in-addr.arpa", TYPE::PTR).unwrap();
        let mut reply = query.clone().into_reply();
        assert_eq!(answer(&query, &bytes(&reply), ptr_target), None);
        let target = Name::new("Display.Home.Arpa").unwrap();
        reply.answers.push(ResourceRecord::new(
            query.questions[0].qname.clone(),
            CLASS::IN,
            120,
            RData::PTR(target.into()),
        ));
        assert_eq!(
            answer(&query, &bytes(&reply), ptr_target).as_deref(),
            Some("display.home.arpa")
        );
        reply.set_id(query.id().wrapping_add(1));
        assert_eq!(answer(&query, &bytes(&reply), ptr_target), None);
        reply.set_id(query.id());
        reply.answers[0].name = Name::new("99.1.168.192.in-addr.arpa").unwrap();
        assert_eq!(answer(&query, &bytes(&reply), ptr_target), None);
        assert_eq!(answer(&query, &[0; 5], ptr_target), None);
    }

    #[test]
    fn confirms_only_a_matching_internet_a_in_the_answer_section() {
        let ip = Ipv4Addr::new(192, 168, 12, 12);
        let query = request("philips-tv.b.v", TYPE::A).unwrap();
        let mut reply = query.clone().into_reply();
        let record = |name: &'static str, class, addr: Ipv4Addr| {
            ResourceRecord::new(Name::new(name).unwrap(), class, 120, RData::A(addr.into()))
        };
        let confirms = |reply: &Packet<'_>| {
            answer(&query, &bytes(reply), |data| matching_address(data, ip)).is_some()
        };

        reply
            .additional_records
            .push(record("philips-tv.b.v", CLASS::IN, ip));
        assert!(!confirms(&reply));
        reply.answers.push(record("other.b.v", CLASS::IN, ip));
        assert!(!confirms(&reply));
        reply.answers.push(record("philips-tv.b.v", CLASS::CH, ip));
        assert!(!confirms(&reply));
        reply.answers.push(record(
            "philips-tv.b.v",
            CLASS::IN,
            Ipv4Addr::new(192, 168, 12, 21),
        ));
        assert!(!confirms(&reply));
        reply.answers.push(record("Philips-TV.B.V", CLASS::IN, ip));
        assert!(confirms(&reply));
    }

    #[test]
    fn rejects_a_from_a_bad_or_incomplete_reply() {
        let ip = Ipv4Addr::new(192, 168, 12, 12);
        let query = request("philips-tv.b.v", TYPE::A).unwrap();
        let mut reply = query.clone().into_reply();
        reply.answers.push(ResourceRecord::new(
            query.questions[0].qname.clone(),
            CLASS::IN,
            120,
            RData::A(ip.into()),
        ));
        let confirms =
            |bytes: &[u8]| answer(&query, bytes, |data| matching_address(data, ip)).is_some();

        reply.questions[0].qtype = TYPE::PTR.into();
        assert!(!confirms(&bytes(&reply)));
        reply.questions[0].qtype = TYPE::A.into();
        reply.set_flags(PacketFlag::TRUNCATION);
        assert!(!confirms(&bytes(&reply)));
        reply.remove_flags(PacketFlag::TRUNCATION);
        let mut oversized = bytes(&reply);
        oversized.resize(MAX_UDP_REPLY + 1, 0);
        assert!(!confirms(&oversized));
    }
}

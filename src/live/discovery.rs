use std::{
    collections::{BTreeMap, btree_map::Entry},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use anyhow::{Context, Result};
use percent_encoding::percent_decode_str;
use roxmltree::{Document, Node, ParsingOptions};
use tokio::{
    net::UdpSocket,
    time::{Instant, timeout_at},
};

const SOAP: &str = "http://www.w3.org/2003/05/soap-envelope";
const ADDRESSING: &str = "http://schemas.xmlsoap.org/ws/2004/08/addressing";
const DISCOVERY: &str = "http://schemas.xmlsoap.org/ws/2005/04/discovery";
const NETWORK: &str = "http://www.onvif.org/ver10/network/wsdl";
const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 3702);
const WINDOW: Duration = Duration::from_secs(3);
const MAX_REPLY_BYTES: usize = 16 * 1024;
const MAX_XML_NODES: u32 = 1024;
const MAX_LABEL_CHARS: usize = 128;

pub(crate) struct Camera {
    pub(crate) host: Ipv4Addr,
    pub(crate) name: String,
    pub(crate) model: String,
    pub(crate) manufacturer: String,
}

pub(crate) async fn discover() -> Result<Vec<Camera>> {
    // Use the default multicast interface; responders unicast to this ephemeral port.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .context("Opening ONVIF discovery socket")?;
    socket
        .set_multicast_ttl_v4(1)
        .context("Setting ONVIF discovery multicast TTL")?;
    let id = message_id();
    let probe = probe(&id);
    let deadline = Instant::now() + WINDOW;
    timeout_at(deadline, socket.send_to(probe.as_bytes(), GROUP))
        .await
        .context("Timed out sending the ONVIF discovery probe")?
        .context("Sending ONVIF discovery probe")?;

    // An extra byte lets us distinguish a maximum-sized reply from a truncated datagram.
    let mut buffer = vec![0; MAX_REPLY_BYTES + 1];
    let mut cameras = BTreeMap::new();
    while Instant::now() < deadline {
        let Ok(result) = timeout_at(deadline, socket.recv_from(&mut buffer)).await else {
            break;
        };
        let (len, SocketAddr::V4(peer)) = result.context("Receiving ONVIF discovery reply")? else {
            continue;
        };
        if let Some(camera) = parse_reply(&buffer[..len], *peer.ip(), &id) {
            record(&mut cameras, camera);
        }
    }
    Ok(cameras
        .into_values()
        .map(|mut camera| {
            if camera.name.is_empty() {
                camera.name = camera.host.to_string();
            }
            camera
        })
        .collect())
}

fn message_id() -> String {
    let bits = rand::random::<u128>();
    format!(
        "urn:uuid:{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        bits >> 96,
        (bits >> 80) & 0xffff,
        ((bits >> 64) & 0x0fff) | 0x4000,
        ((bits >> 48) & 0x3fff) | 0x8000,
        bits & 0xffff_ffff_ffff,
    )
}

fn probe(id: &str) -> String {
    format!(
        r#"<s:Envelope xmlns:s="{SOAP}" xmlns:a="{ADDRESSING}" xmlns:d="{DISCOVERY}" xmlns:dn="{NETWORK}">
<s:Header>
<a:MessageID>{id}</a:MessageID>
<a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>
<a:Action>{DISCOVERY}/Probe</a:Action>
<a:ReplyTo><a:Address>{ADDRESSING}/role/anonymous</a:Address></a:ReplyTo>
</s:Header>
<s:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></s:Body>
</s:Envelope>"#
    )
}

fn parse_reply(bytes: &[u8], host: Ipv4Addr, id: &str) -> Option<Camera> {
    // The sender is the only candidate address. Never use advertised XAddrs:
    // they may name other hosts, carry credentials, or just be stale.
    if !host.is_private() || bytes.len() > MAX_REPLY_BYTES {
        return None;
    }
    let doc = Document::parse_with_options(
        std::str::from_utf8(bytes).ok()?,
        ParsingOptions {
            nodes_limit: MAX_XML_NODES,
            ..Default::default()
        },
    )
    .ok()?;
    let envelope = doc.root_element();
    if !envelope.has_tag_name((SOAP, "Envelope")) {
        return None;
    }
    let header = child(envelope, SOAP, "Header")?;
    let action = text(child(header, ADDRESSING, "Action")?)?;
    let relates_to = child(header, ADDRESSING, "RelatesTo")?;
    if action.strip_suffix("/ProbeMatches") != Some(DISCOVERY)
        || text(relates_to)? != id
        || relates_to
            .attribute("RelationshipType")
            .is_some_and(|kind| !is_qname(relates_to, kind.trim(), ADDRESSING, "Reply"))
    {
        return None;
    }

    let body = child(envelope, SOAP, "Body")?;
    let matches = child(body, DISCOVERY, "ProbeMatches")?;
    let matched = matches.children().find(|node| {
        if !node.has_tag_name((DISCOVERY, "ProbeMatch")) {
            return false;
        }
        child(*node, DISCOVERY, "Types").is_some_and(|types| {
            text(types).is_some_and(|content| {
                content
                    .split_ascii_whitespace()
                    .any(|token| is_qname(types, token, NETWORK, "NetworkVideoTransmitter"))
            })
        })
    })?;

    let mut camera = Camera {
        host,
        name: String::new(),
        model: String::new(),
        manufacturer: String::new(),
    };
    let mut hardware = None;
    if let Some(scopes) = child(matched, DISCOVERY, "Scopes").and_then(text) {
        const BASE: &str = "onvif://www.onvif.org/";
        for scope in scopes.split_ascii_whitespace() {
            if !scope
                .get(..BASE.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(BASE))
            {
                continue;
            }
            let Some((kind, value)) = scope[BASE.len()..].split_once('/') else {
                continue;
            };
            let field = match kind {
                "name" => &mut camera.name,
                "model" => &mut camera.model,
                "manufacturer" => &mut camera.manufacturer,
                "hardware" if hardware.is_none() => {
                    hardware = scope_label(value);
                    continue;
                }
                _ => continue,
            };
            if field.is_empty()
                && let Some(label) = scope_label(value)
            {
                *field = label;
            }
        }
    }
    if camera.model.is_empty() {
        camera.model = hardware.unwrap_or_default();
    }
    Some(camera)
}

fn child<'a, 'input>(node: Node<'a, 'input>, ns: &str, name: &str) -> Option<Node<'a, 'input>> {
    let mut children = node.children().filter(|n| n.has_tag_name((ns, name)));
    let first = children.next()?;
    children.next().is_none().then_some(first)
}

fn text<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    let mut content = node.children().filter(|n| n.is_element() || n.is_text());
    let value = content.next().filter(Node::is_text)?.text()?;
    content.next().is_none().then(|| value.trim())
}

fn is_qname(node: Node<'_, '_>, value: &str, namespace: &str, name: &str) -> bool {
    let (prefix, local) = value
        .split_once(':')
        .map_or((None, value), |(prefix, local)| (Some(prefix), local));
    local == name && node.lookup_namespace_uri(prefix) == Some(namespace)
}

fn scope_label(value: &str) -> Option<String> {
    if value.contains(['?', '#', '\\'])
        || !value.split('%').skip(1).all(|escape| {
            matches!(escape.as_bytes(), [a, b, ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit())
        })
    {
        return None;
    }
    let decoded = percent_decode_str(value).decode_utf8().ok()?;
    if decoded.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{061c}'
                    | '\u{200b}'
                    | '\u{200e}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            )
    }) {
        return None;
    }
    let label = decoded.trim();
    if label.is_empty() || label.chars().nth(MAX_LABEL_CHARS).is_some() {
        return None;
    }
    Some(if label.len() == decoded.len() {
        decoded.into_owned()
    } else {
        label.to_owned()
    })
}

fn record(cameras: &mut BTreeMap<Ipv4Addr, Camera>, camera: Camera) {
    match cameras.entry(camera.host) {
        Entry::Vacant(slot) => {
            slot.insert(camera);
        }
        Entry::Occupied(mut slot) => {
            let existing = slot.get_mut();
            for (field, label) in [
                (&mut existing.name, camera.name),
                (&mut existing.model, camera.model),
                (&mut existing.manufacturer, camera.manufacturer),
            ] {
                if field.is_empty() {
                    *field = label;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Ipv4Addr = Ipv4Addr::new(192, 168, 250, 42);
    const ID: &str = "urn:uuid:00112233-4455-4677-8899-aabbccddeeff";
    const SCOPES: &str = "onvif://www.onvif.org/name/Front%20Door onvif://www.onvif.org/hardware/CM-7 ONVIF://WWW.ONVIF.ORG/manufacturer/Cam%C3%A9ra";

    fn reply(scopes: &str) -> String {
        format!(
            r#"<env:Envelope xmlns:env="{SOAP}" xmlns:wsa="{ADDRESSING}" xmlns:wsd="{DISCOVERY}" xmlns:cam="{NETWORK}">
<env:Header>
<wsa:Action>{DISCOVERY}/ProbeMatches</wsa:Action>
<wsa:RelatesTo RelationshipType="wsa:Reply">{ID}</wsa:RelatesTo>
</env:Header>
<env:Body><wsd:ProbeMatches><wsd:ProbeMatch>
<wsd:Types>cam:Extra cam:NetworkVideoTransmitter</wsd:Types>
<wsd:Scopes>{scopes}</wsd:Scopes>
<wsd:XAddrs>http://user:secret@example.invalid/onvif/device_service http://10.250.1.1/camera</wsd:XAddrs>
</wsd:ProbeMatch></wsd:ProbeMatches></env:Body>
</env:Envelope>"#
        )
    }

    #[test]
    fn correlated_reply_uses_the_private_sender_and_display_scopes() {
        let xml = reply(SCOPES);
        let camera = parse_reply(xml.as_bytes(), HOST, ID).unwrap();
        assert_eq!(camera.host, HOST);
        assert_eq!(camera.name, "Front Door");
        assert_eq!(camera.model, "CM-7");
        assert_eq!(camera.manufacturer, "Caméra");
        for host in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(169, 254, 1, 1),
            Ipv4Addr::new(203, 0, 113, 1),
        ] {
            assert!(parse_reply(xml.as_bytes(), host, ID).is_none());
        }
    }

    #[test]
    fn unrelated_or_spoofed_messages_are_not_discovery_results() {
        let xml = reply(SCOPES);
        assert!(parse_reply(xml.as_bytes(), HOST, "urn:uuid:not-our-probe").is_none());
        for (case, changed) in [
            (
                "wrong action",
                xml.replace("/ProbeMatches</wsa:Action>", "/Hello</wsa:Action>"),
            ),
            ("wrong relationship", xml.replace("wsa:Reply", "cam:Reply")),
            (
                "wrong correlation namespace",
                xml.replace("wsa:RelatesTo", "cam:RelatesTo"),
            ),
            (
                "wrong matches namespace",
                xml.replace("wsd:ProbeMatches", "cam:ProbeMatches"),
            ),
            (
                "wrong match namespace",
                xml.replace("wsd:ProbeMatch>", "cam:ProbeMatch>"),
            ),
            (
                "wrong camera type namespace",
                xml.replace("cam:NetworkVideoTransmitter", "wsd:NetworkVideoTransmitter"),
            ),
            (
                "undeclared camera type prefix",
                xml.replace(
                    "cam:NetworkVideoTransmitter",
                    "unbound:NetworkVideoTransmitter",
                ),
            ),
            (
                "nested correlation",
                xml.replace(ID, &format!("<cam:Value>{ID}</cam:Value>")),
            ),
            (
                "duplicate correlation",
                xml.replace(
                    "</env:Header>",
                    &format!("<wsa:RelatesTo>{ID}</wsa:RelatesTo></env:Header>"),
                ),
            ),
            (
                "DTD",
                format!("<!DOCTYPE env:Envelope [<!ENTITY x 'ignored'>]>{xml}"),
            ),
            (
                "oversized reply",
                format!("{xml}{}", " ".repeat(MAX_REPLY_BYTES)),
            ),
        ] {
            assert!(
                parse_reply(changed.as_bytes(), HOST, ID).is_none(),
                "{case}"
            );
        }
    }

    #[test]
    fn unsafe_and_invalid_scope_values_cannot_shadow_valid_labels() {
        let xml = reply(&format!(
            "onvif://www.onvif.org.evil.invalid/name/Fake \
             onvif://www.onvif.org/name/Bad%0AName \
             onvif://www.onvif.org/name/Bad%E2%80%AEName \
             onvif://www.onvif.org/name/Bad%FFName \
             onvif://www.onvif.org/name/Bad%GGName \
             onvif://www.onvif.org/name/{} \
             onvif://www.onvif.org/name/%20Garage%2FEntry%20 \
             onvif://www.onvif.org/hardware/Board/A2 \
             onvif://www.onvif.org/model/CM-8 \
             onvif://www.onvif.org/manufacturer/?spoofed",
            "x".repeat(MAX_LABEL_CHARS + 1),
        ));
        let camera = parse_reply(xml.as_bytes(), HOST, ID).unwrap();
        assert_eq!(camera.name, "Garage/Entry");
        assert_eq!(camera.model, "CM-8");
        assert!(camera.manufacturer.is_empty());
    }

    #[test]
    fn repeated_replies_fill_missing_labels_without_duplicating_the_host() {
        let mut cameras = BTreeMap::new();
        for scopes in ["onvif://www.onvif.org/name/Original", SCOPES] {
            record(
                &mut cameras,
                parse_reply(reply(scopes).as_bytes(), HOST, ID).unwrap(),
            );
        }
        let mut cameras = cameras.into_values();
        let camera = cameras.next().unwrap();
        assert_eq!(camera.name, "Original");
        assert_eq!(camera.model, "CM-7");
        assert_eq!(camera.manufacturer, "Caméra");
        assert!(cameras.next().is_none());
    }
}

mod transport;

use std::{net::IpAddr, time::Duration};

use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;
use roxmltree::{Document, Node, ParsingOptions};
use tokio::{
    task::spawn_blocking,
    time::{Instant, timeout, timeout_at},
};
use url::{Position, Url};

use transport::Camera;

const SOAP: &str = "http://www.w3.org/2003/05/soap-envelope";
const DEVICE: &str = "http://www.onvif.org/ver10/device/wsdl";
const MEDIA: &str = "http://www.onvif.org/ver10/media/wsdl";
const SCHEMA: &str = "http://www.onvif.org/ver10/schema";
const DEVICE_SERVICE: &str = "/onvif/device_service";
const RTSP_PORT: u16 = 554;
const MAX_PROFILES: usize = 8;
const MAX_XML_BYTES: usize = 256 * 1024;
const MAX_XML_NODES: u32 = 4096;
const MAX_LABEL_CHARS: usize = 120;
const PREVIEW_SIZE: (u32, u32) = (320, 240);
const MAX_PREVIEW_BYTES: usize = 128 * 1024;
// Leave time within the controller's deadline to return profiles even if
// fetching the optional preview takes its full budget.
const INSPECTION_TIMEOUT: Duration = Duration::from_secs(9);
const OPTIONAL_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct Profile {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: Option<f64>,
    pub(crate) stream: Url,
}

pub(crate) struct Inspection {
    pub(crate) profiles: Vec<Profile>,
    pub(crate) name: String,
    pub(crate) manufacturer: String,
    pub(crate) model: String,
    pub(crate) preview: Option<Bytes>,
}

pub(crate) struct Snapshot {
    camera: Camera,
    uri: Url,
}

impl Snapshot {
    pub(crate) async fn fetch(&self) -> Option<Bytes> {
        self.camera.jpeg(&self.uri).await
    }
}

struct Media {
    camera: Camera,
    service: Url,
    ip: IpAddr,
    rtsp_port: u16,
}

impl Media {
    async fn connect(rtsp: &Url) -> Option<Self> {
        let ip = numeric_host(rtsp)?;
        let camera = Camera::new(rtsp)?;
        let xml = camera
            .soap(
                DEVICE_SERVICE,
                "http://www.onvif.org/ver10/device/wsdl/GetCapabilities",
                "<tds:GetCapabilities><tds:Category>Media</tds:Category></tds:GetCapabilities>",
            )
            .await?;
        let doc = document(&xml)?;
        let capabilities = child(
            response(&doc, DEVICE, "GetCapabilitiesResponse")?,
            DEVICE,
            "Capabilities",
        )?;
        let media = child(capabilities, SCHEMA, "Media")?;
        let service = parse_uri(child(media, SCHEMA, "XAddr")?.text()?)?;
        if !is_origin(&service, "http", ip, 80) {
            return None;
        }
        Some(Self {
            camera,
            service,
            ip,
            rtsp_port: rtsp.port().unwrap_or(RTSP_PORT),
        })
    }

    async fn soap(&self, action: &str, body: &str) -> Option<String> {
        self.camera
            .soap(&self.service[Position::BeforePath..], action, body)
            .await
    }

    async fn profiles(&self) -> Option<String> {
        self.soap(
            "http://www.onvif.org/ver10/media/wsdl/GetProfiles",
            "<trt:GetProfiles/>",
        )
        .await
    }

    async fn device_information(&self) -> Option<(String, String)> {
        let xml = self
            .camera
            .soap(
                DEVICE_SERVICE,
                "http://www.onvif.org/ver10/device/wsdl/GetDeviceInformation",
                "<tds:GetDeviceInformation/>",
            )
            .await?;
        device_information(&xml)
    }

    async fn stream_profile<'a>(
        &self,
        node: Node<'a, '_>,
        accepts: impl FnOnce(&Url) -> bool,
    ) -> Option<(Profile, &'a str)> {
        let token = profile_token(node)?;
        let (width, height, fps) = dimensions(node)?;
        let stream = self.stream_uri(token).await.filter(accepts)?;
        Some((
            Profile {
                width,
                height,
                fps,
                stream,
            },
            token,
        ))
    }

    async fn stream_uri(&self, token: &str) -> Option<Url> {
        let mut body = String::from(concat!(
            "<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream>",
            "<tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>",
        ));
        push_token(&mut body, token);
        body.push_str("</trt:GetStreamUri>");
        self.uri(
            "http://www.onvif.org/ver10/media/wsdl/GetStreamUri",
            "GetStreamUriResponse",
            &body,
        )
        .await
    }

    async fn snapshot_uri(&self, token: &str) -> Option<Url> {
        let mut body = String::from("<trt:GetSnapshotUri>");
        push_token(&mut body, token);
        body.push_str("</trt:GetSnapshotUri>");
        self.uri(
            "http://www.onvif.org/ver10/media/wsdl/GetSnapshotUri",
            "GetSnapshotUriResponse",
            &body,
        )
        .await
        .filter(|uri| is_origin(uri, "http", self.ip, 80))
    }

    async fn preview(&self, token: &str) -> Option<Bytes> {
        let uri = self.snapshot_uri(token).await?;
        let bytes = self.camera.jpeg(&uri).await?;
        spawn_blocking(move || preview_jpeg(&bytes)).await.ok()?
    }

    async fn uri(&self, action: &str, name: &str, body: &str) -> Option<Url> {
        let xml = self.soap(action, body).await?;
        let doc = document(&xml)?;
        let uri = child(
            child(response(&doc, MEDIA, name)?, MEDIA, "MediaUri")?,
            SCHEMA,
            "Uri",
        )?;
        parse_uri(uri.text()?)
    }

    fn is_stream(&self, uri: &Url) -> bool {
        is_origin(uri, "rtsp", self.ip, self.rtsp_port)
    }
}

pub(crate) async fn profiles(rtsp: &Url) -> Vec<Profile> {
    let Some(media) = Media::connect(rtsp).await else {
        return Vec::new();
    };
    let Some(xml) = media.profiles().await else {
        return Vec::new();
    };
    let Some(doc) = document(&xml) else {
        return Vec::new();
    };
    let Some(nodes) = profile_nodes(&doc) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    for node in nodes.take(MAX_PROFILES) {
        if let Some((profile, _)) = media.stream_profile(node, |uri| media.is_stream(uri)).await {
            profiles.push(profile);
        }
    }
    profiles
}

pub(crate) async fn inspect(rtsp: &Url) -> Option<Inspection> {
    let deadline = Instant::now() + INSPECTION_TIMEOUT;
    let media = timeout_at(deadline, Media::connect(rtsp)).await.ok()??;
    let xml = timeout_at(deadline, media.profiles()).await.ok()??;
    let doc = document(&xml)?;
    let nodes = profile_nodes(&doc)?;
    let mut profiles = Vec::new();
    let mut preview_token = None;
    for node in nodes.take(MAX_PROFILES) {
        let lookup =
            media.stream_profile(node, |uri| inspection_stream(uri, media.ip, rtsp.port()));
        let Ok(result) = timeout_at(deadline, lookup).await else {
            break;
        };
        if let Some((profile, token)) = result {
            profiles.push(profile);
            preview_token.get_or_insert(token);
        }
    }

    let (info, preview) = tokio::join!(
        timeout(OPTIONAL_TIMEOUT, media.device_information()),
        timeout(OPTIONAL_TIMEOUT, media.preview(preview_token?))
    );
    let (manufacturer, model) = info.ok().flatten().unwrap_or_default();
    let name = device_name(&manufacturer, &model);
    Some(Inspection {
        profiles,
        name,
        manufacturer,
        model,
        preview: preview.ok().flatten(),
    })
}

pub(crate) async fn discover(rtsp: &Url) -> Option<Snapshot> {
    let media = Media::connect(rtsp).await?;
    let xml = media.profiles().await?;
    let doc = document(&xml)?;
    let nodes = profile_nodes(&doc)?;
    // Never assume a match is unique if there are profiles we won't check.
    if nodes.clone().nth(MAX_PROFILES).is_some() {
        return None;
    }
    let mut matched = None;
    for node in nodes {
        let token = profile_token(node)?;
        let uri = media.stream_uri(token).await?;
        if media.is_stream(&uri) && matches_stream(rtsp, &uri) && matched.replace(token).is_some() {
            return None;
        }
    }
    let uri = media.snapshot_uri(matched?).await?;
    Some(Snapshot {
        camera: media.camera,
        uri,
    })
}

fn inspection_stream(uri: &Url, ip: IpAddr, explicit_port: Option<u16>) -> bool {
    let port = uri.port().unwrap_or(RTSP_PORT);
    // When discovering a camera by IP, keep the same host and allow a
    // non-privileged alternate RTSP port. Inspection never dials this URL.
    port != 0
        && explicit_port.map_or(port == RTSP_PORT || port >= 1024, |p| p == port)
        && is_origin(uri, "rtsp", ip, port)
}

fn preview_jpeg(bytes: &[u8]) -> Option<Bytes> {
    let mut frame = super::still::decode_jpeg(bytes, PREVIEW_SIZE)?;
    if frame.width() > PREVIEW_SIZE.0 || frame.height() > PREVIEW_SIZE.1 {
        frame = frame.thumbnail(PREVIEW_SIZE.0, PREVIEW_SIZE.1);
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 75)
        .encode_image(&frame)
        .ok()?;
    (jpeg.len() <= MAX_PREVIEW_BYTES).then(|| Bytes::from(jpeg))
}

fn device_information(xml: &str) -> Option<(String, String)> {
    let doc = document(xml)?;
    let info = response(&doc, DEVICE, "GetDeviceInformationResponse")?;
    let label = |field| {
        child(info, DEVICE, field)
            .and_then(|node| node.text())
            .map(str::trim)
            .filter(|value| {
                value.chars().take(MAX_LABEL_CHARS + 1).count() <= MAX_LABEL_CHARS
                    && !value.contains("://")
                    && !value.chars().any(|c| {
                        c.is_control()
                            || matches!(
                                c, '\u{061c}' | '\u{200e}'..='\u{200f}'
                                    | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                            )
                    })
            })
            .unwrap_or_default()
            .to_owned()
    };
    Some((label("Manufacturer"), label("Model")))
}

fn device_name(manufacturer: &str, model: &str) -> String {
    if model.is_empty() {
        manufacturer.to_owned()
    } else if manufacturer.is_empty()
        || manufacturer.chars().count() + model.chars().count() >= MAX_LABEL_CHARS
    {
        model.to_owned()
    } else {
        format!("{manufacturer} {model}")
    }
}

fn matches_stream(saved: &Url, advertised: &Url) -> bool {
    // Some cameras add an ONVIF query even when playback requires none. Only
    // relax it if the saved URL has no query; otherwise it may select a channel.
    saved
        .path()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(advertised.path().trim_end_matches('/'))
        && saved
            .query()
            .is_none_or(|query| Some(query) == advertised.query())
}

fn numeric_host(url: &Url) -> Option<IpAddr> {
    url.host_str()?.trim_matches(['[', ']']).parse().ok()
}

fn is_origin(url: &Url, scheme: &str, ip: IpAddr, port: u16) -> bool {
    url.scheme() == scheme
        && numeric_host(url) == Some(ip)
        && url.port_or_known_default().unwrap_or(RTSP_PORT) == port
}

fn parse_uri(text: &str) -> Option<Url> {
    let text = text.trim();
    if text.len() > 4096
        || text.contains('\\')
        || text.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let mut url = Url::parse(text).ok()?;
    if url.fragment().is_some() {
        return None;
    }
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    Some(url)
}

fn document(xml: &str) -> Option<Document<'_>> {
    if xml.len() > MAX_XML_BYTES {
        return None;
    }
    Document::parse_with_options(
        xml,
        ParsingOptions {
            nodes_limit: MAX_XML_NODES,
            ..Default::default()
        },
    )
    .ok()
}

fn child<'a, 'input>(node: Node<'a, 'input>, ns: &str, name: &str) -> Option<Node<'a, 'input>> {
    let mut children = node.children().filter(|n| n.has_tag_name((ns, name)));
    let child = children.next()?;
    children.next().is_none().then_some(child)
}

fn response<'a, 'input>(
    doc: &'a Document<'input>,
    ns: &str,
    name: &str,
) -> Option<Node<'a, 'input>> {
    let root = doc.root_element();
    if !root.has_tag_name((SOAP, "Envelope")) {
        return None;
    }
    child(child(root, SOAP, "Body")?, ns, name)
}

fn profile_nodes<'a, 'input>(
    doc: &'a Document<'input>,
) -> Option<impl Iterator<Item = Node<'a, 'input>> + Clone> {
    Some(
        response(doc, MEDIA, "GetProfilesResponse")?
            .children()
            .filter(|node| node.has_tag_name((MEDIA, "Profiles"))),
    )
}

fn profile_token<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attribute("token").filter(|token| !token.is_empty())
}

fn dimensions(node: Node<'_, '_>) -> Option<(u32, u32, Option<f64>)> {
    let config = child(node, SCHEMA, "VideoEncoderConfiguration")?;
    let resolution = child(config, SCHEMA, "Resolution")?;
    let width: u32 = child(resolution, SCHEMA, "Width")?
        .text()?
        .trim()
        .parse()
        .ok()?;
    let height: u32 = child(resolution, SCHEMA, "Height")?
        .text()?
        .trim()
        .parse()
        .ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let fps = child(config, SCHEMA, "RateControl")
        .and_then(|rate| {
            child(rate, SCHEMA, "FrameRateLimit")?
                .text()?
                .trim()
                .parse::<f64>()
                .ok()
        })
        .filter(|fps| fps.is_finite() && *fps > 0.0);
    Some((width, height, fps))
}

fn push_token(body: &mut String, token: &str) {
    body.push_str("<trt:ProfileToken>");
    for c in token.chars() {
        match c {
            '&' => body.push_str("&amp;"),
            '<' => body.push_str("&lt;"),
            '>' => body.push_str("&gt;"),
            '\r' => body.push_str("&#13;"),
            _ => body.push(c),
        }
    }
    body.push_str("</trt:ProfileToken>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_uris_keep_the_pinned_origin_and_discard_userinfo() {
        let ip = "fdab::1".parse().unwrap();
        let uri = parse_uri("rtsp://other:secret@[fdab::1]:8554/cam?channel=2").unwrap();
        assert_eq!(uri.as_str(), "rtsp://[fdab::1]:8554/cam?channel=2");
        assert!(is_origin(&uri, "rtsp", ip, 8554));
        assert!(!is_origin(&uri, "rtsp", ip, RTSP_PORT));
        let uri = parse_uri("http://[fdab::1]:80/photo").unwrap();
        assert!(is_origin(&uri, "http", ip, 80));
        for raw in [
            "http://[fdab::2]/photo",
            "http://[fdab::1]:8080/photo",
            "https://[fdab::1]:80/photo",
        ] {
            assert!(!is_origin(&parse_uri(raw).unwrap(), "http", ip, 80));
        }
    }

    #[test]
    fn ip_inspection_only_accepts_rtsp_on_the_pinned_host_and_safe_ports() {
        let ip = "192.168.1.2".parse().unwrap();
        for (raw, accepted) in [
            ("rtsp://192.168.1.2/live", true),
            ("rtsp://192.168.1.2:8554/live", true),
            ("rtsp://192.168.1.2:0/live", false),
            ("rtsp://192.168.1.2:80/live", false),
            ("rtsp://192.168.1.3:8554/live", false),
            ("rtsp://camera.local:8554/live", false),
            ("http://192.168.1.2:8554/live", false),
        ] {
            let uri = parse_uri(raw).unwrap();
            assert_eq!(inspection_stream(&uri, ip, None), accepted, "{raw}");
        }
        let uri = parse_uri("rtsp://192.168.1.2:8554/live").unwrap();
        assert!(inspection_stream(&uri, ip, Some(8554)));
        assert!(!inspection_stream(&uri, ip, Some(RTSP_PORT)));
    }

    #[test]
    fn device_information_ignores_identifiers_and_unsafe_labels() {
        let info = |fields: &str| {
            device_information(&format!(
                r#"<s:Envelope xmlns:s="{SOAP}" xmlns:d="{DEVICE}">
                <s:Body><d:GetDeviceInformationResponse>{fields}</d:GetDeviceInformationResponse></s:Body>
                </s:Envelope>"#
            ))
            .unwrap()
        };
        let (manufacturer, model) = info(
            "<d:Manufacturer> ACME </d:Manufacturer><d:Model>Cam 2</d:Model>\
             <d:HardwareId>other</d:HardwareId><d:SerialNumber>private</d:SerialNumber>\
             <d:FirmwareVersion>1.0</d:FirmwareVersion>",
        );
        assert_eq!(device_name(&manufacturer, &model), "ACME Cam 2");
        assert_eq!(manufacturer, "ACME");
        assert_eq!(model, "Cam 2");

        let (manufacturer, model) = info(
            "<d:Manufacturer>https://user:secret@example.com</d:Manufacturer>\
             <d:Model>Cam&#x202e;2</d:Model>",
        );
        assert!(device_name(&manufacturer, &model).is_empty());

        let model = "界".repeat(MAX_LABEL_CHARS);
        assert_eq!(device_name("ACME", &model), model);
        assert!(info(&format!("<d:Model>{model}界</d:Model>")).1.is_empty());
    }

    #[test]
    fn preview_downsamples_without_upscaling_or_distorting() {
        for (original, expected) in [((1280, 720), (320, 180)), ((160, 120), (160, 120))] {
            let frame = image::GrayImage::from_pixel(original.0, original.1, image::Luma([96]));
            let mut jpeg = Vec::new();
            JpegEncoder::new(&mut jpeg).encode_image(&frame).unwrap();
            let preview = preview_jpeg(&jpeg).unwrap();
            let image =
                image::load_from_memory_with_format(&preview, image::ImageFormat::Jpeg).unwrap();
            assert_eq!((image.width(), image.height()), expected);
            assert!(preview.len() <= MAX_PREVIEW_BYTES);
        }
        assert!(preview_jpeg(b"broken image").is_none());
    }

    #[test]
    fn only_a_missing_query_allows_camera_added_parameters() {
        let stream = Url::parse("rtsp://192.168.1.2/Live/Main/?channel=2&extra=1").unwrap();
        let base = "rtsp://192.168.1.2/live/main";
        for (suffix, matched) in [
            ("", true),
            ("?channel=2&extra=1", true),
            ("?channel=2", false),
            ("?channel=1&extra=1", false),
            ("/2", false),
        ] {
            let saved = Url::parse(&format!("{base}{suffix}")).unwrap();
            assert_eq!(matches_stream(&saved, &stream), matched, "{suffix}");
        }
    }

    #[test]
    fn profile_xml_uses_namespaces_and_preserves_a_token_as_text() {
        let xml = format!(
            r#"<s:Envelope xmlns:s="{SOAP}" xmlns:m="{MEDIA}" xmlns:t="{SCHEMA}">
            <s:Body><m:GetProfilesResponse><m:Profiles token="foo&lt;bar&gt;&amp;&#13;">
                <t:VideoEncoderConfiguration><t:Resolution><t:Width>3840</t:Width><t:Height>2160</t:Height></t:Resolution>
                <t:RateControl><t:FrameRateLimit>25</t:FrameRateLimit></t:RateControl></t:VideoEncoderConfiguration>
            </m:Profiles></m:GetProfilesResponse></s:Body></s:Envelope>"#
        );
        let doc = document(&xml).unwrap();
        let profile = profile_nodes(&doc).unwrap().next().unwrap();
        assert_eq!(dimensions(profile), Some((3840, 2160, Some(25.0))));
        let mut request = format!(r#"<trt:GetSnapshotUri xmlns:trt="{MEDIA}">"#);
        push_token(&mut request, profile_token(profile).unwrap());
        request.push_str("</trt:GetSnapshotUri>");
        let doc = document(&request).unwrap();
        let token = child(doc.root_element(), MEDIA, "ProfileToken").unwrap();
        assert_eq!(token.text(), Some("foo<bar>&\r"));
    }
}

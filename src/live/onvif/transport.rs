use std::{
    mem::MaybeUninit,
    net::IpAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use http_auth::{ChallengeParser, DigestClient, PasswordParams};
use percent_encoding::percent_decode_str;
use reqwest::{Client, Request, StatusCode, header};
use sha1::{Digest as _, Sha1};
use url::{Position, Url};

const MAX_SOAP: usize = 512 * 1024;
const MAX_JPEG: usize = 4 * 1024 * 1024;
const CAPABILITIES: &str = "http://www.onvif.org/ver10/device/wsdl/GetCapabilities";
const ENVELOPE: &str = concat!(
    r#"<?xml version="1.0" encoding="UTF-8"?>"#,
    r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" "#,
    r#"xmlns:tds="http://www.onvif.org/ver10/device/wsdl" "#,
    r#"xmlns:trt="http://www.onvif.org/ver10/media/wsdl" "#,
    r#"xmlns:tt="http://www.onvif.org/ver10/schema">"#,
);
const SECURITY: &str = concat!(
    r#"<s:Header><wsse:Security s:mustUnderstand="1" "#,
    r#"xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" "#,
    r#"xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">"#,
    "<wsse:UsernameToken><wsse:Username>",
);
const PASSWORD: &str = concat!(
    "</wsse:Username>",
    r#"<wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">"#,
);
const NONCE: &str = concat!(
    "</wsse:Password>",
    r#"<wsse:Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary">"#,
);
const SECURITY_END: &str = "</wsu:Created></wsse:UsernameToken></wsse:Security></s:Header>";
const BODY_START: &str = "<s:Body>";
const BODY_END: &str = "</s:Body></s:Envelope>";

pub(super) struct Camera {
    origin: Url,
    credentials: Option<Credentials>,
    client: Client,
}

struct Credentials {
    username: String,
    password: String,
}

impl Camera {
    pub(super) fn new(rtsp: &Url) -> Option<Self> {
        let host = rtsp.host_str()?;
        let ip: IpAddr = host.trim_matches(['[', ']']).parse().ok()?;
        if rtsp.scheme() != "rtsp" || !crate::network::allowed_ip(ip, false) {
            return None;
        }
        let origin = Url::parse(&format!("http://{host}/")).ok()?;
        let credentials = if rtsp.username().is_empty() && rtsp.password().is_none() {
            None
        } else {
            Some(Credentials {
                username: percent_decode_str(rtsp.username())
                    .decode_utf8()
                    .ok()?
                    .into_owned(),
                password: percent_decode_str(rtsp.password().unwrap_or_default())
                    .decode_utf8()
                    .ok()?
                    .into_owned(),
            })
        };
        let client = Client::builder()
            .no_proxy()
            .referer(false)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
            .ok()?;
        Some(Self {
            origin,
            credentials,
            client,
        })
    }

    fn accepts(&self, url: &Url) -> bool {
        url.scheme() == "http"
            && url.host() == self.origin.host()
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    }

    fn soap_url(&self, path: &str) -> Option<Url> {
        if !path.starts_with('/') {
            return None;
        }
        // Unlike join, concatenation treats even // as an HTTP path, never a new authority.
        Url::parse(&format!("{}{path}", &self.origin[..Position::BeforePath])).ok()
    }

    pub(super) async fn soap(&self, path: &str, action: &str, body: &str) -> Option<String> {
        let url = self.soap_url(path)?;
        let credentials = if action == CAPABILITIES {
            None
        } else {
            self.credentials.as_ref()
        };
        let content_type = format!("application/soap+xml; charset=utf-8; action=\"{action}\"");
        let build = |url: Url, token| {
            self.client
                .post(url)
                .header(header::CONTENT_TYPE, content_type.as_str())
                .body(soap_envelope(body, token)?)
                .build()
                .ok()
        };
        // A username-only RTSP link need not imply a SOAP login. Some
        // cameras reject an unsolicited empty-password UsernameToken even
        // though they advertise profiles publicly. Keep the signed path for
        // devices that actually require it, and keep JPEG auth independent.
        if credentials.is_some_and(|c| c.password.is_empty()) {
            let response = self.client.execute(build(url.clone(), None)?).await.ok()?;
            let status = response.status();
            if !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                let xml = String::from_utf8(read_body(response, MAX_SOAP).await?).ok()?;
                if !authentication_fault(&xml) {
                    return status.is_success().then_some(xml);
                }
            }
        }
        let bytes = self
            .fetch(&url, credentials, MAX_SOAP, |url| build(url, credentials))
            .await?;
        String::from_utf8(bytes).ok()
    }

    pub(super) async fn jpeg(&self, url: &Url) -> Option<Bytes> {
        // Some cameras omit required query parameters from GetSnapshotUri.
        // Match only the advertised endpoint, never a camera-supplied redirect.
        let url = super::super::setup::snapshot_link(url);
        let bytes = self
            .fetch(url, self.credentials.as_ref(), MAX_JPEG, |url| {
                self.client
                    .get(url)
                    .header(header::ACCEPT, "image/jpeg")
                    .build()
                    .ok()
            })
            .await?;
        (bytes.starts_with(b"\xff\xd8\xff") && bytes.ends_with(b"\xff\xd9"))
            .then(|| Bytes::from(bytes))
    }

    async fn fetch(
        &self,
        url: &Url,
        credentials: Option<&Credentials>,
        limit: usize,
        build: impl Fn(Url) -> Option<Request>,
    ) -> Option<Vec<u8>> {
        if !self.accepts(url) {
            return None;
        }
        let mut response = self.client.execute(build(url.clone())?).await.ok()?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let credentials = credentials?;
            let mut challenge = digest_challenge(response.headers())?;
            drop(response);
            // Generate a fresh UsernameToken on retry and sign the actual body for auth-int.
            let mut request = build(url.clone())?;
            let authorization = credentials.authorize(&mut challenge, &request)?;
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, authorization);
            response = self.client.execute(request).await.ok()?;
        }
        if !response.status().is_success() {
            return None;
        }
        read_body(response, limit).await
    }
}

async fn read_body(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let content_length = response.content_length().unwrap_or_default();
    if content_length > limit as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(content_length as usize);
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

fn authentication_fault(xml: &str) -> bool {
    if !xml.contains("Fault") {
        return false;
    }
    super::document(xml).is_some_and(|doc| {
        super::response(&doc, super::SOAP, "Fault").is_some_and(|fault| {
            fault.descendants().any(|node| {
                node.has_tag_name((super::SOAP, "Value"))
                    && node.text().is_some_and(|v| {
                        matches!(
                            v.trim().rsplit(':').next(),
                            Some("NotAuthorized" | "FailedAuthentication")
                        )
                    })
            })
        })
    })
}

impl Credentials {
    fn append_token(&self, xml: &mut String, nonce: [u8; 16], created: &str) -> Option<()> {
        xml.push_str(SECURITY);
        for ch in self.username.chars() {
            match ch {
                '&' => xml.push_str("&amp;"),
                '<' => xml.push_str("&lt;"),
                '>' => xml.push_str("&gt;"),
                '\r' => xml.push_str("&#13;"),
                '\t' | '\n' => xml.push(ch),
                ch if ch < ' ' || matches!(ch, '\u{fffe}' | '\u{ffff}') => return None,
                _ => xml.push(ch),
            }
        }
        let mut digest = Sha1::new();
        digest.update(nonce);
        digest.update(created.as_bytes());
        digest.update(self.password.as_bytes());
        xml.push_str(PASSWORD);
        BASE64.encode_string(digest.finalize(), xml);
        xml.push_str(NONCE);
        BASE64.encode_string(nonce, xml);
        xml.push_str("</wsse:Nonce><wsu:Created>");
        xml.push_str(created);
        xml.push_str(SECURITY_END);
        Some(())
    }

    fn authorize(
        &self,
        challenge: &mut DigestClient,
        request: &Request,
    ) -> Option<header::HeaderValue> {
        let auth = challenge
            .respond(&PasswordParams {
                username: &self.username,
                password: &self.password,
                uri: &request.url()[Position::BeforePath..Position::AfterQuery],
                method: request.method().as_str(),
                body: Some(
                    request
                        .body()
                        .and_then(reqwest::Body::as_bytes)
                        .unwrap_or_default(),
                ),
            })
            .ok()?;
        let mut value = header::HeaderValue::try_from(auth).ok()?;
        value.set_sensitive(true);
        Some(value)
    }
}

fn digest_challenge(headers: &header::HeaderMap) -> Option<DigestClient> {
    headers
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(ChallengeParser::new)
        .filter_map(Result::ok)
        .find_map(|challenge| DigestClient::try_from(&challenge).ok())
}

fn soap_envelope(body: &str, credentials: Option<&Credentials>) -> Option<String> {
    let mut xml = String::with_capacity(
        ENVELOPE.len()
            + BODY_START.len()
            + body.len()
            + BODY_END.len()
            + credentials.map_or(0, |credentials| 800 + credentials.username.len()),
    );
    xml.push_str(ENVELOPE);
    if let Some(credentials) = credentials {
        credentials.append_token(&mut xml, rand::random(), &utc_timestamp()?)?;
    }
    xml.push_str(BODY_START);
    xml.push_str(body);
    xml.push_str(BODY_END);
    Some(xml)
}

fn utc_timestamp() -> Option<String> {
    let seconds: libc::time_t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .try_into()
        .ok()?;
    let mut time = MaybeUninit::uninit();
    // gmtime_r initializes the caller-owned tm on success, returning null otherwise.
    let time = unsafe { libc::gmtime_r(&seconds, time.as_mut_ptr()).as_ref()? };
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        time.tm_year + 1900,
        time.tm_mon + 1,
        time.tm_mday,
        time.tm_hour,
        time.tm_min,
        time.tm_sec,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_transport_stays_on_private_http_origin() {
        for rtsp in [
            "rtsp://camera.local/main",
            "rtsp://8.8.8.8/main",
            "rtsp://127.0.0.1/main",
            "rtsp://169.254.169.254/main",
            "rtsp://[::ffff:127.0.0.1]/main",
            "https://192.168.10.13/main",
        ] {
            assert!(Camera::new(&Url::parse(rtsp).unwrap()).is_none(), "{rtsp}");
        }
        let camera = Camera::new(&Url::parse("rtsp://192.168.10.13:8554/main").unwrap()).unwrap();
        for endpoint in [
            "http://192.168.10.14/image",
            "http://192.168.10.13:8554/image",
            "http://viewer@192.168.10.13/image",
            "http://192.168.10.13/image#fragment",
            "https://192.168.10.13/image",
        ] {
            assert!(
                !camera.accepts(&Url::parse(endpoint).unwrap()),
                "{endpoint}"
            );
        }
        assert!(camera.accepts(&Url::parse("http://192.168.10.13:80/image?x=1").unwrap()));
        assert_eq!(
            camera
                .soap_url("//192.168.10.14/onvif?x=1")
                .unwrap()
                .as_str(),
            "http://192.168.10.13//192.168.10.14/onvif?x=1",
        );
        let camera = Camera::new(&Url::parse("rtsp://[fd12::e]:8554/main").unwrap()).unwrap();
        assert!(camera.accepts(&Url::parse("http://[fd12::e]/image").unwrap()));
    }

    #[test]
    fn only_soap_authentication_faults_request_a_username_token() {
        for (code, expected) in [
            ("ter:NotAuthorized", true),
            ("wsse:FailedAuthentication", true),
            ("ter:InvalidArgVal", false),
        ] {
            let xml = format!(
                "{ENVELOPE}{BODY_START}<s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>{code}</s:Value></s:Subcode></s:Code></s:Fault>{BODY_END}"
            );
            assert_eq!(authentication_fault(&xml), expected);
        }
        let profile = format!(
            "{ENVELOPE}{BODY_START}<trt:Profiles><tt:Name>Fault:NotAuthorized</tt:Name></trt:Profiles>{BODY_END}"
        );
        assert!(!authentication_fault(&profile));
    }

    #[test]
    fn username_token_escapes_username_and_hashes_decoded_password() {
        let rtsp = Url::parse("rtsp://view%3C%26%3E:p%40ss%26word%3D1@192.168.10.13/main").unwrap();
        let camera = Camera::new(&rtsp).unwrap();
        let mut xml = ENVELOPE.to_owned();
        camera
            .credentials
            .unwrap()
            .append_token(
                &mut xml,
                std::array::from_fn(|i| i as u8),
                "2026-01-02T03:04:05Z",
            )
            .unwrap();
        xml.push_str("</s:Envelope>");
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let text = |name| {
            doc.descendants()
                .find(|node| node.has_tag_name(name))
                .unwrap()
                .text()
                .unwrap()
        };
        assert_eq!(text("Username"), "view<&>");
        assert_eq!(text("Nonce"), "AAECAwQFBgcICQoLDA0ODw==");
        assert_eq!(text("Password"), "WcEg7dzEsmvfsnDZNzNP3CRDRBA=");
    }

    #[test]
    fn digest_signs_query_and_never_uses_basic() {
        let mut headers = header::HeaderMap::new();
        headers.append(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static(r#"Basic realm="camera""#),
        );
        assert!(digest_challenge(&headers).is_none());
        headers.append(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static(r#"Digest realm="camera", nonce="123""#),
        );
        let mut challenge = digest_challenge(&headers).unwrap();
        let credentials = Credentials {
            username: "viewer".into(),
            password: "p@ss&word=1".into(),
        };
        let url =
            Url::parse("http://192.168.10.13/snapshot.jpg?channel=2&profile=hi%2Flo").unwrap();
        let request = Request::new(reqwest::Method::GET, url);
        let authorization = credentials.authorize(&mut challenge, &request).unwrap();
        let authorization = authorization.to_str().unwrap();
        assert!(authorization.starts_with("Digest "));
        assert!(authorization.contains(r#"uri="/snapshot.jpg?channel=2&profile=hi%2Flo""#));
        assert!(authorization.contains(r#"response="8e6495bafe22df0c73a87b66c49d3bb0""#));
    }
}

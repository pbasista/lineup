use super::{
    Range, Span,
    store::{Revision, now},
};
use anyhow::{Result, ensure};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use reqwest::{
    Client, Method, Response,
    dns::{Name, Resolve, Resolving},
};
use serde_json::Value;
#[cfg(test)]
use std::net::SocketAddr;
use std::{ffi::CString, net::IpAddr, time::Duration};
use url::Url;

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| public_ip(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(std::io::Error::other("no public media address").into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (192, 168, _)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            )
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .domain()
            .is_some_and(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
}

pub(super) struct Origin {
    client: Client,
    #[cfg(test)]
    fixture: Option<SocketAddr>,
}

#[derive(Clone, PartialEq)]
pub(super) struct Source {
    pub url: Url,
    headers: HeaderMap,
}

impl Source {
    pub fn request_origin(&self) -> Option<&[u8]> {
        self.headers.get(header::ORIGIN).map(HeaderValue::as_bytes)
    }
}

impl Origin {
    pub fn new(#[cfg(test)] fixture: Option<SocketAddr>) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(PublicDns))
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(2)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 4 && allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("disallowed media redirect")
                }
            }))
            .build()?;
        Ok(Self {
            client,
            #[cfg(test)]
            fixture,
        })
    }

    pub fn parse(&self, track: &Value) -> Result<Source> {
        let url = Url::parse(track["url"].as_str().unwrap_or(""))
            .map_err(|_| anyhow::anyhow!("invalid media URL"))?;
        let approved = allowed(&url);
        #[cfg(test)]
        let approved = approved
            || self.fixture.is_some_and(|fixture| {
                url.scheme() == "http"
                    && url.host_str() == Some("127.0.0.1")
                    && url.port() == Some(fixture.port())
                    && url.username().is_empty()
                    && url.password().is_none()
            });
        ensure!(approved, "unapproved media origin");
        let mut headers = HeaderMap::new();
        for name in [
            header::USER_AGENT,
            header::ACCEPT,
            header::ACCEPT_LANGUAGE,
            header::ORIGIN,
            header::REFERER,
            http::HeaderName::from_static("sec-fetch-mode"),
        ] {
            if let Some(value) = track["headers"][name.as_str()].as_str().or_else(|| {
                track["headers"]
                    .as_object()?
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name.as_str()))
                    .and_then(|(_, v)| v.as_str())
            }) {
                ensure!(value.len() <= 2048, "media request header too long");
                headers.insert(name, HeaderValue::from_str(value)?);
            }
        }
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        Ok(Source { url, headers })
    }

    pub async fn fetch(
        &self,
        source: &Source,
        head: bool,
        range: Option<Range>,
        expected: Option<&Revision>,
    ) -> Result<Reply, StatusCode> {
        let mut request = self
            .client
            .request(
                if head { Method::HEAD } else { Method::GET },
                source.url.clone(),
            )
            .headers(source.headers.clone());
        if let Some(range) = range {
            request = request.header(header::RANGE, range.header());
            if let Some(validator) = expected.and_then(|r| r.validator.as_deref()) {
                request = request.header(header::IF_RANGE, validator);
            }
        }
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            }
        })?;
        Ok(parse(response, range).unwrap_or(Reply::Invalid))
    }
}

pub(super) enum Reply {
    Media(Upstream),
    Invalid,
    Unsatisfied(u64),
    Error(StatusCode),
}

pub(super) struct Upstream {
    pub response: Response,
    pub revision: Revision,
    pub span: Span,
    pub partial: bool,
    pub retain: bool,
}

fn unique(headers: &HeaderMap, key: http::HeaderName) -> Option<Option<&str>> {
    let mut values = headers.get_all(key).iter();
    match values.next() {
        Some(value) if values.next().is_none() => Some(Some(value.to_str().ok()?)),
        Some(_) => None,
        None => Some(None),
    }
}

fn strong_tag(tag: &str) -> bool {
    tag.len() >= 2
        && tag.len() <= 512
        && tag.starts_with('"')
        && tag.ends_with('"')
        && tag[1..tag.len() - 1]
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
}

fn date(headers: &HeaderMap) -> Option<u64> {
    unique(headers, header::DATE).flatten().and_then(http_date)
}

fn strong_validator(headers: &HeaderMap, date: Option<u64>) -> Option<Option<&str>> {
    // RFC 9110 §§8.8.2.2, 13.1.5: only use a date in If-Range when there is
    // no entity tag and the response Date is at least 60 seconds newer.
    Some(match unique(headers, header::ETAG)? {
        Some(tag) => strong_tag(tag).then_some(tag),
        None => date.and_then(|date| {
            let modified = unique(headers, header::LAST_MODIFIED)??;
            // Only reuse IMF-fixdate on the wire, not the obsolete date forms
            // that are also accepted when interpreting freshness.
            if modified.len() != 29 || !modified.as_bytes()[3..].starts_with(b", ") {
                return None;
            }
            let at = http_date(modified)?;
            (at.checked_add(60)? <= date).then_some(modified)
        }),
    })
}

fn parse(response: Response, range: Option<Range>) -> Option<Reply> {
    let status = response.status();
    let headers = response.headers();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        let value = unique(headers, header::CONTENT_RANGE)??;
        return Some(Reply::Unsatisfied(super::number(
            value.strip_prefix("bytes */")?,
        )?));
    }
    if !matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
        let status = match status.as_u16() {
            401 | 403 | 404 | 410 | 429 | 503 => status,
            _ => StatusCode::BAD_GATEWAY,
        };
        return Some(Reply::Error(status));
    }
    if unique(headers, header::CONTENT_ENCODING)?
        .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
    {
        return None;
    }
    let content_length = match unique(headers, header::CONTENT_LENGTH)? {
        Some(s) => Some(super::number(s)?),
        None => None,
    };
    let partial = status == StatusCode::PARTIAL_CONTENT;
    let content_range = unique(headers, header::CONTENT_RANGE)?;
    let (span, total) = if partial {
        let (part, total) = content_range?.strip_prefix("bytes ")?.split_once('/')?;
        let total = super::number(total)?;
        let (start, end) = part.split_once('-')?;
        let span = Span {
            start: super::number(start)?,
            end: super::number(end)?.checked_add(1)?,
        };
        if range?.resolve(total)? != span
            || content_length.is_some_and(|length| length != span.len())
        {
            return None;
        }
        (span, total)
    } else {
        if content_range.is_some() {
            return None;
        }
        let total = content_length?;
        (Span::whole(total), total)
    };
    if total == 0 || total > i64::MAX as u64 {
        return None;
    }
    let mime = unique(headers, header::CONTENT_TYPE)?
        .filter(|s| s.len() <= 256)
        .map(str::to_owned);
    if mime
        .as_deref()
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("multipart/"))
    {
        return None;
    }
    let date = date(headers);
    let validator = strong_validator(headers, date)?.map(str::to_owned);
    let (retain, expires, must_revalidate) = retention(headers, date, now());
    Some(Reply::Media(Upstream {
        response,
        revision: Revision {
            total,
            mime,
            validator,
            expires,
            must_revalidate,
        },
        span,
        partial,
        retain,
    }))
}

fn http_date(value: &str) -> Option<u64> {
    let value = CString::new(value).ok()?;
    for format in [
        c"%a, %d %b %Y %H:%M:%S GMT",
        c"%A, %d-%b-%y %H:%M:%S GMT",
        c"%a %b %e %H:%M:%S %Y",
    ] {
        // SAFETY: tm is a plain C struct; both strings are terminated.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let end = unsafe { libc::strptime(value.as_ptr(), format.as_ptr(), &mut tm) };
        if !end.is_null() && unsafe { *end } == 0 {
            return u64::try_from(unsafe { libc::timegm(&mut tm) }).ok();
        }
    }
    None
}

fn retention(headers: &HeaderMap, date: Option<u64>, now: u64) -> (bool, Option<u64>, bool) {
    let mut valid = true;
    let mut max_age = None;
    let mut must_revalidate = false;
    for value in headers.get_all(header::CACHE_CONTROL) {
        let Ok(value) = value.to_str() else {
            return (false, None, false);
        };
        for directive in value.split(',') {
            let directive = directive.trim();
            let (name, value) = directive
                .split_once('=')
                .map_or((directive, None), |(name, value)| {
                    (name.trim(), Some(value.trim()))
                });
            match name.to_ascii_lowercase().as_str() {
                "no-store" | "no-cache" => valid = false,
                "must-revalidate" => must_revalidate = true,
                "max-age" => {
                    if let Some(age) = value.and_then(|s| {
                        super::number(
                            s.strip_prefix('"')
                                .and_then(|s| s.strip_suffix('"'))
                                .unwrap_or(s),
                        )
                    }) {
                        if max_age.replace(age).is_some_and(|prior| prior != age) {
                            valid = false;
                        }
                    } else {
                        valid = false;
                    }
                }
                _ => {}
            }
        }
    }
    if headers.get_all(header::VARY).iter().any(|value| {
        value.to_str().ok().is_none_or(|value| {
            value.split(',').any(|name| {
                let name = name.trim();
                // Accept-Encoding is fixed to identity; identity keys include
                // the extractor's outbound Origin, never a player-supplied one.
                !name.eq_ignore_ascii_case("accept-encoding")
                    && !name.eq_ignore_ascii_case("origin")
            })
        })
    }) {
        valid = false;
    }
    if headers.get_all(header::PRAGMA).iter().any(|value| {
        value.to_str().ok().is_none_or(|s| {
            s.split(',')
                .any(|s| s.trim().eq_ignore_ascii_case("no-cache"))
        })
    }) {
        valid = false;
    }
    let age = match unique(headers, header::AGE) {
        Some(None) => 0,
        Some(Some(s)) => super::number(s).unwrap_or(u64::MAX),
        None => u64::MAX,
    }
    .max(date.map_or(0, |date| now.saturating_sub(date)));
    let expires = if let Some(max_age) = max_age {
        Some(now.saturating_add(max_age.saturating_sub(age)))
    } else {
        match unique(headers, header::EXPIRES) {
            Some(None) => None,
            Some(Some(s)) => Some(http_date(s).map_or(0, |expires| {
                let origin = date.unwrap_or(now);
                now.saturating_add(expires.saturating_sub(origin).saturating_sub(age))
            })),
            None => Some(0),
        }
    };
    (
        valid && expires.map_or(!must_revalidate, |time| time > now),
        expires,
        must_revalidate,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_origin_and_public_address_boundary() {
        assert!(allowed(
            &Url::parse("https://rr1.example.googlevideo.com/videoplayback").unwrap()
        ));
        for url in [
            "https://googlevideo.com.evil.example/a",
            "https://googlevideo.com@127.0.0.1/a",
            "https://rr1.googlevideo.com:8443/a",
            "http://rr1.googlevideo.com/a",
            "https://user@rr1.googlevideo.com/a",
        ] {
            assert!(!allowed(&Url::parse(url).unwrap()), "{url}");
        }
        for address in [
            "127.0.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "2002:7f00:1::1",
        ] {
            assert!(!public_ip(address.parse().unwrap()), "{address}");
        }
        for address in ["8.8.8.8", "2607:f8b0::1"] {
            assert!(public_ip(address.parse().unwrap()));
        }
    }

    #[test]
    fn googlevideo_private_freshness_and_last_modified_validator() {
        let mut headers = HeaderMap::new();
        const DATE: &str = "Wed, 16 Dec 2026 17:39:20 GMT";
        const MODIFIED: &str = "Mon, 07 Dec 2026 05:54:28 GMT";
        for (name, value) in [
            (header::DATE, DATE),
            (header::EXPIRES, DATE),
            (header::LAST_MODIFIED, MODIFIED),
            (header::CACHE_CONTROL, "private, max-age=21298"),
            (header::VARY, "Origin, Accept-Encoding"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let date = date(&headers);
        let at = date.unwrap();
        assert_eq!(
            retention(&headers, date, at),
            (true, Some(at + 21298), false)
        );
        assert!(!retention(&headers, date, at + 21298).0);
        assert_eq!(strong_validator(&headers, date), Some(Some(MODIFIED)));
        let modified = http_date(MODIFIED).unwrap();
        assert_eq!(strong_validator(&headers, Some(modified + 59)), Some(None));
        assert_eq!(
            strong_validator(&headers, Some(modified + 60)),
            Some(Some(MODIFIED))
        );
        assert_eq!(strong_validator(&headers, None), Some(None));
        headers.insert(header::ETAG, HeaderValue::from_static("W/\"weak\""));
        assert_eq!(strong_validator(&headers, date), Some(None));
        headers.insert(header::ETAG, HeaderValue::from_static("\"strong\""));
        assert_eq!(strong_validator(&headers, date), Some(Some("\"strong\"")));

        headers.insert(header::VARY, HeaderValue::from_static("*"));
        assert!(!retention(&headers, date, at).0);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        headers.append(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        assert!(!retention(&headers, date, at).0);
    }

    #[test]
    fn retention_expires_and_disallows_revalidation_only_responses() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=60, must-revalidate"),
        );
        headers.insert(header::AGE, HeaderValue::from_static("35"));
        assert_eq!(retention(&headers, None, 100), (true, Some(125), true));
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, Must-Revalidate"),
        );
        assert_eq!(retention(&headers, None, 100), (false, None, true));
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=120, no-cache=\"field\""),
        );
        assert!(!retention(&headers, None, 100).0);
        headers.remove(header::CACHE_CONTROL);
        headers.insert(
            header::EXPIRES,
            HeaderValue::from_static("Thu, 01 Jan 1970 00:01:00 GMT"),
        );
        assert!(!retention(&headers, None, 100).0);
    }
}

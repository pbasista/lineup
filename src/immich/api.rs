use crate::network::allowed_ip;
use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use bytes::{Bytes, BytesMut};
use reqwest::dns::{Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, HeaderValue, RANGE};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use url::{Host, Url};

const MIB: usize = 1024 * 1024;
const MAX_ALBUMS: usize = 10_000;
const MAX_ASSETS: usize = 20_000;
const PAGE_SIZE: usize = 250;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub(crate) struct Client {
    http: reqwest::Client,
    base: Arc<Url>,
    key: HeaderValue,
    version: Arc<OnceCell<Version>>,
}

impl Client {
    pub(crate) fn connect(url: &str, key: &str) -> Result<Self> {
        let base = api_base(url)?;
        ensure!(
            !key.is_empty() && key.len() <= 512 && key.bytes().all(|b| b.is_ascii_graphic()),
            "Invalid Immich API key"
        );
        let mut key = HeaderValue::from_str(key).context("Invalid Immich API key")?;
        key.set_sensitive(true);
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .dns_resolver(Arc::new(ImmichDns {
                tls: base.scheme() == "https",
            }))
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(12))
            .pool_max_idle_per_host(2)
            .build()
            .map_err(|_| anyhow::anyhow!("Could not initialize Immich HTTP client"))?;
        Ok(Self {
            http,
            base: Arc::new(base),
            key,
            version: Arc::new(OnceCell::new()),
        })
    }

    pub(crate) async fn version(&self) -> Result<String> {
        let Version {
            major,
            minor,
            patch,
        } = *self.server_version().await?;
        Ok(format!("{major}.{minor}.{patch}"))
    }

    async fn server_version(&self) -> Result<&Version> {
        self.version
            .get_or_try_init(|| async {
                // The version endpoint is public. Do not send the key there.
                let version: Version = self
                    .json(
                        self.request(Method::GET, &["server", "version"], false),
                        4096,
                    )
                    .await?;
                ensure!(
                    matches!(version.major, 2..=4),
                    "Only Immich v2 through v4 are supported"
                );
                Ok(version)
            })
            .await
    }

    pub(crate) async fn albums(&self) -> Result<Vec<Value>> {
        let list = || self.request(Method::GET, &["albums"], true);
        let (owned, shared) = if self.server_version().await?.major == 2 {
            // v2's default list is owned albums, and shared=true includes both directions.
            tokio::try_join!(
                self.json::<Vec<Album>>(list(), 8 * MIB),
                self.json::<Vec<Album>>(list().query(&[("shared", true)]), 8 * MIB),
            )?
        } else {
            (self.json::<Vec<Album>>(list(), 8 * MIB).await?, Vec::new())
        };
        ensure!(
            owned.len() <= MAX_ALBUMS && shared.len() <= MAX_ALBUMS,
            "Too many Immich albums"
        );
        let mut ids = HashSet::new();
        let mut albums = Vec::new();
        for mut album in owned.into_iter().chain(shared) {
            let id = uuid_key(&mut album.id)?;
            if !ids.insert(id) {
                continue;
            }
            ensure!(albums.len() < MAX_ALBUMS, "Too many Immich albums");
            album.cover = album.cover.filter(|id| valid_id(id));
            if let Some(cover) = &mut album.cover {
                cover.make_ascii_lowercase();
            }
            albums.push(json!({"id": album.id, "name": album.name, "count": album.count, "cover": album.cover}));
        }
        Ok(albums)
    }

    pub(crate) async fn assets(&self, album: &str) -> Result<Vec<Value>> {
        ensure!(valid_id(album), "Invalid Immich album ID");
        let album = album.to_ascii_lowercase();
        let version = self.server_version().await?;
        if version.major == 2 {
            let details: AlbumDetails = self
                .json(
                    self.request(Method::GET, &["albums", &album], true)
                        .query(&[("withoutAssets", false)]),
                    24 * MIB,
                )
                .await?;
            ensure!(
                details.id.eq_ignore_ascii_case(&album),
                "Immich returned the wrong album"
            );
            ensure!(
                details.assets.len() <= MAX_ASSETS,
                "Immich album is too large"
            );
            let mut assets = Vec::new();
            append_assets(&album, details.assets, &mut HashSet::new(), &mut assets)?;
            return Ok(assets);
        }

        // Since v3 album detail no longer contains assets. Immich's search endpoint checks
        // album.read and constrains the database query to this album, including shared assets.
        tokio::time::timeout(
            Duration::from_secs(90),
            self.search_album(&album, (version.major, version.minor) >= (3, 2)),
        )
        .await
        .map_err(|_| ApiError::Transport)
        .context("Immich album search took too long")?
    }

    async fn search_album(&self, album: &str, cursor_search: bool) -> Result<Vec<Value>> {
        let mut assets = Vec::new();
        let mut ids = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor = None::<String>;
        for page in 1..=MAX_ASSETS.div_ceil(PAGE_SIZE) {
            let mut query = if cursor_search {
                json!({"filter": {"albumIds": {"any": [album]}}, "size": PAGE_SIZE})
            } else {
                json!({"albumIds": [album], "size": PAGE_SIZE, "page": page})
            };
            query["withStacked"] = Value::Bool(true);
            query["withExif"] = Value::Bool(false);
            if let Some(cursor) = &cursor {
                query["cursor"] = json!(cursor);
            }
            let result: SearchResponse = self
                .json(
                    self.request(Method::POST, &["search", "metadata"], true)
                        .json(&query),
                    2 * MIB,
                )
                .await?;
            let SearchAssets {
                items,
                next_page,
                next_cursor,
            } = result.assets;
            ensure!(
                items.len() <= PAGE_SIZE,
                "Immich returned too many assets in one page"
            );
            let more = next_page.is_some() || next_cursor.is_some();
            ensure!(!more || !items.is_empty(), "Invalid Immich pagination");
            append_assets(album, items, &mut ids, &mut assets)?;
            if !more {
                return Ok(assets);
            }
            if cursor_search {
                ensure!(next_page.is_none(), "Invalid Immich cursor pagination");
                let next = next_cursor.context("Missing Immich search cursor")?;
                ensure!(
                    !next.is_empty() && next.len() <= 2048 && cursors.insert(next.clone()),
                    "Invalid or repeated Immich search cursor"
                );
                cursor = Some(next);
            } else {
                ensure!(
                    next_cursor.is_none()
                        && next_page
                            .as_deref()
                            .and_then(|next| next.parse::<usize>().ok())
                            == Some(page + 1),
                    "Invalid Immich page number"
                );
            }
        }
        bail!("Immich album is too large")
    }

    pub(crate) async fn image(
        &self,
        id: &str,
        preview: bool,
        edited: bool,
    ) -> Result<(Bytes, bool)> {
        ensure!(valid_id(id), "Invalid Immich asset ID");
        let size = if preview { "preview" } else { "thumbnail" };
        let mut request = self
            .request(Method::GET, &["assets", id, "thumbnail"], true)
            .header(ACCEPT, "image/jpeg, image/webp")
            .query(&[("size", size)])
            .timeout(REQUEST_TIMEOUT);
        if edited {
            request = request.query(&[("edited", true)]);
        }
        let response = success(send(request).await?)?;
        let cacheable = !response
            .headers()
            .get_all(CACHE_CONTROL)
            .iter()
            .any(|value| {
                value.to_str().is_ok_and(|value| {
                    value.split(',').any(|directive| {
                        let name = directive
                            .split_once('=')
                            .map_or(directive, |(name, _)| name);
                        name.trim().eq_ignore_ascii_case("no-store")
                    })
                })
            });
        let bytes = read_bounded(response, if preview { 16 * MIB } else { 4 * MIB }).await?;
        ensure!(
            super::image_type(&bytes).is_some(),
            "Immich did not return a JPEG or WebP image"
        );
        Ok((bytes, cacheable))
    }

    // Callers must verify the asset's allowed album membership before requesting media.
    // The range proxy validates status, representation and length while streaming the response.
    pub(crate) async fn video(&self, id: &str, range: Option<&str>) -> Result<Response> {
        ensure!(valid_id(id), "Invalid Immich asset ID");
        let mut request = self.request(Method::GET, &["assets", id, "video", "playback"], true);
        if let Some(range) = range {
            request = request.header(
                RANGE,
                HeaderValue::from_str(range).context("Invalid video range")?,
            );
        }
        let response = send(request).await?;
        if response.status().is_redirection() {
            return Err(ApiError::Http(response.status()).into());
        }
        Ok(response)
    }

    fn request(&self, method: Method, path: &[&str], authenticated: bool) -> RequestBuilder {
        let mut url = (*self.base).clone();
        url.path_segments_mut()
            .expect("HTTP URL")
            .pop_if_empty()
            .extend(path);
        let mut request = self
            .http
            .request(method, url)
            .header(ACCEPT_ENCODING, "identity");
        if authenticated {
            request = request.header("x-api-key", self.key.clone());
        }
        request
    }

    async fn json<T: DeserializeOwned>(&self, request: RequestBuilder, limit: usize) -> Result<T> {
        let response = success(
            send(
                request
                    .header(ACCEPT, "application/json")
                    .timeout(REQUEST_TIMEOUT),
            )
            .await?,
        )?;
        let body = read_bounded(response, limit).await?;
        // Upstream JSON errors may include response data, so do not pass them to callers.
        serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid Immich JSON response"))
    }
}

fn api_base(raw: &str) -> Result<Url> {
    let (_, authority_and_path) = raw
        .split_once("://")
        .context("Enter an HTTP or HTTPS Immich URL")?;
    let (authority, path) = authority_and_path
        .split_once('/')
        .unwrap_or((authority_and_path, ""));
    ensure!(
        !authority.is_empty()
            && !authority.contains('@')
            && !raw.contains(['?', '#', '\\'])
            && !raw
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
            && matches!(path, "" | "api" | "api/"),
        "Use the Immich origin or its /api address, without credentials, query, or fragment"
    );
    let mut url = Url::parse(raw).map_err(|_| anyhow::anyhow!("Invalid Immich URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.port() != Some(0),
        "Invalid Immich HTTP or HTTPS URL"
    );
    let tls = url.scheme() == "https";
    let ip = match url.host().context("Immich URL needs a host")? {
        Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            ensure!(
                name != "localhost" && !name.ends_with(".localhost"),
                "Immich address is not allowed"
            );
            None
        }
    };
    if let Some(ip) = ip {
        ensure!(
            allowed_ip(ip, tls) || (cfg!(test) && ip.is_loopback()),
            "Immich address is not allowed; use a private LAN address or HTTPS"
        );
    }
    url.set_path("/api/");
    Ok(url)
}

struct ImmichDns {
    tls: bool,
}

impl Resolve for ImmichDns {
    fn resolve(&self, name: Name) -> Resolving {
        let tls = self.tls;
        Box::pin(async move {
            // Apply this to the actual addresses available to the connector, not to a
            // preliminary lookup that could disagree with the connection's lookup.
            let addrs: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addrs.iter().any(|addr| !allowed_ip(addr.ip(), tls)) {
                return Err(Box::new(ApiError::Address) as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[derive(Debug)]
enum ApiError {
    Http(StatusCode),
    Transport,
    Address,
    Request,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(status) => write!(f, "Immich returned HTTP {}", status.as_u16()),
            Self::Transport => f.write_str("Immich server is unavailable"),
            Self::Address => f.write_str("Immich hostname resolves to a disallowed address; use a private LAN address or HTTPS"),
            Self::Request => f.write_str("Immich request failed"),
        }
    }
}

impl std::error::Error for ApiError {}

pub(crate) fn status(error: &anyhow::Error) -> Option<StatusCode> {
    match error.downcast_ref::<ApiError>()? {
        ApiError::Http(status) => Some(*status),
        _ => None,
    }
}

pub(crate) fn offline(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<ApiError>(), Some(ApiError::Transport))
        || status(error).is_some_and(|status| status.is_server_error())
}

fn request_error(error: reqwest::Error) -> ApiError {
    let mut cause = std::error::Error::source(&error);
    while let Some(error) = cause {
        if let Some(ApiError::Address) = error.downcast_ref::<ApiError>() {
            return ApiError::Address;
        }
        cause = error.source();
    }
    if error.is_connect()
        || error.is_timeout()
        || error.is_body()
        || error.is_decode()
        || error.is_request()
    {
        ApiError::Transport
    } else {
        ApiError::Request
    }
}

async fn send(request: RequestBuilder) -> Result<Response> {
    Ok(request.send().await.map_err(request_error)?)
}

fn success(response: Response) -> Result<Response> {
    if response.status() == StatusCode::OK {
        Ok(response)
    } else {
        Err(ApiError::Http(response.status()).into())
    }
}

async fn read_bounded(mut response: Response, limit: usize) -> Result<Bytes> {
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= limit as u64),
        "Immich response is too large"
    );
    let Some(first) = response.chunk().await.map_err(request_error)? else {
        return Ok(Bytes::new());
    };
    ensure!(first.len() <= limit, "Immich response is too large");
    let Some(second) = response.chunk().await.map_err(request_error)? else {
        return Ok(first);
    };
    ensure!(
        second.len() <= limit - first.len(),
        "Immich response is too large"
    );
    let mut bytes = BytesMut::with_capacity(first.len() + second.len());
    bytes.extend_from_slice(&first);
    bytes.extend_from_slice(&second);
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "Immich response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes.freeze())
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn uuid_key(id: &mut str) -> Result<[u8; 36]> {
    ensure!(valid_id(id), "Immich returned an invalid object ID");
    id.make_ascii_lowercase();
    Ok(id.as_bytes().try_into().expect("UUID length was checked"))
}

// Immich returns ISO capture dates, occasionally without a time or timezone.
pub(super) fn capture_time(date: &str) -> Option<(i64, u32)> {
    let b = date.as_bytes();
    let number = |start: usize, end: usize| {
        b.get(start..end)?.iter().try_fold(0i64, |n, &d: &u8| {
            d.is_ascii_digit().then(|| n * 10 + i64::from(d - b'0'))
        })
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') || !(1..=12).contains(&month) {
        return None;
    }
    let month = (month - 1) as usize;
    if !(1..=months[month]).contains(&day) {
        return None;
    }
    let prior = year - 1;
    let days = 365 * prior + prior.div_euclid(4) - prior.div_euclid(100)
        + prior.div_euclid(400)
        + months[..month].iter().sum::<i64>()
        + day;
    if b.len() == 10 {
        return Some((days * 86_400, 0));
    }
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !matches!(b.get(10), Some(b'T' | b't' | b' '))
        || b.get(13) != Some(&b':')
        || b.get(16) != Some(&b':')
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut end = 19;
    let mut nanos = 0;
    if b.get(end) == Some(&b'.') {
        end += 1;
        let digits = b[end..].iter().take_while(|d| d.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let precision = digits.min(9);
        nanos = number(end, end + precision)? as u32 * 10u32.pow(9 - precision as u32);
        end += digits;
    }
    let offset = match &b[end..] {
        [] | [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (h, m) = (number(end + 1, end + 3)?, number(end + 4, end + 6)?);
            if h > 23 || m > 59 {
                return None;
            }
            (h * 60 + m) * if *sign == b'+' { 60 } else { -60 }
        }
        _ => return None,
    };
    Some((
        days * 86_400 + hour * 3600 + minute * 60 + second - offset,
        nanos,
    ))
}

#[derive(Deserialize)]
struct Version {
    major: u32,
    minor: u32,
    patch: u32,
}

#[derive(Deserialize)]
struct Album {
    id: String,
    #[serde(rename = "albumName")]
    name: String,
    #[serde(rename = "assetCount")]
    count: u64,
    #[serde(rename = "albumThumbnailAssetId")]
    cover: Option<String>,
}

#[derive(Deserialize)]
struct AlbumDetails {
    id: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct SearchResponse {
    assets: SearchAssets,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchAssets {
    items: Vec<Asset>,
    next_page: Option<String>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asset {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    original_file_name: Option<String>,
    file_created_at: Option<String>,
    local_date_time: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    file_modified_at: Option<String>,
    checksum: Option<String>,
    thumbhash: Option<String>,
    duration: Option<AssetDuration>,
    #[serde(default)]
    is_edited: bool,
    #[serde(default)]
    is_trashed: bool,
    visibility: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AssetDuration {
    Milliseconds(u64),
    Clock(String),
}

impl AssetDuration {
    fn seconds(&self) -> Option<f64> {
        match self {
            Self::Milliseconds(ms) => Some(*ms as f64 / 1000.0),
            Self::Clock(s) => {
                let (hours, rest) = s.split_once(':')?;
                let (minutes, seconds) = rest.split_once(':')?;
                let (hours, minutes, seconds) = (
                    hours.parse::<u32>().ok()?,
                    minutes.parse::<u8>().ok()?,
                    seconds.parse::<f64>().ok()?,
                );
                (minutes < 60 && (0.0..60.0).contains(&seconds))
                    .then_some(f64::from(hours) * 3600.0 + f64::from(minutes) * 60.0 + seconds)
            }
        }
    }
}

fn append_assets(
    album: &str,
    items: Vec<Asset>,
    ids: &mut HashSet<[u8; 36]>,
    assets: &mut Vec<Value>,
) -> Result<()> {
    for mut item in items {
        let (kind, fallback) = if item.kind == "IMAGE" {
            ("image", "Photo")
        } else if item.kind == "VIDEO" {
            ("video", "Video")
        } else {
            continue;
        };
        if item.is_trashed
            || item.visibility.as_deref() == Some("locked")
            || !ids.insert(uuid_key(&mut item.id)?)
        {
            continue;
        }
        let title = item
            .original_file_name
            .as_deref()
            .and_then(|name| name.rsplit(['/', '\\']).next())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(fallback);
        let date = [item.file_created_at, item.local_date_time, item.created_at]
            .into_iter()
            .flatten()
            .find(|date| capture_time(date).is_some())
            .unwrap_or_default();
        let duration = item
            .duration
            .as_ref()
            .and_then(AssetDuration::seconds)
            .unwrap_or_default();
        let mut revision = item.updated_at.unwrap_or_default();
        for part in [item.file_modified_at, item.checksum, item.thumbhash]
            .into_iter()
            .flatten()
        {
            if !part.is_empty() {
                if !revision.is_empty() {
                    revision.push('|');
                }
                revision.push_str(&part);
            }
        }
        if item.is_edited {
            revision.push_str("|edited");
        }
        assets.push(json!({
            "id": item.id, "album": album, "type": kind, "title": title, "date": date,
            "duration": duration, "revision": revision, "edited": item.is_edited,
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::response::{IntoResponse, Response as AxumResponse};
    use axum::{Json, Router};
    use futures_util::stream;
    use reqwest::header::{CONTENT_RANGE, LOCATION};

    const KEY: &str = "test-only-key";
    const ALBUM: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const ASSET: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const SECOND: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";

    async fn local_client(router: Router) -> Client {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Client::connect(&format!("http://{address}/api/"), KEY).unwrap()
    }

    fn call_version(request: &Request, major: u32, minor: u32) -> AxumResponse {
        assert!(!request.headers().contains_key("x-api-key"));
        Json(json!({"major": major, "minor": minor, "patch": 5})).into_response()
    }

    #[test]
    fn restricts_http_and_disallows_local_metadata_addresses_even_over_tls() {
        for raw in [
            "https://@immich.example",
            "https://user:password@immich.example",
            "https://immich.example?key=private",
            "https://immich.example/#fragment",
            "https://immich.example/custom",
            "https://immich.example/api/../",
            "https:///immich.example",
            "https://localhost.",
            "http://8.8.8.8",
            "https://169.254.169.254",
            "https://[fd00:ec2::254]",
            "https://[fd20:ce::254]",
        ] {
            assert!(api_base(raw).is_err(), "{raw}");
        }
        for raw in [
            "127.0.0.1",
            "::ffff:127.0.0.1",
            "::1",
            "fe80::a",
            "168.63.129.16",
            "100.100.100.200",
        ] {
            assert!(!allowed_ip(raw.parse().unwrap(), true), "{raw}");
        }
        assert_eq!(
            api_base("http://192.168.11.3:2283/api").unwrap().as_str(),
            "http://192.168.11.3:2283/api/"
        );
        assert!(allowed_ip("fdab::1".parse().unwrap(), false));
        assert!(allowed_ip("8.8.8.8".parse().unwrap(), true));
    }

    #[tokio::test]
    async fn v2_lists_owned_and_shared_and_rejects_mismatched_album_detail() {
        let client = local_client(Router::new().fallback(|request: Request| async move {
            let path = request.uri().path();
            if path == "/api/server/version" {
                return call_version(&request, 2, 0);
            }
            assert_eq!(request.headers()["x-api-key"], KEY);
            if path == "/api/albums" {
                let owned = json!({"id": ALBUM.to_ascii_uppercase(), "albumName": "Owned",
                    "assetCount": 1, "albumThumbnailAssetId": ASSET.to_ascii_uppercase()});
                return match request.uri().query() {
                    None => Json(json!([owned])),
                    Some("shared=true") => Json(json!([owned,
                        {"id": OTHER, "albumName": "Shared with me", "assetCount": 0, "albumThumbnailAssetId": null}
                    ])),
                    other => panic!("unexpected album query {other:?}"),
                }.into_response();
            }
            let (_, id) = path.rsplit_once('/').unwrap();
            assert!(matches!(id, ALBUM | OTHER));
            assert_eq!(request.uri().query(), Some("withoutAssets=false"));
            Json(json!({"id": ALBUM, "assets": [{
                "id": ASSET, "type": "VIDEO", "duration": "1:02:03.125",
                "originalFileName": "/private/source/clip.mov", "fileModifiedAt": "2026-03-01T10:00:00Z",
                "exifInfo": {"latitude": 51.5, "longitude": -0.12}, "deviceId": "private"
            }]})).into_response()
        })).await;
        assert_eq!(client.version().await.unwrap(), "2.0.5");
        assert_eq!(
            client.albums().await.unwrap(),
            vec![
                json!({"id": ALBUM, "name": "Owned", "count": 1, "cover": ASSET}),
                json!({"id": OTHER, "name": "Shared with me", "count": 0, "cover": null}),
            ]
        );
        assert_eq!(
            client.assets(ALBUM).await.unwrap(),
            vec![json!({
                "id": ASSET, "album": ALBUM, "type": "video", "duration": 3723.125, "title": "clip.mov",
                "revision": "2026-03-01T10:00:00Z", "date": "", "edited": false
            })]
        );
        assert!(client.assets(OTHER).await.is_err());
    }

    #[tokio::test]
    async fn preserves_album_filter_across_offset_and_cursor_search_pages() {
        for (major, minor, uses_cursor) in [(3, 1, false), (3, 2, true), (4, 0, true)] {
            let client = local_client(Router::new().fallback(move |request: Request| async move {
                if request.uri().path() == "/api/server/version" {
                    return call_version(&request, major, minor);
                }
                assert_eq!(request.uri().path(), "/api/search/metadata");
                assert_eq!(*request.method(), Method::POST);
                assert_eq!(request.headers()["x-api-key"], KEY);
                let body = to_bytes(request.into_body(), 4096).await.unwrap();
                let query: Value = serde_json::from_slice(&body).unwrap();
                // Tokens are opaque data, never a URL or an alternate album filter.
                let cursor = "https://elsewhere.invalid/next";
                let first = if !uses_cursor {
                    assert_eq!(query["albumIds"], json!([ALBUM]));
                    assert!(query.get("cursor").is_none());
                    assert!(query.get("filter").is_none());
                    query["page"] == 1
                } else {
                    assert_eq!(query["filter"], json!({"albumIds": {"any": [ALBUM]}}));
                    assert!(query.get("albumIds").is_none());
                    assert!(query.get("page").is_none());
                    if query.get("cursor").is_some() {
                        assert_eq!(query["cursor"], cursor);
                    }
                    query.get("cursor").is_none()
                };
                assert_eq!(query["withExif"], false);
                Json(json!({"assets": {
                    "items": [if first { json!({"id": ASSET, "type": "VIDEO", "duration": 2750,
                        "isEdited": true, "updatedAt": "2026-03-01T10:00:00Z"}) } else {
                        json!({"id": SECOND, "type": "IMAGE", "fileCreatedAt": "2026-01-02T03:04:05Z"})
                    }],
                    "nextPage": (first && !uses_cursor).then_some("2"),
                    "nextCursor": (first && uses_cursor).then_some(cursor)
                }})).into_response()
            })).await;
            let assets = client.assets(ALBUM).await.unwrap();
            assert_eq!(
                assets[0],
                json!({
                    "id": ASSET, "album": ALBUM, "type": "video", "duration": 2.75, "title": "Video",
                    "revision": "2026-03-01T10:00:00Z|edited", "date": "", "edited": true
                })
            );
            assert_eq!(assets[1]["id"], SECOND);
            assert_eq!(assets[1]["date"], "2026-01-02T03:04:05Z");
        }
    }

    #[tokio::test]
    async fn repeated_search_cursor_is_rejected_without_returning_partial_album() {
        let client = local_client(Router::new().fallback(|request: Request| async move {
            if request.uri().path() == "/api/server/version" {
                return call_version(&request, 3, 4);
            }
            Json(json!({"assets": {"items": [{"id": ASSET, "type": "IMAGE"}], "nextCursor": "repeated"}})).into_response()
        })).await;
        let error = client.assets(ALBUM).await.unwrap_err();
        assert!(error.to_string().contains("repeated"));
        assert!(!offline(&error));
    }

    #[tokio::test]
    async fn image_cache_policy_video_ranges_and_redirects_are_safe() {
        let client = local_client(Router::new().fallback(|request: Request| async move {
            let (_, endpoint) = request.uri().path().rsplit_once('/').unwrap();
            assert_eq!(request.headers()["x-api-key"], KEY);
            assert_eq!(request.headers()[ACCEPT_ENCODING], "identity");
            match endpoint {
                "thumbnail" => match request.uri().query() {
                    Some("size=preview&edited=true") => {
                        let mut response = Bytes::from_static(b"\xff\xd8\xfftest").into_response();
                        response
                            .headers_mut()
                            .append(CACHE_CONTROL, HeaderValue::from_static("private"));
                        response.headers_mut().append(
                            CACHE_CONTROL,
                            HeaderValue::from_static("max-age=123, NO-STORE"),
                        );
                        response
                    }
                    Some("size=thumbnail") => {
                        (StatusCode::FOUND, [(LOCATION, "/api/followed")]).into_response()
                    }
                    other => panic!("unexpected media query {other:?}"),
                },
                "playback" if request.headers()[RANGE] == "bytes=0-4" => (
                    StatusCode::PARTIAL_CONTENT,
                    [(CONTENT_RANGE, "bytes 0-4/5")],
                    "video",
                )
                    .into_response(),
                "playback" => (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(CONTENT_RANGE, "bytes */5")],
                )
                    .into_response(),
                "followed" => Bytes::from_static(b"\xff\xd8\xfftest").into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }))
        .await;
        let (image, cacheable) = client.image(ASSET, true, true).await.unwrap();
        assert_eq!(image.as_ref(), b"\xff\xd8\xfftest");
        assert!(!cacheable);
        let redirect = client.image(ASSET, false, false).await.unwrap_err();
        assert_eq!(status(&redirect), Some(StatusCode::FOUND));
        assert!(!offline(&redirect));
        let video = client.video(ASSET, Some("bytes=0-4")).await.unwrap();
        assert_eq!(video.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(video.headers()[CONTENT_RANGE], "bytes 0-4/5");
        let invalid = client.video(ASSET, Some("bytes=5-6")).await.unwrap();
        assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(invalid.headers()[CONTENT_RANGE], "bytes */5");
    }

    #[tokio::test]
    async fn unknown_length_responses_are_bounded_and_denial_is_not_offline() {
        let client = local_client(Router::new().fallback(|request: Request| async move {
            match request.uri().path() {
                "/api/denial" => {
                    (StatusCode::UNAUTHORIZED, "upstream private error detail").into_response()
                }
                "/api/outage" => StatusCode::BAD_GATEWAY.into_response(),
                _ => Body::from_stream(stream::iter([
                    Ok::<_, std::io::Error>(Bytes::from_static(b"abcd")),
                    Ok(Bytes::from_static(b"efgh")),
                ]))
                .into_response(),
            }
        }))
        .await;
        let response = send(client.request(Method::GET, &["chunked"], true))
            .await
            .unwrap();
        assert_eq!(response.content_length(), None);
        let size_error = read_bounded(response, 7).await.unwrap_err();
        assert!(size_error.to_string().contains("too large"));
        assert!(!offline(&size_error));
        let denial = client
            .json::<Value>(client.request(Method::GET, &["denial"], true), 4096)
            .await
            .unwrap_err()
            .context("album request failed");
        assert_eq!(status(&denial), Some(StatusCode::UNAUTHORIZED));
        assert!(!offline(&denial));
        assert!(!format!("{denial:#}").contains("private error detail"));
        let outage = client
            .json::<Value>(client.request(Method::GET, &["outage"], true), 4096)
            .await
            .unwrap_err();
        assert!(offline(&outage));
    }
}

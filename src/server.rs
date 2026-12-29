use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use include_dir::{Dir, include_dir};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use tokio::sync::{OnceCell, Semaphore, mpsc, oneshot, watch};

use crate::{
    controller::Request as PlaybackRequest,
    library::{LIMIT, MAX_SLEEP_SECONDS},
    snapshot::Snapshot,
    source::{PlaylistMetadata, PreviewMetadata},
};

mod activity;
mod catalog;
mod download;
mod enigma;
mod kodi;
mod photos;
mod playable;
mod ratings;

pub(crate) use activity::Activity;
use activity::{Action, Actor};

pub(crate) static WEB: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/web");
const BODY_LIMIT: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const EVENT_HEARTBEAT: Duration = Duration::from_secs(15);
const EVENT_CLIENT_LIMIT: usize = 32;
const PREVIEW_CACHE_LIMIT: usize = 128;
const PREVIEW_WAIT: Duration = Duration::from_millis(2500);
static PREVIEW_SLOTS: Semaphore = Semaphore::const_new(4);
static PREVIEWS: PreviewCache<PreviewMetadata> = PreviewCache {
    entries: Mutex::new(VecDeque::new()),
};
static PLAYLIST_PREVIEWS: PreviewCache<PlaylistMetadata> = PreviewCache {
    entries: Mutex::new(VecDeque::new()),
};

type Commands = mpsc::Sender<crate::controller::Command>;
type Snapshots = watch::Receiver<Arc<Snapshot>>;
type HttpResult<T> = Result<T, ApiError>;

#[derive(Clone)]
pub(crate) struct AllowedHosts {
    address: SocketAddr,
    dns: Option<Arc<str>>,
    device_names: Arc<[String]>,
}

fn valid_dns_name(name: &str) -> bool {
    name.len() <= 253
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

fn dns_name(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

// Only trust names configured on the device. Resolving an arbitrary Host
// header to our own address would also accept attacker-controlled DNS names.
fn device_names(ip: IpAddr, hostname: &str, hosts: &str) -> Arc<[String]> {
    let hostname = dns_name(hostname.trim());
    let short = hostname.split('.').next().unwrap();
    if !valid_dns_name(hostname) || short.eq_ignore_ascii_case("localhost") {
        return Arc::default();
    }
    let mut names = vec![short.to_owned(), format!("{short}.local")];
    let mut add = |name: &str| {
        if valid_dns_name(name) && !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            names.push(name.to_owned());
        }
    };
    add(hostname);
    for line in hosts.lines() {
        let mut fields = line.split('#').next().unwrap().split_ascii_whitespace();
        let Some(addr) = fields.next().and_then(|s| s.parse::<IpAddr>().ok()) else {
            continue;
        };
        // Debian-style hosts files often put the machine FQDN on 127.0.1.1.
        if addr == ip || addr.is_loopback() {
            for name in fields.map(dns_name) {
                if name.split('.').next().unwrap().eq_ignore_ascii_case(short) {
                    add(name);
                }
            }
        }
    }
    names.into()
}

impl AllowedHosts {
    pub(crate) fn new(address: SocketAddr, dns: Option<&str>) -> anyhow::Result<Self> {
        let dns = dns.map(dns_name);
        if let Some(name) = dns {
            anyhow::ensure!(valid_dns_name(name), "Invalid local DNS name in --host");
        }
        let device_names = if address.ip().is_loopback() {
            Arc::default()
        } else {
            device_names(
                address.ip(),
                &std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default(),
                &std::fs::read_to_string("/etc/hosts").unwrap_or_default(),
            )
        };
        Ok(Self {
            address,
            dns: dns.map(|name| name.to_ascii_lowercase().into()),
            device_names,
        })
    }

    pub(crate) fn with_port(&self, port: u16) -> Self {
        let mut hosts = self.clone();
        hosts.address.set_port(port);
        hosts
    }

    pub(crate) fn base_url(&self) -> String {
        self.dns.as_ref().map_or_else(
            || format!("http://{}", self.address),
            |dns| format!("http://{dns}:{}", self.address.port()),
        )
    }

    fn includes(&self, authority: &Authority) -> bool {
        if port(authority) != self.address.port() {
            return false;
        }
        let host = authority.host();
        if let Ok(ip) = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
        {
            return ip == self.address.ip();
        }
        let host = dns_name(host);
        (self.address.ip().is_loopback() && host.eq_ignore_ascii_case("localhost"))
            || self
                .dns
                .as_ref()
                .is_some_and(|dns| host.eq_ignore_ascii_case(dns))
            || self
                .device_names
                .iter()
                .any(|name| host.eq_ignore_ascii_case(name))
    }
}

fn port(authority: &Authority) -> u16 {
    authority.port_u16().unwrap_or(80)
}

fn parse_authority(text: &str) -> Option<Authority> {
    let authority = Authority::from_str(text).ok()?;
    if text.contains('@') || authority.host().is_empty() {
        return None;
    }
    let host = authority.host();
    let suffix = text.strip_prefix(host)?;
    if !suffix.is_empty() && (authority.port_u16().is_none() || !suffix.starts_with(':')) {
        return None;
    }
    Some(authority)
}

fn same_authority(a: &Authority, b: &Authority) -> bool {
    port(a) == port(b) && a.host().eq_ignore_ascii_case(b.host())
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> HttpResult<Option<&str>> {
    let all = headers.get_all(name);
    let mut values = all.into_iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => value
            .to_str()
            .map(Some)
            .map_err(|_| ApiError::bad("Invalid HTTP header")),
        _ => Err(ApiError::bad("Duplicate HTTP header")),
    }
}

async fn boundary(
    State(hosts): State<AllowedHosts>,
    req: Request,
    next: Next,
) -> HttpResult<Response> {
    let header = single_header(req.headers(), header::HOST)?
        .map(|host| parse_authority(host).ok_or_else(|| ApiError::bad("Invalid Host")))
        .transpose()?;
    let authority = match (req.uri().authority(), header.as_ref()) {
        (Some(uri), Some(host)) if !same_authority(uri, host) => {
            return Err(ApiError::bad("Conflicting Host"));
        }
        (Some(uri), _) => parse_authority(uri.as_str()),
        (None, _) => header,
    }
    .filter(|host| hosts.includes(host))
    .ok_or_else(|| ApiError::new(StatusCode::MISDIRECTED_REQUEST, "Unrecognized Host"))?;
    if req
        .uri()
        .scheme_str()
        .is_some_and(|scheme| scheme != "http")
    {
        return Err(ApiError::bad("Invalid HTTP scheme"));
    }
    let origin = single_header(req.headers(), header::ORIGIN)?;
    let path = req.uri().path();
    let remote = path == "/jsonrpc"
        || (matches!(
            *req.method(),
            axum::http::Method::GET | axum::http::Method::HEAD
        ) && (path == "/grab"
            || path.starts_with("/image/")
            || enigma::allows_native_get(path)));
    // Native remotes do not send Origin. Their GET commands must never be
    // usable as cross-site subresources or navigations from another website.
    if remote
        && (single_header(req.headers(), HeaderName::from_static("sec-fetch-site"))?
            .is_some_and(|site| !matches!(site, "same-origin" | "none"))
            || (origin.is_none() && req.headers().contains_key(header::REFERER)))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Use a native remote or the same origin",
        ));
    }
    if let Some(origin) = origin {
        let same = origin
            .strip_prefix("http://")
            .and_then(parse_authority)
            .is_some_and(|origin| same_authority(&authority, &origin));
        if !same {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "Origin must match the controller address",
            ));
        }
    } else if !remote && req.method() == axum::http::Method::POST {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "A same-origin request is required",
        ));
    }
    Ok(next.run(req).await)
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        // Allow a matching Origin on form POSTs without sending cross-origin referrers.
        ("referrer-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("cache-control", "no-store"),
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob: data: https://i.ytimg.com https://i1.ytimg.com https://i2.ytimg.com https://i3.ytimg.com https://i4.ytimg.com; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    res
}

struct ApiError(StatusCode, String);

impl ApiError {
    fn new(code: StatusCode, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }
    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }
    fn busy() -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests; try again shortly",
        )
    }
    fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "The playback controller is unavailable",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

struct Budget {
    tokens: f64,
    updated: Instant,
}

impl Budget {
    const BURST: f64 = 24.0;

    fn take(&mut self, now: Instant) -> HttpResult<()> {
        self.tokens =
            (self.tokens + 12.0 * now.duration_since(self.updated).as_secs_f64()).min(Self::BURST);
        self.updated = now;
        if self.tokens < 1.0 {
            return Err(ApiError::busy());
        }
        self.tokens -= 1.0;
        Ok(())
    }
}

struct CachedPreview<T> {
    metadata: Option<T>,
    expires: Instant,
}

impl<T> CachedPreview<T> {
    fn fresh(&self) -> bool {
        self.expires > Instant::now()
    }
}

type PreviewCell<T> = Arc<OnceCell<CachedPreview<T>>>;

struct PreviewCache<T> {
    entries: Mutex<VecDeque<(Box<str>, PreviewCell<T>)>>,
}

impl<T> PreviewCache<T> {
    fn cell(&self, id: &str) -> Option<PreviewCell<T>> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(index) = entries.iter().position(|(key, _)| key.as_ref() == id) {
            let cell = &entries[index].1;
            if cell.get().is_none_or(CachedPreview::fresh) {
                return Some(cell.clone());
            }
            entries.remove(index);
        }
        if entries.len() == PREVIEW_CACHE_LIMIT {
            // Evict the oldest idle entry; never replace an in-flight lookup.
            let index = entries
                .iter()
                .position(|(_, cell)| Arc::strong_count(cell) == 1)?;
            entries.remove(index);
        }
        let cell = Arc::new(OnceCell::new());
        entries.push_back((id.into(), cell.clone()));
        Some(cell)
    }
}

fn unresolved_id(item: &Value) -> Option<&str> {
    let id = item["id"].as_str()?;
    (item["title"] == id && crate::library::youtube(item)).then_some(id)
}

fn apply_preview_metadata(item: &mut Value, metadata: &PreviewMetadata) {
    item["title"] = json!(metadata.title);
    item["channel"] = json!(metadata.channel);
    if let Some(thumbnail) = &metadata.thumbnail {
        item["thumbnail"] = json!(thumbnail);
    }
}

/// Fill a newly created library entry from a fresh preview cache hit, without any I/O.
pub(crate) fn apply_cached_preview_metadata(item: &mut Value) -> bool {
    let Some(id) = unresolved_id(item) else {
        return false;
    };
    let entries = PREVIEWS.entries.lock().unwrap();
    let metadata = entries
        .iter()
        .find(|(key, _)| key.as_ref() == id)
        .and_then(|(_, cell)| cell.get())
        .filter(|cached| cached.fresh())
        .and_then(|cached| cached.metadata.as_ref());
    if let Some(metadata) = metadata {
        apply_preview_metadata(item, metadata);
        return true;
    }
    false
}

async fn enrich_preview(id: &str, item: &mut Value) {
    if unresolved_id(item) != Some(id) || apply_cached_preview_metadata(item) {
        return;
    }
    let Some(cell) = PREVIEWS.cell(id) else {
        return;
    };
    let lookup = cell.get_or_try_init(|| async {
        let _slot = PREVIEW_SLOTS.try_acquire()?;
        let metadata = crate::source::preview_metadata(id).await;
        let ttl = Duration::from_secs(if metadata.is_some() { 3600 } else { 30 });
        Ok::<_, tokio::sync::TryAcquireError>(CachedPreview {
            metadata,
            expires: Instant::now() + ttl,
        })
    });
    if let Ok(Ok(cached)) = tokio::time::timeout(PREVIEW_WAIT, lookup).await
        && let Some(metadata) = &cached.metadata
    {
        apply_preview_metadata(item, metadata);
    }
}

async fn enrich_playlist_preview(id: &str, result: &mut serde_json::Map<String, Value>) {
    let Some(cell) = PLAYLIST_PREVIEWS.cell(id) else {
        return;
    };
    let lookup = cell.get_or_try_init(|| async {
        let _slot = PREVIEW_SLOTS.try_acquire()?;
        let metadata = crate::source::playlist_preview(id).await;
        let ttl = Duration::from_secs(if metadata.title.is_some() && metadata.author.is_some() {
            3600
        } else {
            30
        });
        Ok::<_, tokio::sync::TryAcquireError>(CachedPreview {
            metadata: Some(metadata),
            expires: Instant::now() + ttl,
        })
    });
    if let Ok(Ok(cached)) = tokio::time::timeout(PREVIEW_WAIT, lookup).await
        && let Some(metadata) = &cached.metadata
    {
        if let Some(title) = &metadata.title {
            result.insert("title".into(), json!(title));
        }
        if let Some(author) = &metadata.author {
            result.insert("author".into(), json!(author));
        }
        if let Some(count) = metadata.count {
            result.insert("count".into(), Value::from(count));
        }
    }
}

fn apply_cached_playlist_metadata(command: &mut Value) {
    if command["name"]
        .as_str()
        .is_some_and(|name| !name.trim().is_empty())
    {
        return;
    }
    // Validation has rewritten the link to the canonical playlist URL.
    let Some((_, id)) = command["url"]
        .as_str()
        .and_then(|url| url.split_once("?list="))
    else {
        return;
    };
    let entries = PLAYLIST_PREVIEWS.entries.lock().unwrap();
    let metadata = entries
        .iter()
        .find(|(key, _)| key.as_ref() == id)
        .and_then(|(_, cell)| cell.get())
        .filter(|cached| cached.fresh())
        .and_then(|cached| cached.metadata.as_ref());

    if let Some(metadata) = metadata
        && let Some(title) = &metadata.title
    {
        command["_playlist_title"] = json!(title);
        if let Some(author) = &metadata.author {
            command["_playlist_owner"] = json!(author);
        }
    }
}

struct SnapshotEvents {
    snapshot: Arc<Snapshot>,
    version: u64,
    changed: BTreeMap<String, u64>,
    // Last item change for each saved list, in current display order.
    item_versions: Vec<u64>,
    last_reset: u64,
    full: Option<FullSnapshot>,
    patch: Option<(u64, bool, Bytes)>,
}

struct FullSnapshot {
    frame: Bytes,
    payload: std::ops::Range<usize>,
}

impl FullSnapshot {
    fn json(&self) -> Bytes {
        self.frame.slice(self.payload.clone())
    }
}

impl SnapshotEvents {
    fn new(snapshot: Arc<Snapshot>) -> Self {
        Self {
            snapshot,
            version: 0,
            changed: BTreeMap::new(),
            item_versions: Vec::new(),
            last_reset: 0,
            full: None,
            patch: None,
        }
    }

    fn observe(&mut self, snapshot: Arc<Snapshot>) {
        if Arc::ptr_eq(&self.snapshot, &snapshot) {
            return;
        }

        let version = self.version + 1;
        if !snapshot.changes_from(&self.snapshot, |key| {
            if let Some(changed) = self.changed.get_mut(key) {
                *changed = version;
            } else {
                self.changed.insert(key.to_owned(), version);
            }
            self.version = version;
        }) {
            // A full replacement removes old fields without treating null as deletion.
            self.changed.clear();
            self.item_versions.clear();
            self.last_reset = version;
            self.version = version;
        } else if self.changed.get("playlists") == Some(&version) {
            // Carry versions by key through renames and reordering. The full
            // ordered directory in each delta also accounts for deletions.
            let previous: BTreeMap<_, _> = self
                .snapshot
                .saved_playlists()
                .enumerate()
                .map(|(i, list)| {
                    (
                        list.key.as_str(),
                        (
                            list.public(),
                            self.item_versions.get(i).copied().unwrap_or(0),
                        ),
                    )
                })
                .collect();
            self.item_versions = snapshot
                .saved_playlists()
                .map(|list| match previous.get(list.key.as_str()) {
                    Some((items, stamp)) if Arc::ptr_eq(items, list.public()) => *stamp,
                    _ => version,
                })
                .collect();
        }
        self.snapshot = snapshot;
        if self.version == version {
            self.full = None;
            self.patch = None;
        }
    }

    fn full(&mut self) -> &FullSnapshot {
        self.full.get_or_insert_with(|| {
            // HTTP and SSE share one encoded state; only the bytes around it differ.
            let mut payload = 0..0;
            let frame = snapshot_frame(None, self.version, |out| {
                let start = out.len();
                serde_json::to_writer(&mut *out, &*self.snapshot)?;
                payload = start..out.len();
                Ok(())
            });
            FullSnapshot { frame, payload }
        })
    }

    fn frame(&mut self, since: Option<u64>, incremental_lists: bool) -> Option<(u64, Bytes)> {
        let version = self.version;
        let frame = match since {
            Some(since) if since == version => return None,
            Some(since) if since >= self.last_reset => self.patch(since, incremental_lists),
            _ => self.full().frame.clone(),
        };
        Some((version, frame))
    }

    fn patch(&mut self, since: u64, incremental_lists: bool) -> Bytes {
        let changed = |key| {
            self.changed
                .get(key)
                .is_some_and(|version| *version > since)
        };
        let compact = incremental_lists && changed("playlists");
        if let Some((base, lists, frame)) = &self.patch
            && *base == since
            && *lists == compact
        {
            return frame.clone();
        }
        // Each stream only remembers the version it sent. This includes fields
        // changed on any observed version since then, even if its watch coalesced.
        let frame = snapshot_frame(Some(since), self.version, |out| {
            self.snapshot.write_patch(
                out,
                self.changed
                    .iter()
                    .filter(|&(_, version)| *version > since)
                    .map(|(key, _)| key.as_str()),
                compact.then_some(PlaylistDelta {
                    snapshot: &self.snapshot,
                    versions: &self.item_versions,
                    since,
                    includes_queue: changed("queue"),
                }),
            )
        });
        self.patch = Some((since, compact, frame.clone()));
        frame
    }
}

// Opt-in browser format. Missing items reuse this key's previous array; null
// references the queue included in this same patch, never an older queue.
struct PlaylistDelta<'a> {
    snapshot: &'a Snapshot,
    versions: &'a [u64],
    since: u64,
    includes_queue: bool,
}

impl Serialize for PlaylistDelta<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Entry<'a> {
            key: &'a str,
            name: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            items: Option<&'a Value>,
        }
        let lists = self.snapshot.saved_playlists().zip(self.versions);
        serializer.collect_seq(lists.map(|(list, version)| {
            let items = if *version <= self.since {
                None
            } else if self.includes_queue && Arc::ptr_eq(list.public(), self.snapshot.queue()) {
                Some(&Value::Null)
            } else {
                Some(list.public().as_ref())
            };
            Entry {
                key: &list.key,
                name: &list.name,
                items,
            }
        }))
    }
}

fn snapshot_frame(
    base: Option<u64>,
    version: u64,
    encode: impl FnOnce(&mut Vec<u8>) -> serde_json::Result<()>,
) -> Bytes {
    use std::io::Write as _;

    // Carry the patch base and destination separately from the snapshot fields
    // so old controllers can still consume full snapshots and patches.
    let mut frame = Vec::with_capacity(64);
    if let Some(base) = base {
        write!(frame, "event: patch\nid: {base}:{version}\ndata: ").unwrap();
    } else {
        write!(frame, "id: {version}\ndata: ").unwrap();
    }
    finish_sse_frame(frame, encode)
}

fn sse_frame(prefix: &[u8], encode: impl FnOnce(&mut Vec<u8>) -> serde_json::Result<()>) -> Bytes {
    finish_sse_frame(prefix.to_vec(), encode)
}

fn finish_sse_frame(
    mut frame: Vec<u8>,
    encode: impl FnOnce(&mut Vec<u8>) -> serde_json::Result<()>,
) -> Bytes {
    // Compact JSON escapes CR and LF in strings, so it fits one SSE data line.
    encode(&mut frame).expect("serializing a JSON value to memory cannot fail");
    frame.extend_from_slice(b"\n\n");
    frame.into()
}

#[derive(Serialize)]
struct Client {
    id: String,
    name: ClientName,
    address: IpAddr,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ClientName {
    browser: &'static str,
    platform: &'static str,
}

impl fmt::Display for ClientName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.platform.is_empty() {
            f.write_str(self.browser)
        } else {
            write!(f, "{} · {}", self.browser, self.platform)
        }
    }
}

impl Serialize for ClientName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

fn client_name(headers: &HeaderMap) -> ClientName {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    // Most browsers include tokens from other browsers for compatibility.
    let has_token = |tokens: &[&str]| tokens.iter().any(|&token| ua.contains(token));
    let browser = if has_token(&["Edg/", "EdgA/", "EdgiOS/", "Edge/"]) {
        "Edge"
    } else if has_token(&["OPR/", "OPT/", "Opera/"]) {
        "Opera"
    } else if ua.contains("SamsungBrowser/") {
        "Samsung Internet"
    } else if ua.contains("Firefox/") || ua.contains("FxiOS/") {
        "Firefox"
    } else if ua.contains("Chromium/") {
        "Chromium"
    } else if ua.contains("Chrome/") || ua.contains("CriOS/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        "Unknown browser"
    };
    let platform = if has_token(&["iPhone", "iPad", "iPod"]) {
        "iOS"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("CrOS") {
        "ChromeOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    ClientName { browser, platform }
}

fn claimed_client(headers: &HeaderMap) -> Option<u64> {
    let id = single_header(headers, HeaderName::from_static("x-lineup-client"))
        .ok()
        .flatten()?;
    // The presence stream emits canonical decimal IDs only.
    if !matches!(id.as_bytes().first(), Some(b'1'..=b'9')) {
        return None;
    }
    id.parse().ok()
}

struct Clients {
    next_id: u64,
    active: BTreeMap<u64, Arc<Client>>,
    updates: watch::Sender<Bytes>,
}

impl Default for Clients {
    fn default() -> Self {
        Self {
            next_id: 0,
            active: BTreeMap::new(),
            updates: watch::Sender::new(Bytes::new()),
        }
    }
}

impl Clients {
    fn publish(&self) {
        let frame = sse_frame(b"event: clients\ndata: ", |out| {
            serde_json::Serializer::new(out).collect_seq(self.active.values().map(Arc::as_ref))
        });
        self.updates.send_replace(frame);
    }

    fn actor(&self, claimed: Option<u64>, name: ClientName, address: IpAddr) -> Actor {
        let address = address.to_canonical();
        if let Some(client) = claimed.and_then(|id| self.active.get(&id))
            && client.address == address
            && client.name == name
        {
            return Actor::Web(client.clone());
        }
        Actor::Web(Arc::new(Client {
            id: format!("peer:{address}"),
            name,
            address,
        }))
    }
}

// Owned by the response body so cancellation removes the client even if the
// stream was never polled. The registry also enforces the event-stream limit.
struct ClientConnection {
    clients: Arc<Mutex<Clients>>,
    id: u64,
}

impl ClientConnection {
    fn join(
        clients: Arc<Mutex<Clients>>,
        address: IpAddr,
        headers: &HeaderMap,
    ) -> HttpResult<(Self, Bytes, watch::Receiver<Bytes>)> {
        let (id, identity, updates) = {
            let mut registry = clients.lock().unwrap();
            if registry.active.len() == EVENT_CLIENT_LIMIT {
                return Err(ApiError::busy());
            }
            registry.next_id += 1;
            let id = registry.next_id;
            let client = Client {
                id: id.to_string(),
                name: client_name(headers),
                address: address.to_canonical(),
            };
            let identity = sse_frame(b"event: self\ndata: ", |out| {
                serde_json::to_writer(out, &client.id)
            });
            registry.active.insert(id, Arc::new(client));
            registry.publish();
            (id, identity, registry.updates.subscribe())
        };
        Ok((Self { clients, id }, identity, updates))
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        let mut registry = self.clients.lock().unwrap();
        registry.active.remove(&self.id);
        registry.publish();
    }
}

struct CapturedFrame {
    at: Instant,
    view: Value,
    preview: bool,
    image: Bytes,
    converted: Option<(Grab, Bytes)>,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
enum GrabFormat {
    #[default]
    #[serde(rename = "jpg", alias = "jpeg")]
    Jpeg,
    #[serde(rename = "png")]
    Png,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(default)]
struct Grab {
    format: GrabFormat,
    #[serde(rename = "r")]
    width: u16,
    // LineUp captures the composed output, not raw tuner or OSD planes.
    mode: GrabMode,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
enum GrabMode {
    #[default]
    #[serde(rename = "all")]
    All,
}

impl Grab {
    fn content_type(self) -> &'static str {
        match self.format {
            GrabFormat::Jpeg => "image/jpeg",
            GrabFormat::Png => "image/png",
        }
    }

    fn convert(self, jpeg: Bytes) -> image::ImageResult<Bytes> {
        use image::{ImageFormat, ImageReader};
        use std::io::Cursor;
        let reader = || ImageReader::with_format(Cursor::new(jpeg.as_ref()), ImageFormat::Jpeg);
        let width = u32::from(self.width);
        let resize = width != 0 && width < reader().into_dimensions()?.0;
        if !resize && self.format == GrabFormat::Jpeg {
            return Ok(jpeg);
        }
        let mut frame = reader().decode()?;
        if resize {
            frame = frame.thumbnail(width, frame.height());
        }
        let mut output = Cursor::new(Vec::new());
        frame.write_to(
            &mut output,
            match self.format {
                GrabFormat::Jpeg => ImageFormat::Jpeg,
                GrabFormat::Png => ImageFormat::Png,
            },
        )?;
        Ok(Bytes::from(output.into_inner()))
    }
}

impl CapturedFrame {
    fn can_serve(&self, view: &Value, preview: bool) -> bool {
        (preview || !self.preview)
            && &self.view == view
            && self.at.elapsed() < Duration::from_secs(1)
    }

    async fn encode(&mut self, grab: Grab) -> HttpResult<Bytes> {
        if grab == Grab::default() {
            return Ok(self.image.clone());
        }
        if let Some((cached, bytes)) = &self.converted
            && *cached == grab
        {
            return Ok(bytes.clone());
        }
        let jpeg = self.image.clone();
        let bytes = tokio::task::spawn_blocking(move || grab.convert(jpeg))
            .await
            .map_err(|_| ApiError::unavailable())?
            .map_err(|_| ApiError::unavailable())?;
        self.converted = Some((grab, bytes.clone()));
        Ok(bytes)
    }
}

// Kodi's music browser stages a choice with Clear/Add before it sends Open.
// Keep this separate from the user's saved playlists and active queue.
#[derive(Clone, Debug)]
struct KodiMusicSelection {
    playlist: String,
    clip: Option<String>,
}

type WebState = Arc<WebServices>;

struct WebServices {
    kodi_music: Mutex<Option<KodiMusicSelection>>,
    commands: Commands,
    screen: mpsc::Sender<crate::player::ScreenRequest>,
    capture: tokio::sync::Mutex<Option<CapturedFrame>>,
    snapshots: Snapshots,
    snapshot_events: Arc<Mutex<SnapshotEvents>>,
    budget: Mutex<Budget>,
    requests: Semaphore,
    downloads: Arc<Semaphore>,
    download_cache: Arc<std::sync::OnceLock<crate::cache::Cache>>,
    photos: crate::immich::Photos,
    clients: Arc<Mutex<Clients>>,
    activity: Activity,
}

impl WebServices {
    fn snapshot(&self) -> Arc<Snapshot> {
        // Release the watch lock before validating, projecting or encoding JSON.
        self.snapshots.borrow().clone()
    }
}

#[derive(Default)]
pub(crate) struct KodiListeners {
    pub notifications: Option<(tokio::net::TcpListener, AllowedHosts)>,
    pub http: Option<(tokio::net::TcpListener, AllowedHosts)>,
}

pub(crate) fn router(
    hosts: AllowedHosts,
    commands: Commands,
    snapshots: Snapshots,
    screen: mpsc::Sender<crate::player::ScreenRequest>,
    activity: Activity,
    download_cache: Arc<std::sync::OnceLock<crate::cache::Cache>>,
    photos: crate::immich::Photos,
    kodi: KodiListeners,
) -> Router {
    photos.bind(commands.clone());
    let snapshot_events = Arc::new(Mutex::new(SnapshotEvents::new(snapshots.borrow().clone())));
    let web = Arc::new(WebServices {
        kodi_music: Mutex::default(),
        commands,
        screen,
        capture: tokio::sync::Mutex::default(),
        snapshots,
        snapshot_events,
        budget: Mutex::new(Budget {
            tokens: Budget::BURST,
            updated: Instant::now(),
        }),
        requests: Semaphore::new(16),
        downloads: Arc::new(Semaphore::new(2)),
        download_cache,
        photos,
        clients: Arc::default(),
        activity,
    });
    if let Some((listener, allowed)) = kodi.notifications {
        let ws = with_http_policy(kodi::ws_routes(), allowed, web.clone());
        let client = web.clone();
        tokio::spawn(async move {
            if let Err(error) = kodi::serve_tcp(listener, client, ws).await {
                eprintln!("Kodi notification listener: {error}");
            }
        });
    }
    if let Some((listener, allowed)) = kodi.http {
        let app = with_http_policy(kodi::routes(), allowed, web.clone());
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                eprintln!("Kodi HTTP listener: {error}");
            }
        });
    }
    let app = Router::new()
        .merge(kodi::routes())
        .merge(enigma::routes())
        .route("/api/state", get(state))
        .route("/api/screen", post(capture_screen))
        .route("/grab", get(grab_screen))
        .route(
            "/api/events",
            get(events).head(|| async { ([(header::CONTENT_TYPE, "text/event-stream")], ()) }),
        )
        .route("/api/command", post(command))
        .merge(photos::routes())
        .route("/api/export", get(export))
        .route(
            "/api/download",
            get(download::serve)
                .head(|| async { StatusCode::METHOD_NOT_ALLOWED })
                .post(download::serve_selected),
        )
        .fallback(asset);
    with_http_policy(app, hosts, web)
}

fn with_http_policy(routes: Router<WebState>, hosts: AllowedHosts, web: WebState) -> Router {
    routes
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(hosts, boundary))
        .layer(middleware::from_fn(security_headers))
        .with_state(web)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureScreen {
    #[serde(default)]
    preview: bool,
}

async fn capture_screen(State(web): State<WebState>, req: Request) -> HttpResult<Response> {
    let _permit = web.requests.try_acquire().map_err(|_| ApiError::busy())?;
    web.budget.lock().unwrap().take(Instant::now())?;
    // The browser may not choose a device, process, window, or output path.
    let Json(CaptureScreen { preview }) = tokio::time::timeout(
        Duration::from_secs(2),
        Json::<CaptureScreen>::from_request(req, &web),
    )
    .await
    .map_err(|_| ApiError::bad("Capture request timed out"))?
    .map_err(|_| ApiError::bad("Expected a JSON capture request"))?;
    screen_response(&web, Grab::default(), false, preview).await
}

async fn grab_screen(
    State(web): State<WebState>,
    Query(grab): Query<Grab>,
    method: axum::http::Method,
) -> HttpResult<Response> {
    remote_screen(&web, grab, method).await
}

async fn remote_screen(
    web: &WebState,
    grab: Grab,
    method: axum::http::Method,
) -> HttpResult<Response> {
    let _permit = web.requests.try_acquire().map_err(|_| ApiError::busy())?;
    web.budget.lock().unwrap().take(Instant::now())?;
    screen_response(web, grab, method == axum::http::Method::HEAD, false).await
}

fn screen_capture_failure(error: &anyhow::Error, preview: bool) -> Response {
    if preview && error.is::<crate::scanout::FrameChanged>() {
        return (
            [(header::RETRY_AFTER, "1")],
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "The TV display is changing. Try Refresh.",
            ),
        )
            .into_response();
    }
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Cannot capture the current LineUp display. Check the player output and try again.",
    )
    .into_response()
}

async fn screen_response(
    web: &WebState,
    grab: Grab,
    head: bool,
    preview: bool,
) -> HttpResult<Response> {
    let no_display = || ApiError::new(StatusCode::CONFLICT, "No active LineUp display");
    if web.snapshots.borrow()["device"]["display"] != true {
        return Err(no_display());
    }
    let headers = [(header::CONTENT_TYPE, grab.content_type())];
    // OpenWebif clients probe with HEAD. Don't interrupt playback for a probe.
    if head {
        return Ok(headers.into_response());
    }
    // Serialize readback and conversion across controllers. Keep only the
    // current JPEG and one requested variant, never a cache per caller.
    tokio::time::timeout(Duration::from_secs(15), async {
        let response = |image: Bytes| (headers, image).into_response();
        let view_key = || {
            let state = web.snapshot();
            (state["device"]["display"] == true).then(|| {
                json!([
                    state["tv"],
                    state["current"],
                    state["presentation"],
                    state["immich"]["epoch"],
                    state["benchmark_running"],
                    state["settings"]["tv_theme"],
                    state["settings"]["tv_language"],
                    state["settings"]["mode"],
                    state["player"]["status"],
                    state["player"]["live_still"],
                    state["player"]["still_at"],
                    state["player"]["still_failed"],
                    state["player"]["volume"]
                ])
            })
        };
        let mut frame = web.capture.lock().await;
        let view = view_key().ok_or_else(no_display)?;
        if let Some(cached) = frame.as_mut()
            && cached.can_serve(&view, preview)
        {
            return Ok(response(cached.encode(grab).await?));
        }
        // Never reuse a previous view after a failed readback or a change
        // while copying. Concurrent requests for an unchanged view share
        // one readback, but full captures cannot use the smaller preview.
        *frame = None;
        let (reply, result) = oneshot::channel();
        web.screen
            .try_send(crate::player::ScreenRequest { preview, reply })
            .map_err(|_| ApiError::busy())?;
        let bytes = match result.await.map_err(|_| ApiError::unavailable())? {
            Ok(bytes) => Bytes::from(bytes),
            Err(error) => return Ok(screen_capture_failure(&error, preview)),
        };
        let mut captured = CapturedFrame {
            at: Instant::now(),
            view,
            preview,
            image: bytes,
            converted: None,
        };
        let image = captured.encode(grab).await?;
        if view_key().ok_or_else(no_display)? == captured.view {
            *frame = Some(captured);
        }
        Ok(response(image))
    })
    .await
    .map_err(|_| ApiError::new(StatusCode::GATEWAY_TIMEOUT, "TV capture timed out"))?
}

async fn state(State(web): State<WebState>) -> Response {
    let body = {
        let mut events = web.snapshot_events.lock().unwrap();
        events.observe(web.snapshot());
        events.full().json()
    };
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[derive(Deserialize)]
struct EventOptions {
    lists: Option<u8>,
}

async fn events(
    State(web): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(options): Query<EventOptions>,
    headers: HeaderMap,
) -> HttpResult<Response> {
    let (client, identity, mut clients) =
        ClientConnection::join(web.clients.clone(), peer.ip(), &headers)?;
    let mut activity = web.activity.subscribe();
    let mut rx = web.snapshots.clone();
    let snapshot_events = web.snapshot_events.clone();
    let stream = async_stream::stream! {
        let _client = client;
        yield Ok::<_, Infallible>(identity);
        let frame = clients.borrow_and_update().clone();
        yield Ok(frame);
        let frame = activity.borrow_and_update().clone();
        yield Ok(frame);
        let mut since = None;
        loop {
            let update = {
                let mut events = snapshot_events.lock().unwrap();
                // Read under the same lock so interleaved clients cannot observe
                // snapshots out of publication order. Release the watch borrow
                // before comparing or serializing.
                let snapshot = rx.borrow_and_update().clone();
                events.observe(snapshot);
                events.frame(since, options.lists == Some(1))
            };
            if let Some((version, frame)) = update {
                since = Some(version);
                yield Ok::<_, Infallible>(frame);
            }
            loop {
                let frame = tokio::select! {
                    update = rx.changed() => {
                        if update.is_err() {
                            return;
                        }
                        break;
                    }
                    Ok(()) = clients.changed() => clients.borrow_and_update().clone(),
                    Ok(()) = activity.changed() => activity.borrow_and_update().clone(),
                    // Comments keep a socket busy but aren't delivered to JS.
                    // Echo this stream's cursor so JS can also detect a missed tail patch.
                    () = tokio::time::sleep(EVENT_HEARTBEAT) => {
                        sse_frame(b"event: heartbeat\ndata: ", |out| serde_json::to_writer(out, &since))
                    }
                };
                yield Ok(frame);
            }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Prime {},
    TvPower {
        action: TvPowerAction,
    },
    Photo(PhotoAction),
    Add {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        playlist: bool,
        target: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        position: Option<AddPosition>,
        #[serde(skip_serializing_if = "Option::is_none")]
        play: Option<bool>,
    },
    Preview {
        url: String,
        #[serde(default)]
        playlist: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    Preload {
        #[serde(default)]
        playlist: String,
        #[serde(
            default,
            deserialize_with = "supplied_key",
            skip_serializing_if = "Option::is_none"
        )]
        key: Option<String>,
        #[serde(
            default,
            deserialize_with = "supplied_key",
            skip_serializing_if = "Option::is_none"
        )]
        url: Option<String>,
    },
    StreamDetails {
        key: String,
    },
    StreamEdit {
        key: String,
        name: String,
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        still_seconds: Option<u64>,
    },
    StreamRefresh {},
    StreamProfiles {
        key: String,
    },
    CameraDiscover {},
    CameraProfiles {
        host: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
    },
    Ratings {
        key: String,
    },
    Tracks {
        key: String,
    },
    AudioTrack {
        key: String,
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cycle: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        previous: bool,
    },
    Subtitle {
        key: String,
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cycle: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        previous: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enable: Option<bool>,
    },
    CancelImport {
        key: String,
    },
    Play {
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        restart: bool,
    },
    PlaylistPlay {
        #[serde(default)]
        playlist: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        restart: bool,
    },
    Shuffle {
        playlist: String,
    },
    PlaylistOptions {
        playlist: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        repeat: Option<Repeat>,
        #[serde(skip_serializing_if = "Option::is_none")]
        repeat_limit: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reshuffle: Option<bool>,
    },
    ResetPlays {
        playlist: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    ResetPosition {
        playlist: String,
        key: String,
    },
    SetMute {
        muted: bool,
    },
    Pause {},
    Toggle {},
    Next {},
    Previous {},
    Stop {},
    Seek {
        position: f64,
        #[serde(
            default,
            deserialize_with = "supplied_key",
            skip_serializing_if = "Option::is_none"
        )]
        key: Option<String>,
    },
    Remote {
        key: String,
    },
    Settings {
        patch: SettingsPatch,
    },
    Remove {
        key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        playlist: Option<String>,
    },
    RemoveMany {
        playlist: String,
        keys: Vec<String>,
    },
    Copy {
        #[serde(
            default,
            deserialize_with = "supplied_key",
            skip_serializing_if = "Option::is_none"
        )]
        playlist: Option<String>,
        keys: Vec<String>,
        target: String,
        #[serde(default, rename = "move", skip_serializing_if = "std::ops::Not::not")]
        transfer: bool,
    },
    Move {
        #[serde(
            default,
            deserialize_with = "supplied_key",
            skip_serializing_if = "Option::is_none"
        )]
        key: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        keys: Option<Vec<String>>,
        #[serde(deserialize_with = "Option::deserialize")]
        before: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        playlist: Option<String>,
        revision: u64,
    },
    Clear {
        #[serde(skip_serializing_if = "Option::is_none")]
        playlist: Option<String>,
    },
    Undo {
        token: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        steps: Option<usize>,
    },
    Redo {
        token: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        steps: Option<usize>,
    },
    UndoSkip {},
    PlaylistImport {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    PlaylistCreate {
        name: String,
    },
    PlaylistRename {
        key: String,
        name: String,
    },
    PlaylistDelete {
        key: String,
    },
    PlaylistDuplicate {
        key: String,
    },
    PlaylistEnqueue {
        key: String,
        #[serde(default)]
        replace: bool,
    },
    Import {
        text: String,
        #[serde(default)]
        confirm: bool,
    },
    ClearCache {},
    Probe {},
    Benchmark {},
    CancelBenchmark {},
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TvPowerAction {
    Standby,
    Wake,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum PhotoAction {
    Pause {},
    Resume {},
    Toggle {},
    Next {},
    NextVideo {},
    Previous {},
    Jump { index: usize },
    Videos { videos: String },
    Stop {},
    StopMusic {},
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AddPosition {
    Next,
    End,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Auto,
    Audio,
    Video,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Repeat {
    Off,
    One,
    All,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scenes {
    Auto,
    Artwork,
    Clips,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum TvTheme {
    Dark,
    Light,
}

// Omitting an option leaves it unchanged; an explicit null is not a setting.
fn supplied<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_height: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hwdec: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    categories: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scenes: Option<Scenes>,
    #[serde(
        default,
        deserialize_with = "supplied",
        skip_serializing_if = "Option::is_none"
    )]
    tv_theme: Option<TvTheme>,
    #[serde(
        default,
        deserialize_with = "supplied",
        skip_serializing_if = "Option::is_none"
    )]
    tv_language: Option<crate::i18n::Language>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_gib: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_device: Option<String>,
    #[serde(
        default,
        deserialize_with = "supplied",
        skip_serializing_if = "Option::is_none"
    )]
    slideshow_audio_boost: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_preferences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitle_preferences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitles_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    autoplay: Option<bool>,
    #[serde(
        default,
        deserialize_with = "supplied",
        skip_serializing_if = "Option::is_none"
    )]
    wake_on_play: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dim_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sleep_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_map: Option<std::collections::BTreeMap<String, String>>,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_key(key: &str) -> HttpResult<()> {
    if !valid_key(key) {
        return Err(ApiError::bad("Invalid entry or playlist key"));
    }
    Ok(())
}

fn supplied_key<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn check_keys(keys: &[String]) -> HttpResult<()> {
    if keys.is_empty() || keys.len() > LIMIT {
        return Err(ApiError::bad(format!(
            "Choose between 1 and {LIMIT} entries"
        )));
    }
    keys.iter().try_for_each(|key| check_key(key))
}

fn canonicalize(url: &mut String, playlist: bool) -> HttpResult<Option<String>> {
    if url.len() > 4096 {
        return Err(ApiError::bad("Link is too long"));
    }
    if !playlist
        && let Some(live) = crate::live::parse(url).map_err(|e| ApiError::bad(e.to_string()))?
    {
        *url = live.into();
        // No YouTube metadata lookup and never open connections on preview.
        return Ok(None);
    }
    let mut parsed =
        crate::source::parse(url, playlist).map_err(|err| ApiError::bad(err.to_string()))?;
    let Value::String(canonical) = parsed["url"].take() else {
        return Err(ApiError::unavailable());
    };
    *url = canonical;
    if parsed["list"] == true {
        Ok(None)
    } else {
        match parsed["id"].take() {
            Value::String(id) => Ok(Some(id)),
            _ => Err(ApiError::unavailable()),
        }
    }
}

fn check_audio_device(output: &str, snapshot: &Snapshot) -> HttpResult<()> {
    if output == "auto"
        || snapshot["device"]["audio_devices"]
            .as_array()
            .is_some_and(|devices| {
                devices
                    .iter()
                    .any(|device| device["id"].as_str() == Some(output))
            })
    {
        Ok(())
    } else {
        Err(ApiError::bad("Choose an audio device reported by LineUp"))
    }
}

impl Command {
    fn validate(&mut self, snapshot: &Snapshot) -> HttpResult<Option<String>> {
        match self {
            Self::Add {
                url,
                playlist,
                target,
                ..
            } => {
                check_key(target)?;
                canonicalize(url, *playlist)?;
            }
            Self::PlaylistImport { url, .. } => {
                canonicalize(url, true)?;
            }
            Self::Preview {
                url,
                playlist,
                target,
            } => {
                if let Some(target) = target {
                    check_key(target)?;
                }
                return canonicalize(url, *playlist);
            }
            Self::Preload { playlist, key, url } => {
                if !playlist.is_empty() {
                    check_key(playlist)?;
                }
                match (key, url) {
                    (Some(_), Some(_)) => return Err(ApiError::bad("Choose one clip to preload")),
                    (Some(key), None) => check_key(key)?,
                    (None, Some(url)) => {
                        // Only a single YouTube clip may trigger network traffic.
                        // Don't return the ID: that would also fetch preview metadata.
                        canonicalize(url, false)?
                            .ok_or_else(|| ApiError::bad("Only YouTube clips can be preloaded"))?;
                    }
                    (None, None) => {} // Resume candidate, resolved by the controller.
                }
            }
            Self::AudioTrack { key, id, .. } | Self::Subtitle { key, id, .. } => {
                check_key(key)?;
                if id.len() > 256 || id.contains(char::is_control) {
                    return Err(ApiError::bad("Invalid track ID"));
                }
            }
            Self::Tracks { key } | Self::StreamDetails { key } | Self::StreamEdit { key, .. } => {
                check_key(key)?
            }
            Self::CancelImport { key }
            | Self::PlaylistRename { key, .. }
            | Self::PlaylistDelete { key }
            | Self::PlaylistDuplicate { key }
            | Self::PlaylistEnqueue { key, .. }
            | Self::Clear {
                playlist: Some(key),
            }
            | Self::Play { key: Some(key), .. } => check_key(key)?,
            Self::PlaylistPlay { playlist, key, .. } | Self::ResetPlays { playlist, key } => {
                if !playlist.is_empty() {
                    check_key(playlist)?;
                }
                if let Some(key) = key {
                    check_key(key)?;
                }
            }
            Self::Shuffle { playlist } | Self::PlaylistOptions { playlist, .. } => {
                if !playlist.is_empty() {
                    check_key(playlist)?;
                }
            }
            Self::Remove { key, playlist } => {
                check_key(key)?;
                if let Some(playlist) = playlist {
                    check_key(playlist)?;
                }
            }
            Self::RemoveMany { playlist, keys } => {
                check_key(playlist)?;
                check_keys(keys)?;
            }
            Self::ResetPosition { playlist, key } => {
                check_key(playlist)?;
                check_key(key)?;
            }
            Self::Copy {
                playlist,
                keys,
                target,
                transfer,
            } => {
                if *transfer && playlist.as_deref().unwrap_or(snapshot.active_playlist()) == target
                {
                    return Err(ApiError::bad("Choose two different playlists"));
                }
                if let Some(playlist) = playlist {
                    check_key(playlist)?;
                }
                check_key(target)?;
                check_keys(keys)?;
            }
            Self::Undo { token, steps } | Self::Redo { token, steps } => {
                check_key(token)?;
                if *steps == Some(0) {
                    return Err(ApiError::bad("Choose at least one change"));
                }
            }
            Self::Move {
                key,
                keys,
                before,
                playlist,
                ..
            } => {
                match (key, keys) {
                    (Some(key), None) => check_key(key)?,
                    (None, Some(keys)) => {
                        check_keys(keys)?;
                        let distinct: std::collections::HashSet<_> = keys.iter().collect();
                        if distinct.len() != keys.len() {
                            return Err(ApiError::bad("Duplicate entry key"));
                        }
                    }
                    _ => return Err(ApiError::bad("Supply either key or keys")),
                }
                if let Some(before) = before {
                    check_key(before)?;
                }
                if let Some(playlist) = playlist {
                    check_key(playlist)?;
                }
            }
            Self::Seek { position, key } => {
                if *position < 0.0 {
                    return Err(ApiError::bad("Invalid seek position"));
                }
                if let Some(key) = key {
                    check_key(key)?;
                }
            }
            Self::Remote { key }
                if !matches!(
                    key.as_str(),
                    "up" | "down"
                        | "left"
                        | "right"
                        | "ok"
                        | "back"
                        | "menu"
                        | "channel_up"
                        | "channel_down"
                ) =>
            {
                return Err(ApiError::bad("Invalid TV remote key"));
            }
            Self::Settings { patch } => {
                if let Some(output) = &patch.audio_device {
                    check_audio_device(output, snapshot)?;
                }
                if patch
                    .sleep_seconds
                    .is_some_and(|seconds| u64::from(seconds) > MAX_SLEEP_SECONDS)
                {
                    return Err(ApiError::bad(format!(
                        "TV standby delay must be between 0 and {MAX_SLEEP_SECONDS} seconds"
                    )));
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

async fn send(web: &WebState, request: impl Into<PlaybackRequest>) -> HttpResult<Value> {
    let (respond, reply) = oneshot::channel();
    web.commands
        .try_send((request.into(), respond))
        .map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => ApiError::busy(),
            mpsc::error::TrySendError::Closed(_) => ApiError::unavailable(),
        })?;
    tokio::time::timeout(REQUEST_TIMEOUT, reply)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "The playback controller did not respond in time",
            )
        })?
        .map_err(|_| ApiError::unavailable())?
        .map_err(|err| ApiError::bad(err.to_string()))
}

struct RemoteLink {
    url: String,
    playlist: bool,
}

impl RemoteLink {
    // Map only the YouTube add-on's play URIs. Never pass a plugin command or
    // arbitrary client-supplied path to the extractor or player.
    fn parse(input: &str) -> Option<Self> {
        if input.len() > 4096
            || input.contains(['\\', '@'])
            || input.bytes().any(|b| b.is_ascii_control())
        {
            return None;
        }
        let url = url::Url::parse(input).ok()?;
        let link = if url.scheme() == "plugin" {
            if url.host_str() != Some("plugin.video.youtube")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
                || !matches!(url.path().trim_end_matches('/'), "/play" | "")
            {
                return None;
            }
            let mut link = url::Url::parse("https://www.youtube.com/watch").unwrap();
            for (field, value) in url.query_pairs() {
                let key = match field.as_ref() {
                    "video_id" | "videoid" | "videoId" => "v",
                    "playlist_id" | "playlistid" | "playlistId" => "list",
                    "start" | "t" => "t",
                    "action" if value != "play_video" && value != "play" => return None,
                    _ => continue,
                };
                link.query_pairs_mut().append_pair(key, &value);
            }
            link
        } else {
            url
        };
        let mut parsed = crate::source::parse(link.as_str(), false).ok()?;
        let playlist = parsed["list"].as_bool()?;
        let Value::String(url) = parsed["url"].take() else {
            return None;
        };
        Some(Self { url, playlist })
    }

    fn into_add(self, target: &str) -> Value {
        let mut command = json!({"op":"add","playlist":self.playlist,"target":target});
        command["url"] = Value::String(self.url);
        command
    }
}

async fn remote_command(web: &WebState, protocol: &'static str, value: Value) -> HttpResult<Value> {
    dispatch_remote(web, protocol, |snapshot| {
        let mut typed = serde_json::from_value::<Command>(value)
            .map_err(|_| ApiError::bad("Invalid remote command"))?;
        if !matches!(&typed, Command::Remote { key } if matches!(key.as_str(), "volume_up" | "volume_down" | "mute"))
        {
            typed.validate(snapshot)?;
        }
        let mut command =
            serde_json::to_value(typed).map_err(|_| ApiError::bad("Invalid remote command"))?;
        let action = Action::new(&command, snapshot);
        command["_client"] = json!(protocol);
        Ok((PlaybackRequest::Command(command), action))
    })
    .await
}

async fn remote_kodi_playlist(
    web: &WebState,
    edit: crate::controller::KodiPlaylistEdit,
) -> HttpResult<Value> {
    dispatch_remote(web, "Kodi", |snapshot| {
        let action = Action::kodi_playlist(&edit, snapshot);
        Ok((PlaybackRequest::KodiPlaylist(edit), Some(action)))
    })
    .await
}

async fn dispatch_remote(
    web: &WebState,
    protocol: &'static str,
    prepare: impl FnOnce(&Snapshot) -> HttpResult<(PlaybackRequest, Option<Action>)>,
) -> HttpResult<Value> {
    let _permit = web.requests.try_acquire().map_err(|_| ApiError::busy())?;
    web.budget.lock().unwrap().take(Instant::now())?;
    let (command, action) = prepare(&web.snapshot())?;
    let result = send(web, command).await;
    if let Some(action) = action
        && let Some(text) = action.finish(
            result.as_ref().ok().and_then(Value::as_object),
            &web.snapshot(),
        )
    {
        web.activity.record(
            Actor::Remote(protocol),
            text,
            result.is_err(),
            result.as_ref().ok().and_then(|r| r.get("undo_token")),
        );
    }
    result
}

async fn command(
    State(web): State<WebState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> HttpResult<Json<Value>> {
    let permit = web.requests.try_acquire().map_err(|_| ApiError::busy())?;
    web.budget.lock().unwrap().take(Instant::now())?;
    // Reject form submissions and vendor types at this endpoint; the browser sends JSON.
    let is_json = single_header(req.headers(), header::CONTENT_TYPE)?.is_some_and(|ty| {
        ty.split(';')
            .next()
            .is_some_and(|ty| ty.trim().eq_ignore_ascii_case("application/json"))
    });
    if !is_json {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        ));
    }
    let claimed = claimed_client(req.headers());
    let name = client_name(req.headers());
    let Json(mut command) =
        tokio::time::timeout(REQUEST_TIMEOUT, Json::<Command>::from_request(req, &web))
            .await
            .map_err(|_| {
                ApiError::new(StatusCode::REQUEST_TIMEOUT, "Timed out reading the command")
            })?
            .map_err(|rejection| ApiError::new(rejection.status(), rejection.body_text()))?;
    // Do not block the playback loop with network calls, or put camera
    // credentials, profile URLs or thumbnails into shared state or activity.
    static DISCOVERY: Semaphore = Semaphore::const_new(1);
    static MEDIA_LOOKUPS: Semaphore = Semaphore::const_new(2);
    if let Command::CameraDiscover {} = command {
        let _slot = DISCOVERY.try_acquire().map_err(|_| ApiError::busy())?;
        let known = send(&web, json!({"op":"saved_cameras"})).await?;
        return Ok(Json(crate::live::discover_cameras(known).await));
    }
    if let Command::CameraProfiles {
        host,
        username,
        password,
    } = command
    {
        let _slot = MEDIA_LOOKUPS.try_acquire().map_err(|_| ApiError::busy())?;
        let max_height = web.snapshots.borrow()["device"]["max_height"]
            .as_u64()
            .unwrap_or_default();
        let info = crate::live::inspect_camera(&host, &username, &password, max_height)
            .await
            .map_err(|err| ApiError::bad(err.to_string()))?;
        return Ok(Json(info));
    }
    if let Command::StreamProfiles { ref key } = command {
        check_key(key)?;
        let _slot = MEDIA_LOOKUPS.try_acquire().map_err(|_| ApiError::busy())?;
        let details = send(&web, json!({"op":"stream_details","key":key})).await?;
        let profiles = crate::live::profiles(details["url"].as_str().unwrap_or_default())
            .await
            .map_err(|err| ApiError::bad(err.to_string()))?;
        return Ok(Json(json!({"ok":true,"profiles":profiles})));
    }
    if let Command::Ratings { ref key } = command {
        drop(permit);
        return ratings::lookup(&web.snapshots, key).await.map(Json);
    }
    let (validation, mut value, action) = {
        let snapshot = web.snapshot();
        let validation = command.validate(&snapshot);
        let value = serde_json::to_value(command).map_err(|_| ApiError::bad("Invalid command"))?;
        let action = Action::new(&value, &snapshot);
        (validation, value, action)
    };
    let actor = action
        .as_ref()
        .map(|_| web.clients.lock().unwrap().actor(claimed, name, peer.ip()));
    let outcome = async {
        let preview_id = validation?;
        if let Some(actor) = &actor {
            value["_client"] = json!(actor.label());
        }
        if value["op"] == "import" {
            crate::library::prepare_playlist_import(&mut value, &web.photos)
                .await
                .map_err(|err| ApiError::bad(err.to_string()))?;
        } else if value["op"] == "playlist_import" {
            apply_cached_playlist_metadata(&mut value);
        }
        let result = match send(&web, value).await? {
            Value::Object(object) => object,
            Value::Null => Default::default(),
            _ => {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Invalid command result",
                ));
            }
        };
        Ok((result, preview_id))
    }
    .await;
    drop(permit);
    if let (Some(action), Some(actor)) = (action, actor) {
        let result = outcome.as_ref().ok().map(|(result, _)| result);
        if let Some(text) = action.finish(result, &web.snapshot()) {
            web.activity.record(
                actor,
                text,
                outcome.is_err(),
                result.and_then(|r| r.get("undo_token")),
            );
        }
    }
    let (mut result, preview_id) = outcome?;
    // The controller supplies this only to label web TV-remote activity.
    result.remove("resolved_action");
    if let Some(id) = preview_id
        && let Some(item) = result.get_mut("item")
    {
        enrich_preview(&id, item).await;
    }
    if let Some(Value::String(id)) = result.remove("playlist_id") {
        enrich_playlist_preview(&id, &mut result).await;
    }
    result.insert("ok".into(), Value::Bool(true));
    Ok(Json(Value::Object(result)))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExportFormat {
    Json,
    M3u,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportQuery {
    format: ExportFormat,
    #[serde(default)]
    key: String,
}

async fn export(
    State(web): State<WebState>,
    query: Result<Query<ExportQuery>, axum::extract::rejection::QueryRejection>,
) -> HttpResult<Response> {
    let Query(query) = query.map_err(|err| ApiError::bad(err.body_text()))?;
    if !query.key.is_empty() {
        check_key(&query.key)?;
    }
    let _permit = web.requests.try_acquire().map_err(|_| ApiError::busy())?;
    web.budget.lock().unwrap().take(Instant::now())?;
    let (format, content_type, filename) = match query.format {
        ExportFormat::Json => (
            "json",
            "application/json; charset=utf-8",
            "attachment; filename=\"lineup-playlists.json\"",
        ),
        ExportFormat::M3u => (
            "m3u",
            "audio/x-mpegurl; charset=utf-8",
            "attachment; filename=\"lineup-playlists.m3u8\"",
        ),
    };
    let value = send(
        &web,
        json!({"op":"export", "format":format, "key":query.key}),
    )
    .await?;
    let Value::String(document) = value else {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid playlist export",
        ));
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, filename),
        ],
        document,
    )
        .into_response())
}

async fn asset(req: Request) -> Response {
    if !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    let path = match req.uri().path() {
        "/" => "index.html",
        path => path.trim_start_matches('/'),
    };
    if path.split('/').any(|p| p.starts_with('.') || p.is_empty()) || path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let media_type = match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("txt") => "text/plain; charset=utf-8",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(file) = WEB.get_file(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let contents = file.contents();
    let mut response = if req.method() == axum::http::Method::HEAD {
        ().into_response()
    } else {
        contents.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(contents.len()));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_changing_drm_preview_is_retryable() {
        let changed = anyhow::Error::new(crate::scanout::FrameChanged);
        let unsupported = anyhow::anyhow!("unsupported framebuffer format");
        let preview = screen_capture_failure(&changed, true);
        assert_eq!(preview.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(preview.headers()[header::RETRY_AFTER], "1");
        assert!(
            !screen_capture_failure(&changed, false)
                .headers()
                .contains_key(header::RETRY_AFTER)
        );
        assert!(
            !screen_capture_failure(&unsupported, true)
                .headers()
                .contains_key(header::RETRY_AFTER)
        );
    }

    #[test]
    fn screen_cache_never_substitutes_a_preview_or_stale_view_for_a_full_capture() {
        let view = json!(["source", {"focus": "pause"}]);
        let changed = json!(["source", {"focus": "next"}]);
        let mut frame = CapturedFrame {
            at: Instant::now(),
            view: view.clone(),
            preview: true,
            image: Bytes::new(),
            converted: None,
        };
        assert!(frame.can_serve(&view, true));
        assert!(!frame.can_serve(&view, false));
        frame.preview = false;
        assert!(frame.can_serve(&view, false));
        assert!(frame.can_serve(&view, true));
        assert!(!frame.can_serve(&changed, true));
        frame.at -= Duration::from_secs(2);
        assert!(!frame.can_serve(&view, true));
    }

    fn decode_frame(frame: Bytes) -> (Option<u64>, u64, Value) {
        let frame = std::str::from_utf8(&frame).unwrap();
        let data = frame.strip_suffix("\n\n").unwrap();
        let patch = data.starts_with("event: patch\n");
        let (id, data) = data
            .strip_prefix("event: patch\n")
            .unwrap_or(data)
            .strip_prefix("id: ")
            .unwrap()
            .split_once("\ndata: ")
            .unwrap();
        assert!(!data.contains(['\r', '\n']));
        let (base, version) = id.split_once(':').map_or((None, id), |(base, version)| {
            (Some(base.parse().unwrap()), version)
        });
        assert_eq!(patch, base.is_some());
        (
            base,
            version.parse().unwrap(),
            serde_json::from_str(data).unwrap(),
        )
    }

    fn presence_data(event: &str, frame: &[u8]) -> Value {
        let frame = std::str::from_utf8(frame).unwrap();
        let data = frame
            .strip_prefix(&format!("event: {event}\ndata: "))
            .unwrap()
            .strip_suffix("\n\n")
            .unwrap();
        serde_json::from_str(data).unwrap()
    }

    #[test]
    fn presence_tracks_each_connection_even_from_the_same_peer() {
        let registry = Arc::<Mutex<Clients>>::default();
        let peer = "::ffff:192.0.2.8".parse().unwrap();
        let join = |user_agent| {
            let mut headers = HeaderMap::new();
            headers.insert(header::USER_AGENT, HeaderValue::from_static(user_agent));
            ClientConnection::join(registry.clone(), peer, &headers)
                .unwrap_or_else(|ApiError(code, message)| panic!("{code}: {message}"))
        };
        let (first, identity, mut updates) =
            join("Mozilla/5.0 (Windows NT 10.0) Chrome/142.0 Safari/537.36 Edg/142.0");
        let first_id = presence_data("self", &identity);
        assert!(first_id.is_string());
        let first_row = json!({"id":first_id, "name":"Edge · Windows", "address":"192.0.2.8"});
        assert_eq!(
            presence_data("clients", &updates.borrow_and_update()),
            json!([first_row])
        );

        let iphone = "Mozilla/5.0 (iPhone; like Mac OS X) CriOS/142.0 Mobile Safari/604.1";
        let (second, identity, _) = join(iphone);
        let second_id = presence_data("self", &identity);
        assert!(second_id.is_string());
        assert_ne!(first_id, second_id);
        let second_row = json!({"id":second_id, "name":"Chrome · iOS", "address":"192.0.2.8"});
        assert!(updates.has_changed().unwrap());
        assert_eq!(
            presence_data("clients", &updates.borrow_and_update()),
            json!([first_row, second_row])
        );

        drop(first);
        assert!(updates.has_changed().unwrap());
        assert_eq!(
            presence_data("clients", &updates.borrow_and_update()),
            json!([second_row])
        );

        let (_reconnected, identity, mut latest) = join(iphone);
        let new_id = presence_data("self", &identity);
        assert!(new_id.is_string());
        assert_ne!(new_id, first_id);
        drop(second);
        assert_eq!(
            presence_data("clients", &latest.borrow_and_update()),
            json!([{"id":new_id, "name":"Chrome · iOS", "address":"192.0.2.8"}])
        );
    }

    #[test]
    fn activity_identity_falls_back_to_the_actual_peer() {
        let registry = Arc::<Mutex<Clients>>::default();
        let own_ip: IpAddr = "192.0.2.10".parse().unwrap();
        let other_ip: IpAddr = "192.0.2.11".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static("Chrome/142 Linux"),
        );
        let (connection, identity, _) = ClientConnection::join(registry.clone(), own_ip, &headers)
            .unwrap_or_else(|ApiError(code, message)| panic!("{code}: {message}"));
        let id = presence_data("self", &identity);
        let client_header = HeaderName::from_static("x-lineup-client");
        headers.insert(
            &client_header,
            HeaderValue::from_str(id.as_str().unwrap()).unwrap(),
        );
        let client = |headers: &HeaderMap, address| {
            let actor = registry.lock().unwrap().actor(
                claimed_client(headers),
                client_name(headers),
                address,
            );
            serde_json::to_value(actor).unwrap()
        };
        assert_eq!(client(&headers, own_ip)["id"], id);
        assert_eq!(
            client(&headers, other_ip),
            json!({"id":"peer:192.0.2.11","name":"Chrome · Linux","address":"192.0.2.11"})
        );

        headers.append(&client_header, HeaderValue::from_static("123"));
        assert_eq!(client(&headers, own_ip)["id"], "peer:192.0.2.10");
        headers.insert(
            &client_header,
            HeaderValue::from_str(id.as_str().unwrap()).unwrap(),
        );
        drop(connection);
        assert_eq!(client(&headers, own_ip)["id"], "peer:192.0.2.10");
    }

    async fn next_named_event(
        response: &mut reqwest::Response,
        buffer: &mut Vec<u8>,
        event: &str,
    ) -> Value {
        let prefix = format!("event: {event}\n");
        loop {
            while let Some(end) = buffer.windows(2).position(|bytes| bytes == b"\n\n") {
                let frame = &buffer[..end + 2];
                let value = frame
                    .starts_with(prefix.as_bytes())
                    .then(|| presence_data(event, frame));
                buffer.drain(..end + 2);
                if let Some(value) = value {
                    return value;
                }
            }
            buffer.extend(
                response
                    .chunk()
                    .await
                    .unwrap()
                    .expect("event stream closed"),
            );
        }
    }

    #[test]
    fn activity_uses_playlist_names_for_explicit_and_active_targets() {
        let snapshot = Snapshot::from_json(json!({
            "active_playlist":"saved",
            "playlists":[{"key":"saved","name":"Road trip"},{"key":"custom","name":"Queue"}]
        }));
        for (command, label) in [
            (json!({"op":"clear","playlist":"custom"}), "Clear “Queue”"),
            (json!({"op":"clear"}), "Clear “Road trip”"),
            (
                json!({"op":"playlist_play","playlist":""}),
                "Play “Road trip”",
            ),
            (
                json!({"op":"reset_position","playlist":"custom","key":"a"}),
                "Reset clip position in “Queue”",
            ),
            (
                json!({"op":"reset_position","playlist":"saved","key":"b"}),
                "Reset clip position in “Road trip”",
            ),
            (
                json!({"op":"add","target":"queue"}),
                "Add link to “Road trip”",
            ),
        ] {
            let action = Action::new(&command, &snapshot).unwrap();
            assert_eq!(action.finish(None, &snapshot).unwrap().as_ref(), label);
        }
    }

    #[tokio::test]
    async fn activity_is_shared_by_controllers_without_logging_passive_or_private_data() {
        const FIRST: &str = "Chrome/142 Linux";
        const SECOND: &str = "Firefox/142 Linux";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let (tx, mut commands) = mpsc::channel(4);
        let (_snapshots, rx) = watch::channel(Arc::new(Snapshot::from_json(json!({
            "active_playlist":"first",
            "playlists":[{"key":"first","name":"Favorites","items":[]},
                         {"key":"saved","name":"Road trip","items":[]}]
        }))));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(
                    hosts,
                    tx,
                    rx,
                    mpsc::channel(1).0,
                    Activity::default(),
                    Arc::default(),
                    crate::immich::Photos::default(),
                    KodiListeners::default(),
                )
                .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let controller = tokio::spawn(async move {
            while let Some((command, reply)) = commands.recv().await {
                let PlaybackRequest::Command(command) = command else {
                    panic!("unexpected Kodi edit")
                };
                let result = match command["op"].as_str().unwrap() {
                    "copy" => Ok(json!({"count":2})),
                    "add" => Err(anyhow::anyhow!("Private URL: {}", command["url"])),
                    "remote" if command["key"] == "ok" => {
                        Ok(json!({"resolved_action":{"op":"seek","position":75}}))
                    }
                    "import" if command["confirm"] == true => {
                        Ok(json!({"names":["Private title from import"],"valid":3}))
                    }
                    "remote" | "prime" | "preview" | "preload" | "import" => Ok(json!({})),
                    op => panic!("unexpected command {op}"),
                };
                reply.send(result).unwrap();
            }
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let events = |ua| {
            http.get(format!("{origin}/api/events"))
                .header("user-agent", ua)
        };
        let post = |ua, id: &Value, command: Value| {
            http.post(format!("{origin}/api/command"))
                .header("origin", &origin)
                .header("user-agent", ua)
                .header("x-lineup-client", id.as_str().unwrap())
                .json(&command)
        };

        let mut first = events(FIRST)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut first_buffer = Vec::new();
        let first_id = next_named_event(&mut first, &mut first_buffer, "self").await;
        assert_eq!(
            next_named_event(&mut first, &mut first_buffer, "activity").await,
            json!([])
        );
        for passive in [
            json!({"op":"prime"}),
            json!({"op":"preview","url":"https://youtu.be/abcd1234ABC"}),
            json!({"op":"preload","playlist":"saved","url":"https://youtu.be/abcd1234ABC"}),
            json!({"op":"remote","key":"down"}),
            json!({"op":"import","text":"private playlist draft","confirm":false}),
        ] {
            post(FIRST, &first_id, passive)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }
        post(
            FIRST,
            &first_id,
            json!({"op":"copy","keys":["one","two"],"target":"saved"}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
        let first_history = next_named_event(&mut first, &mut first_buffer, "activity").await;
        assert_eq!(first_history.as_array().unwrap().len(), 1);
        assert_eq!(first_history[0]["id"], 1);
        assert_eq!(first_history[0]["client"]["id"], first_id);
        assert_eq!(
            first_history[0]["text"],
            "Copy 2 clips from “Favorites” to “Road trip”"
        );
        assert_eq!(first_history[0]["error"], false);

        let mut second = events(SECOND)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut second_buffer = Vec::new();
        let second_id = next_named_event(&mut second, &mut second_buffer, "self").await;
        assert_ne!(first_id, second_id);
        assert_eq!(
            next_named_event(&mut second, &mut second_buffer, "activity").await,
            first_history
        );

        let failure = post(
            SECOND,
            &second_id,
            json!({"op":"add","url":"https://youtu.be/abcd1234ABC?t=89","target":"queue"}),
        )
        .send()
        .await
        .unwrap();
        assert_eq!(failure.status(), StatusCode::BAD_REQUEST);
        let history = next_named_event(&mut first, &mut first_buffer, "activity").await;
        assert_eq!(history[0], first_history[0]);
        assert_eq!(history[1]["id"], 2);
        assert_eq!(history[1]["client"]["id"], second_id);
        assert_eq!(history[1]["text"], "Failed: Add link to “Favorites”");
        assert_eq!(history[1]["error"], true);
        assert_eq!(
            next_named_event(&mut second, &mut second_buffer, "activity").await,
            history
        );

        let response = post(FIRST, &second_id, json!({"op":"remote","key":"ok"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(response, json!({"ok":true}));
        let history = next_named_event(&mut second, &mut second_buffer, "activity").await;
        assert_eq!(history[2]["text"], "Seek to 1:15");
        assert_eq!(
            history[2]["client"],
            json!({"id":"peer:127.0.0.1","name":"Chrome · Linux","address":"127.0.0.1"})
        );

        let failure = post(SECOND, &second_id, json!({"op":"seek","position":-5}))
            .send()
            .await
            .unwrap();
        assert_eq!(failure.status(), StatusCode::BAD_REQUEST);
        post(
            SECOND,
            &second_id,
            json!({"op":"import","text":"Private import body","confirm":true}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
        loop {
            let history = next_named_event(&mut second, &mut second_buffer, "activity").await;
            if history.as_array().unwrap().len() == 5 {
                assert_eq!(history[3]["text"], "Failed: Seek playback");
                assert_eq!(history[4]["text"], "Import 1 playlist (3 clips)");
                break;
            }
        }
        server.abort();
        controller.abort();
    }

    #[test]
    fn activity_keeps_only_the_latest_eighty_actions() {
        let activity = Activity::default();
        let mut first = activity.subscribe();
        for position in 0..82 {
            activity.tv_action(
                &json!({"op":"seek","position":position}),
                (position != 81).then_some(&json!({"undo_token":position.to_string()})),
            );
        }
        let history = presence_data("activity", &first.borrow_and_update());
        let entries = history.as_array().unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|value| value["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            (3..=82).collect::<Vec<_>>()
        );
        assert_eq!(entries[0]["text"], "Seek to 0:02");
        assert_eq!(entries[0]["change_id"], "2");
        assert!(entries[79].get("change_id").is_none());
        assert_eq!(entries[79]["text"], "Failed: Seek to 1:21");
        assert_eq!(entries[79]["error"], true);
        assert_eq!(
            entries[79]["client"],
            json!({
                "id":"cec","name":"TV remote","address":"HDMI-CEC"
            })
        );
        let late = activity.subscribe();
        assert_eq!(presence_data("activity", &late.borrow()), history);
    }

    #[test]
    fn photo_commands_only_accept_parameters_for_the_requested_action() {
        for value in [
            json!({"op":"photo","action":"toggle"}),
            json!({"op":"photo","action":"stop_music"}),
            json!({"op":"photo","action":"jump","index":0}),
            json!({"op":"photo","action":"videos","videos":"silent"}),
            json!({"op":"photo","action":"next_video"}),
        ] {
            let command: Command = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        for invalid in [
            json!({"op":"photo","action":"videos"}),
            json!({"op":"photo","action":"videos","videos":true}),
            json!({"op":"photo","action":"jump","videos":"skip"}),
            json!({"op":"photo","action":"stop","videos":"play"}),
        ] {
            assert!(serde_json::from_value::<Command>(invalid).is_err());
        }
    }

    #[test]
    fn tv_theme_is_optional_but_only_accepts_light_or_dark_when_supplied() {
        for patch in [
            json!({}),
            json!({"tv_theme":"light"}),
            json!({"tv_theme":"dark"}),
        ] {
            let value = json!({"op":"settings", "patch":patch});
            let command: Command = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        for theme in [json!(null), json!("Dark"), json!("auto"), json!(true)] {
            let value = json!({"op":"settings", "patch":{"tv_theme":theme}});
            assert!(serde_json::from_value::<Command>(value).is_err());
        }
    }

    #[test]
    fn tv_language_only_accepts_supported_codes() {
        for language in ["en", "fr", "es", "sk", "cs", "pl", "uk", "hu", "de"] {
            let value = json!({"op":"settings","patch":{"tv_language":language}});
            let command: Command = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        for language in [json!(null), json!("xx"), json!(1), json!("")] {
            let value = json!({"op":"settings","patch":{"tv_language":language}});
            assert!(serde_json::from_value::<Command>(value).is_err());
        }
    }

    #[test]
    fn settings_command_requires_a_boolean_for_wake_on_play() {
        for enabled in [true, false] {
            let value = json!({"op":"settings","patch":{"wake_on_play":enabled}});
            let command: Command = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        for invalid in [Value::Null, json!(1), json!("false")] {
            let value = json!({"op":"settings","patch":{"wake_on_play":invalid}});
            assert!(serde_json::from_value::<Command>(value).is_err());
        }
    }

    #[test]
    fn settings_command_accepts_bounded_standby_delays() {
        for seconds in [0, 1, MAX_SLEEP_SECONDS] {
            let value = json!({"op":"settings","patch":{"sleep_seconds":seconds}});
            let mut command = serde_json::from_value::<Command>(value.clone()).unwrap();
            command
                .validate(&Snapshot::default())
                .map_err(|error| error.1)
                .unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        let mut command = serde_json::from_value::<Command>(
            json!({"op":"settings","patch":{"sleep_seconds":MAX_SLEEP_SECONDS + 1}}),
        )
        .unwrap();
        assert!(command.validate(&Snapshot::default()).is_err());
    }

    #[test]
    fn slow_streams_receive_edits_and_latest_progress_without_resending_unchanged_lists() {
        let mut lib = crate::library::Library::default();
        lib.queue.push(json!({"title":"Original"}));
        lib.playlists.push(crate::library::Playlist {
            key: "saved".into(),
            name: "Library".into(),
            items: Default::default(),
        });
        let fields =
            |revision, position| json!({"revision":revision,"player":{"position":position}});
        let initial = Snapshot::new(fields(1, 0), &lib, &Snapshot::default());
        let mut events = SnapshotEvents::new(Arc::new(initial));
        let (base, full) = events.frame(None, false).unwrap();
        let mut edited = json!({
            "revision":1,"player":{"position":0},"queue":[{"title":"Original"}],
            "playlists":[{"key":lib.active_playlist,"name":lib.playlists[0].name,"items":[{"title":"Original"}]},
                         {"key":"saved","name":"Library","items":[]}]
        });
        assert_eq!(decode_frame(full), (None, base, edited.clone()));

        // Playback metadata can change without a new library revision.
        lib.queue[0]["title"] = json!("Edited\r\nand still one SSE data line");
        edited["queue"][0]["title"] = lib.queue[0]["title"].clone();
        edited["playlists"][0]["items"] = edited["queue"].clone();
        edited["player"]["position"] = json!(1);
        let next = Snapshot::new(fields(1, 1), &lib, &events.snapshot);
        events.observe(Arc::new(next));
        let (edit, first) = events.frame(Some(base), false).unwrap();
        assert_eq!(
            decode_frame(first),
            (
                Some(base),
                edit,
                json!({"queue": edited["queue"], "playlists":edited["playlists"], "player": edited["player"]})
            )
        );

        edited["revision"] = json!(2);
        edited["player"]["position"] = json!(3);
        let next = Snapshot::new(fields(2, 3), &lib, &events.snapshot);
        events.observe(Arc::new(next));
        let (latest, fast) = events.frame(Some(edit), false).unwrap();
        assert_eq!(
            decode_frame(fast),
            (
                Some(edit),
                latest,
                json!({"revision": 2, "player": {"position": 3}})
            )
        );
        let (_, slow) = events.frame(Some(base), false).unwrap();
        assert_eq!(
            decode_frame(slow),
            (
                Some(base),
                latest,
                json!({"revision": 2, "queue": edited["queue"], "playlists":edited["playlists"], "player": {"position": 3}})
            )
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&events.full().json()).unwrap(),
            edited
        );
        assert_eq!(
            decode_frame(events.frame(None, false).unwrap().1),
            (None, latest, edited)
        );
        assert!(events.frame(Some(latest), false).is_none());
    }

    #[test]
    fn watch_coalescing_preserves_a_playlist_edit_and_a_reload_uses_the_same_wire_state() {
        let startup = Arc::new(Snapshot::startup(json!({"base_url":"http://lineup"})));
        let (tx, mut rx) = watch::channel(startup.clone());
        let mut events = SnapshotEvents::new(startup);
        let (base, full) = events.frame(None, false).unwrap();
        assert_eq!(
            decode_frame(full),
            (None, base, json!({"base_url":"http://lineup"}))
        );

        let mut lib = crate::library::Library::default();
        lib.playlists.push(crate::library::Playlist {
            key: "saved".into(),
            name: "Library".into(),
            items: Default::default(),
        });
        let fields = |position| json!({"base_url":"http://lineup","player":{"position":position}});
        let first = Arc::new(Snapshot::new(fields(0), &lib, &events.snapshot));
        tx.send_replace(first.clone());
        events.observe(rx.borrow_and_update().clone());
        let (ready, frame) = events.frame(Some(base), false).unwrap();
        assert_eq!(
            decode_frame(frame),
            (
                Some(base),
                ready,
                json!({
                    "player":{"position":0},"queue":[],
                    "playlists":[{"key":lib.active_playlist,"name":lib.playlists[0].name,"items":[]},
                                 {"key":"saved","name":"Library","items":[]}]
                })
            )
        );

        lib.playlists[1]
            .items
            .push(json!({"key":"clip","title":"A clip"}));
        let edit = Arc::new(Snapshot::new(fields(0), &lib, &first));
        tx.send_replace(edit.clone());
        tx.send_replace(Arc::new(Snapshot::new(fields(3), &lib, &edit)));
        events.observe(rx.borrow_and_update().clone());
        let (latest, frame) = events.frame(Some(ready), false).unwrap();
        assert_eq!(
            decode_frame(frame),
            (
                Some(ready),
                latest,
                json!({
                    "player":{"position":3},
                    "playlists":[{"key":lib.active_playlist,"name":lib.playlists[0].name,"items":[]},
                                 {"key":"saved","name":"Library","items":[{"key":"clip","title":"A clip"}]}]
                })
            )
        );

        let reload = serde_json::from_value(serde_json::to_value(&lib).unwrap()).unwrap();
        events.observe(Arc::new(Snapshot::new(
            fields(3),
            &reload,
            &Snapshot::default(),
        )));
        assert!(events.frame(Some(latest), false).is_none());
    }

    #[test]
    fn playlist_deltas_coalesce_content_changes_and_renames_without_repeating_the_queue() {
        use crate::library::{Library, Playlist};

        let mut lib = Library::default();
        lib.playlists[0].key = "a".into();
        lib.active_playlist = "a".into();
        for key in ["b", "c"] {
            lib.playlists.push(Playlist {
                key: key.into(),
                name: key.into(),
                items: vec![json!({"key":key})].into(),
            });
        }
        let snapshot = |lib: &Library, previous: &Snapshot| {
            Arc::new(Snapshot::new(
                json!({"active_playlist":lib.active_playlist}),
                lib,
                previous,
            ))
        };
        let mut events = SnapshotEvents::new(snapshot(&lib, &Snapshot::default()));
        let (base, _) = events.frame(None, true).unwrap();
        lib.playlists[1]
            .items
            .push(json!({"key":"cam","provider":"live","stream_url":"private"}));
        events.observe(snapshot(&lib, &events.snapshot));
        let (middle, _) = events.frame(Some(base), true).unwrap();
        lib.playlists.remove(0);
        lib.playlists[0].name = "new".into();
        events.observe(snapshot(&lib, &events.snapshot));
        let (last, fast) = events.frame(Some(middle), true).unwrap();
        assert_eq!(
            decode_frame(fast).2,
            json!({"playlist_delta":[
                {"key":"b","name":"new"},{"key":"c","name":"c"}
            ]})
        );
        let (_, slow) = events.frame(Some(base), true).unwrap();
        let delta = decode_frame(slow).2;
        assert_eq!(
            delta["playlist_delta"][0]["items"],
            json!([{"key":"b"},{"key":"cam","provider":"live"}])
        );
        let (_, legacy) = events.frame(Some(base), false).unwrap();
        assert_eq!(
            decode_frame(legacy).2["playlists"][1]["items"],
            json!([{"key":"c"}])
        );
        lib.active_playlist = "b".into();
        lib.queue = std::mem::take(&mut lib.playlists[0].items);
        lib.queue.push(json!({"key":"appended"}));
        events.observe(snapshot(&lib, &events.snapshot));
        let (_, active) = events.frame(Some(last), true).unwrap();
        let patch = decode_frame(active).2;
        assert_eq!(patch["queue"][2]["key"], "appended");
        assert_eq!(
            patch["playlist_delta"][0],
            json!({"key":"b","name":"new","items":null})
        );
    }

    #[test]
    fn null_is_a_patch_value_but_a_removed_field_requires_a_full_replacement() {
        let initial = Arc::new(Snapshot::startup(
            json!({"current": "entry", "message": "Ready"}),
        ));
        let mut events = SnapshotEvents::new(initial);
        let (base, _) = events.frame(None, false).unwrap();
        events.observe(Arc::new(Snapshot::startup(
            json!({"current": null, "message": "Ready"}),
        )));
        let (nullable, patch) = events.frame(Some(base), false).unwrap();
        assert_eq!(
            decode_frame(patch),
            (Some(base), nullable, json!({"current": null}))
        );
        events.observe(Arc::new(Snapshot::startup(json!({"current": null}))));
        events.observe(Arc::new(Snapshot::startup(json!({"current": "new"}))));
        let (latest, replacement) = events.frame(Some(nullable), false).unwrap();
        assert_eq!(
            decode_frame(replacement),
            (None, latest, json!({"current": "new"}))
        );
        // A watch can wake after a change was already reverted.
        events.observe(Arc::new(Snapshot::startup(json!({"current": "new"}))));
        assert!(events.frame(Some(latest), false).is_none());
    }

    #[test]
    fn authority_is_bound_to_the_listener_and_does_not_accept_credentials_or_bad_ports() {
        let hosts = AllowedHosts::new("[fd00::7]:8080".parse().unwrap(), Some("tv.local")).unwrap();
        for host in ["[fd00::7]:8080", "TV.local:8080"] {
            assert!(hosts.includes(&parse_authority(host).unwrap()));
        }
        for host in [
            "[fd00::8]:8080",
            "localhost:8080",
            "tv.local.bad:8080",
            "tv.local:8000",
            "tv.local",
            "somebody@tv.local:8080",
            "tv.local:70000",
            "tv.local:",
            "tv.local:8080/hello",
        ] {
            assert!(
                !parse_authority(host).is_some_and(|host| hosts.includes(&host)),
                "{host}"
            );
        }
        assert!(!same_authority(
            &parse_authority("tv.local:8080").unwrap(),
            &parse_authority("[fd00::7]:8080").unwrap()
        ));
    }

    #[test]
    fn device_names_are_exact_and_do_not_change_the_advertised_address() {
        let address: SocketAddr = "192.0.2.10:8081".parse().unwrap();
        let mut hosts = AllowedHosts::new(address, Some("Player.LAN.")).unwrap();
        hosts.device_names = device_names(
            address.ip(),
            "screen.home.arpa\n",
            "127.0.1.1 SCREEN.home screen localhost # screen.comment\n\
             192.0.2.10 screen.lan. screen.invalid_name\n\
             192.0.2.11 screen.other",
        );
        let accepts = |name| parse_authority(name).is_some_and(|a| hosts.includes(&a));
        for name in [
            "SCREEN:8081",
            "screen.home.arpa:8081",
            "screen.home.arpa.:8081",
            "screen.local:8081",
            "screen.home:8081",
            "screen.lan:8081",
            "player.lan:8081",
            "192.0.2.10:8081",
        ] {
            assert!(accepts(name), "{name}");
        }
        for name in [
            "screen.home.arpa.bad:8081",
            "screen.home.arpa..:8081",
            "screen.other:8081",
            "screen.comment:8081",
            "screen.invalid_name:8081",
            "localhost:8081",
            "screen:9090",
        ] {
            assert!(!accepts(name), "{name}");
        }
        assert_eq!(hosts.base_url(), "http://player.lan:8081");
        let kodi = hosts.with_port(9090);
        assert!(kodi.includes(&parse_authority("screen.home.arpa:9090").unwrap()));
        assert!(!kodi.includes(&parse_authority("screen.home.arpa:8081").unwrap()));
        assert!(!same_authority(
            &parse_authority("screen.home.arpa:8081").unwrap(),
            &parse_authority("screen:8081").unwrap()
        ));
    }

    #[test]
    fn unavailable_or_invalid_device_names_do_not_open_the_listener() {
        let address: SocketAddr = "192.0.2.10:8081".parse().unwrap();
        for name in [
            "",
            "(none)",
            "localhost.localdomain",
            "bad name",
            "10.0.0.1",
        ] {
            assert!(device_names(address.ip(), name, "").is_empty());
        }
        assert!(AllowedHosts::new(address, Some("*.home.arpa")).is_err());
        assert!(AllowedHosts::new(address, Some("screen.home.arpa..")).is_err());
        let local = AllowedHosts::new("127.0.0.1:8080".parse().unwrap(), None).unwrap();
        assert!(local.includes(&parse_authority("localhost:8080").unwrap()));
        assert!(!local.includes(&parse_authority("screen:8080").unwrap()));
    }

    #[test]
    fn remote_links_accept_only_playable_youtube_destinations() {
        let expected = "https://www.youtube.com/watch?v=abcdefghijk&t=42";
        for link in [
            "https://youtu.be/abcdefghijk?t=42",
            "plugin://plugin.video.youtube/play/?video_id=abcdefghijk&start=42",
            "plugin://plugin.video.youtube/?action=play_video&videoid=abcdefghijk&t=42",
        ] {
            let link = RemoteLink::parse(link).unwrap();
            assert_eq!(link.url, expected);
            assert!(!link.playlist);
        }
        for link in [
            "plugin://plugin.video.youtube/settings?video_id=abcdefghijk",
            "plugin://plugin.video.youtube/play/?video_id=abcdefghijk&videoid=abcdefghijk",
            "plugin://other/play/?video_id=abcdefghijk",
            "file:///etc/hosts",
            "http://127.0.0.1/stream",
            "https://youtube.com@other.example/watch?v=abcdefghijk",
        ] {
            assert!(RemoteLink::parse(link).is_none());
        }
    }

    #[test]
    fn browser_remote_commands_only_allow_tv_navigation() {
        for key in [
            "up",
            "down",
            "left",
            "right",
            "ok",
            "back",
            "menu",
            "channel_up",
            "channel_down",
        ] {
            let input = json!({"op":"remote", "key":key});
            let mut command: Command = serde_json::from_value(input.clone()).unwrap();
            assert!(command.validate(&Snapshot::default()).is_ok(), "{key}");
            assert_eq!(serde_json::to_value(command).unwrap(), input);
        }
        for key in ["power", "play", "UP", "ok ", ""] {
            let mut command: Command =
                serde_json::from_value(json!({"op":"remote", "key":key})).unwrap();
            assert!(command.validate(&Snapshot::default()).is_err(), "{key:?}");
        }
    }

    #[test]
    fn preload_rejects_streams_and_ambiguous_intent_before_dispatch() {
        let snapshot = Snapshot::default();
        for input in [
            json!({"op":"preload","playlist":"","url":"rtsp://192.168.1.2/stream"}),
            json!({"op":"preload","playlist":"","url":"https://example.com/stream.m3u8"}),
            json!({"op":"preload","playlist":"","url":"https://youtube.com/playlist?list=PLabcdefghij"}),
            json!({"op":"preload","playlist":"saved","key":"item","url":"https://youtu.be/abcd1234ABC"}),
            json!({"op":"preload","playlist":"bad key"}),
            json!({"op":"preload","playlist":"","key":""}),
        ] {
            let mut command: Command = serde_json::from_value(input.clone()).unwrap();
            assert!(command.validate(&snapshot).is_err(), "{input}");
        }
        let mut command: Command = serde_json::from_value(json!({
            "op":"preload","url":"https://youtu.be/abcd1234ABC?si=discard"
        }))
        .unwrap();
        assert!(matches!(command.validate(&snapshot), Ok(None)));
        let value = serde_json::to_value(command).unwrap();
        assert_eq!(value["playlist"], "");
        assert_eq!(value["url"], "https://www.youtube.com/watch?v=abcd1234ABC");
    }

    #[test]
    fn clip_edit_commands_require_typed_payloads_and_bounded_key_lists() {
        for input in [
            json!({"op":"copy","keys":["a"],"target":"saved"}),
            json!({"op":"copy","keys":["a","b"],"playlist":"saved","target":"queue"}),
            json!({"op":"copy","keys":["a","b"],"playlist":"saved","target":"other","move":true}),
            json!({"op":"remove_many","keys":["a","b"],"playlist":"saved"}),
            json!({"op":"reset_position","playlist":"saved","key":"a"}),
            json!({"op":"undo","token":"1234abcd"}),
            json!({"op":"redo","token":"1234abcd","steps":2}),
            json!({"op":"playlist_play","playlist":"","key":"a","restart":true}),
            json!({"op":"preload","playlist":""}),
            json!({"op":"preload","playlist":"saved","key":"clip"}),
            json!({"op":"playlist_options","playlist":"saved","repeat":"all","repeat_limit":2,"reshuffle":true}),
            json!({"op":"copy","keys":["a"],"target":"saved","move":true}),
            json!({"op":"copy","keys":["a"],"playlist":"saved","target":"queue","move":true}),
        ] {
            let mut command: Command = serde_json::from_value(input.clone()).unwrap();
            assert!(command.validate(&Snapshot::default()).is_ok(), "{input}");
            assert_eq!(serde_json::to_value(command).unwrap(), input);
        }
        for invalid in [
            json!({"op":"copy","keys":["a"]}),
            json!({"op":"copy","key":"a","keys":["a"],"target":"queue"}),
            json!({"op":"copy","keys":"a","target":"queue"}),
            json!({"op":"copy","keys":[17],"target":"queue"}),
            json!({"op":"copy","keys":["a"],"playlist":null,"target":"queue"}),
            json!({"op":"remove_many","keys":["a"]}),
            json!({"op":"remove_many","keys":["a"],"playlist":"saved","target":"queue"}),
            json!({"op":"reset_position","key":"a"}),
            json!({"op":"reset_position","playlist":"saved","key":null}),
            json!({"op":"preload","playlist":"saved","key":null}),
            json!({"op":"preload","playlist":"saved","url":null}),
            json!({"op":"undo"}),
            json!({"op":"undo","token":null}),
            json!({"op":"undo","token":42}),
        ] {
            assert!(
                serde_json::from_value::<Command>(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
        for invalid in [
            json!({"op":"copy","keys":[],"target":"queue"}),
            json!({"op":"undo","token":"abc","steps":0}),
            json!({"op":"copy","keys":["a"],"playlist":"saved","target":"saved","move":true}),
            json!({"op":"copy","keys":["a","bad key"],"target":"queue"}),
            json!({"op":"copy","keys":["a"],"target":""}),
            json!({"op":"copy","keys":["a"],"playlist":"","target":"queue"}),
            json!({"op":"remove_many","keys":["a"],"playlist":""}),
            json!({"op":"reset_position","playlist":"","key":"a"}),
            json!({"op":"reset_position","playlist":"saved","key":"bad key"}),
            json!({"op":"remove_many","keys":vec!["a"; LIMIT + 1],"playlist":"saved"}),
            json!({"op":"undo","token":""}),
        ] {
            let mut command: Command = serde_json::from_value(invalid.clone()).unwrap();
            assert!(command.validate(&Snapshot::default()).is_err(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn new_playlist_import_uses_trusted_cached_metadata_for_its_canonical_id() {
        let id = "PLImportCurator99";
        let cell = PLAYLIST_PREVIEWS.cell(id).unwrap();
        cell.get_or_init(|| async {
            CachedPreview {
                metadata: Some(PlaylistMetadata {
                    title: Some("Songs".into()),
                    author: Some("Curator".into()),
                    count: None,
                }),
                expires: Instant::now() + Duration::from_secs(60),
            }
        })
        .await;

        let url = format!("https://youtu.be/abcdefghijk?list={id}&t=20");
        assert!(
            serde_json::from_value::<Command>(json!({
                "op":"playlist_import", "url":url,
                "_playlist_title":"Fake playlist", "_playlist_owner":"Fake owner",
            }))
            .is_err()
        );
        let import = |url, name: Option<&str>| {
            serde_json::from_value::<Command>(json!({
                "op":"playlist_import", "url":url, "name":name,
            }))
            .unwrap()
        };
        let prepare = |mut command: Command| {
            assert!(command.validate(&Snapshot::default()).is_ok());
            let mut command = serde_json::to_value(command).unwrap();
            apply_cached_playlist_metadata(&mut command);
            command
        };

        let command = prepare(import(url.as_str(), None));
        assert_eq!(
            command["url"],
            format!("https://www.youtube.com/playlist?list={id}")
        );
        assert_eq!(command["_playlist_title"], "Songs");
        assert_eq!(command["_playlist_owner"], "Curator");

        let custom = prepare(import(url.as_str(), Some("Personal name")));
        assert_eq!(custom["name"], "Personal name");
        assert!(custom.get("_playlist_title").is_none());
        assert!(custom.get("_playlist_owner").is_none());

        let unknown = prepare(import(
            "https://www.youtube.com/playlist?list=PLUnknownImport77",
            None,
        ));
        assert!(unknown.get("_playlist_title").is_none());
        assert!(unknown.get("_playlist_owner").is_none());
        assert!(
            import("https://youtu.be/abcdefghijk", None)
                .validate(&Snapshot::default())
                .is_err()
        );
    }

    #[test]
    fn add_validates_typed_position_and_preserves_play_for_explicit_destinations() {
        let mut command: Command = serde_json::from_value(json!({
            "op":"add", "url":"https://youtu.be/abcdefghijk", "target":"favorites",
            "position":"next", "play":true,
        }))
        .unwrap();
        assert!(command.validate(&Snapshot::default()).is_ok());
        let value = serde_json::to_value(command).unwrap();
        assert_eq!(value["target"], "favorites");
        assert_eq!(value["position"], "next");
        assert_eq!(value["play"], true);
        let mut live: Command = serde_json::from_value(json!({
            "op":"add", "url":"rtsp://192.168.244.1/camera", "target":"saved", "position":"end",
        }))
        .unwrap();
        assert!(live.validate(&Snapshot::default()).is_ok());
        let value = serde_json::to_value(live).unwrap();
        assert_eq!(value["position"], "end");
        assert!(value.get("play").is_none());
        assert!(serde_json::from_value::<Command>(json!({
            "op":"add", "url":"https://youtu.be/abcdefghijk", "target":"saved", "position":"first",
        })).is_err());
    }

    #[test]
    fn move_validates_exactly_one_selection_and_requires_a_destination_and_revision() {
        for value in [
            json!({"op":"move","key":"a","before":"b","revision":8}),
            json!({"op":"move","keys":["z","a"],"before":null,"playlist":"favorites","revision":8}),
        ] {
            let mut command: Command = serde_json::from_value(value.clone()).unwrap();
            assert!(command.validate(&Snapshot::default()).is_ok());
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        for value in [
            json!({"op":"move","before":null,"revision":8}),
            json!({"op":"move","key":"a","keys":["b"],"before":null,"revision":8}),
            json!({"op":"move","keys":[],"before":"b","revision":8}),
            json!({"op":"move","keys":["a","a"],"before":"b","revision":8}),
            json!({"op":"move","keys":["a","bad key"],"before":null,"revision":8}),
        ] {
            let mut command: Command = serde_json::from_value(value).unwrap();
            assert!(command.validate(&Snapshot::default()).is_err());
        }
    }

    #[test]
    fn tv_power_accepts_only_explicit_targets() {
        for action in ["standby", "wake"] {
            let value = json!({"op":"tv_power","action":action});
            let mut command: Command = serde_json::from_value(value.clone()).unwrap();
            assert!(command.validate(&Snapshot::default()).is_ok());
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        for invalid in [
            json!({"op":"tv_power"}),
            json!({"op":"tv_power","action":null}),
            json!({"op":"tv_power","action":"toggle"}),
            json!({"op":"tv_power","action":"shutdown"}),
            json!({"op":"tv_power","action":"wake","target":"host"}),
        ] {
            assert!(serde_json::from_value::<Command>(invalid).is_err());
        }
    }

    #[test]
    fn only_typed_lan_commands_and_reported_audio_outputs_are_accepted() {
        for invalid in [
            json!({"op":"update"}),
            json!({"op":"pause","command":"run"}),
            json!({"op":"move","key":"one","revision":1}),
            json!({"op":"export","format":"json"}),
            json!({"op":"play","file":"a.mp4"}),
            json!({"op":"subtitle","key":"a","id":"en","path":"/tmp/subs.vtt"}),
            json!({"op":"audio_track","key":"a","url":"https://example.com"}),
            json!({"op":"settings","patch":{"tools":"/tmp"}}),
            json!({"op":"move","key":"one","before":null}),
        ] {
            assert!(serde_json::from_value::<Command>(invalid).is_err());
        }
        let device = Snapshot::from_json(json!({"device":{"audio_devices":[
            {"name":"HDMI · Panasonic-TV","id":"alsa/hdmi:CARD=vc4hdmi,DEV=0",
             "node":"/dev/snd/pcmC0D0p","status":"available (not opened)"},
            {"name":"Headphones","id":"alsa/default:CARD=Headphones",
             "node":"/dev/snd/pcmC1D0p","status":"available (not opened)"},
        ]}}));
        for (output, expected) in [
            ("auto", Some("auto")),
            (
                "alsa/hdmi:CARD=vc4hdmi,DEV=0",
                Some("alsa/hdmi:CARD=vc4hdmi,DEV=0"),
            ),
            (
                "alsa/default:CARD=Headphones",
                Some("alsa/default:CARD=Headphones"),
            ),
            ("HDMI · Panasonic-TV", None),
            ("alsa/hdmi:CARD=vc4hdmi,DEV=1", None),
            ("alsa/hw:0,0", None),
            ("alsa/file:/tmp/output", None),
        ] {
            let mut command: Command =
                serde_json::from_value(json!({"op":"settings","patch":{"audio_device":output}}))
                    .unwrap();
            let wire = command
                .validate(&device)
                .ok()
                .map(|_| serde_json::to_value(command).unwrap());
            assert_eq!(
                wire.as_ref()
                    .and_then(|v| v["patch"]["audio_device"].as_str()),
                expected,
                "{output}"
            );
        }
        let mut command: Command =
            serde_json::from_value(json!({"op":"add","url":"file:///tmp/sample","target":"queue"}))
                .unwrap();
        assert!(command.validate(&device).is_err());
    }

    #[tokio::test]
    async fn single_preview_uses_metadata_after_reply_without_delaying_add() {
        let id = "preview0001";
        let cell = PREVIEWS.cell(id).unwrap();
        let (ready, waiting) = oneshot::channel();
        let (finish, pending) = oneshot::channel();
        let lookup = tokio::spawn(async move {
            cell.get_or_init(|| async {
                ready.send(()).unwrap();
                pending.await.unwrap();
                CachedPreview {
                    metadata: Some(PreviewMetadata {
                        title: "Video title".into(),
                        channel: "Video author".into(),
                        thumbnail: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
                    }),
                    expires: Instant::now() + Duration::from_secs(60),
                }
            })
            .await;
        });
        waiting.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let (tx, mut commands) = mpsc::channel(1);
        let (_snapshots, rx) = watch::channel(Arc::new(Snapshot::default()));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(
                    hosts,
                    tx,
                    rx,
                    mpsc::channel(1).0,
                    Activity::default(),
                    Arc::default(),
                    crate::immich::Photos::default(),
                    KodiListeners::default(),
                )
                .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let command = |value: Value| {
            client
                .post(format!("{origin}/api/command"))
                .header("origin", &origin)
                .json(&value)
        };
        let request = command(json!({"op":"preview","url":format!("https://youtu.be/{id}?t=12")}));
        let preview = tokio::spawn(async move { request.send().await.unwrap() });
        let (value, reply) = tokio::time::timeout(Duration::from_secs(2), commands.recv())
            .await
            .unwrap()
            .unwrap();
        let PlaybackRequest::Command(value) = value else {
            panic!("expected preview")
        };
        assert_eq!(
            value["url"],
            format!("https://www.youtube.com/watch?v={id}&t=12")
        );
        let local = json!({"key":"preview","id":id,"title":id,"channel":"","start":12,"duration":0,"status":"queued"});
        reply.send(Ok(json!({"item":local}))).unwrap();

        let request =
            command(json!({"op":"add","url":format!("https://youtu.be/{id}"),"target":"queue"}));
        let add = tokio::spawn(async move { request.send().await.unwrap() });
        let (value, reply) = tokio::time::timeout(Duration::from_secs(2), commands.recv())
            .await
            .unwrap()
            .unwrap();
        let PlaybackRequest::Command(value) = value else {
            panic!("expected add")
        };
        assert_eq!(value["op"], "add");
        reply.send(Ok(json!({"key":"entry"}))).unwrap();
        assert_eq!(
            add.await.unwrap().json::<Value>().await.unwrap(),
            json!({"ok":true,"key":"entry"})
        );

        finish.send(()).unwrap();
        lookup.await.unwrap();
        let response = preview.await.unwrap();
        assert!(
            response.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("https://i.ytimg.com")
        );
        let item = response.json::<Value>().await.unwrap()["item"].clone();
        assert_eq!(
            item,
            json!({"key":"preview","id":id,"title":"Video title","channel":"Video author",
            "thumbnail":format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),"start":12,"duration":0,"status":"queued"})
        );

        let mut entry = local.clone();
        entry["key"] = json!("new-entry");
        entry["start"] = json!(0);
        assert!(apply_cached_preview_metadata(&mut entry));
        assert_eq!(entry["title"], "Video title");
        assert_eq!(entry["key"], "new-entry");
        assert_eq!(entry["start"], 0);
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_or_inapplicable_metadata_leaves_the_local_preview_unchanged() {
        let id = "preview0002";
        PREVIEWS
            .cell(id)
            .unwrap()
            .get_or_init(|| async {
                CachedPreview {
                    metadata: None,
                    expires: Instant::now() + Duration::from_secs(30),
                }
            })
            .await;
        let local = json!({"item":{"id":id,"title":id,"thumbnail":format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")}});
        let mut result = local.clone();
        enrich_preview(id, &mut result["item"]).await;
        assert_eq!(result, local);

        let known = json!({"id":"preview0003","title":"Saved title"});
        let mut item = known.clone();
        enrich_preview("preview0003", &mut item).await;
        assert_eq!(item, known);
        let mut item = local["item"].clone();
        enrich_preview("preview0003", &mut item).await;
        assert_eq!(item, local["item"]);
        let mut playlist: Command = serde_json::from_value(
            json!({"op":"preview","url":"https://www.youtube.com/playlist?list=PLabcdefghij"}),
        )
        .unwrap();
        assert!(
            playlist
                .validate(&Snapshot::default())
                .is_ok_and(|id| id.is_none())
        );
    }
}

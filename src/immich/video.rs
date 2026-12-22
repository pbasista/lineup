use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path, Request, State},
    routing::get,
};
use bytes::{Bytes, BytesMut};
use http::{HeaderMap, HeaderName, Method, Response, StatusCode, header};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, OnceCell, Semaphore},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    api::{self, Client},
    store::Store,
};

const CHUNK: u64 = 1024 * 1024;
const LEASE: Duration = Duration::from_secs(15 * 60);
const MAX_ROUTES: usize = 128;
const MAX_RESPONSES: usize = 8;
const MAX_FETCHES: usize = 3;

#[derive(Clone)]
pub(crate) struct Video {
    proxy: Arc<Proxy>,
    // Requests can hold the proxy through response preparation. Only owners
    // of the service keep the listener and upstream requests running.
    _owner: Arc<DropGuard>,
}

impl Default for Video {
    fn default() -> Self {
        let proxy = Arc::new(Proxy::default());
        let owner = Arc::new(proxy.shutdown.clone().drop_guard());
        Self {
            proxy,
            _owner: owner,
        }
    }
}

struct Proxy {
    sessions: Mutex<Sessions>,
    authority: OnceCell<String>,
    responses: Arc<Semaphore>,
    fetches: Semaphore,
    downloads: Semaphore,
    shutdown: CancellationToken,
}

impl Default for Proxy {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            authority: OnceCell::new(),
            responses: Arc::new(Semaphore::new(MAX_RESPONSES)),
            fetches: Semaphore::new(MAX_FETCHES),
            downloads: Semaphore::new(1),
            shutdown: CancellationToken::new(),
        }
    }
}

#[derive(Default)]
struct Sessions {
    assets: HashMap<String, Weak<Asset>>,
    routes: HashMap<String, Arc<Route>>,
}

impl Sessions {
    fn prune(&mut self) {
        self.routes
            .retain(|_, route| Arc::strong_count(route) > 1 || route.live());
        self.assets.retain(|_, asset| asset.strong_count() != 0);
    }

    fn asset(
        &mut self,
        client: Client,
        store: Store,
        id: &str,
        prefix: &str,
        revision: &str,
        shutdown: &CancellationToken,
    ) -> Arc<Asset> {
        if let Some(asset) = self.assets.get(prefix).and_then(Weak::upgrade) {
            return asset;
        }
        let asset = Arc::new(Asset {
            client,
            store,
            id: id.into(),
            prefix: format!("{prefix}video:"),
            revision: revision.into(),
            cancel: shutdown.child_token(),
            serial: AsyncMutex::new(()),
        });
        self.assets.insert(prefix.into(), Arc::downgrade(&asset));
        asset
    }
}

struct Route {
    asset: Arc<Asset>,
    pinned: bool,
    last: Mutex<Instant>,
}

impl Route {
    fn live(&self) -> bool {
        self.last.lock().unwrap().elapsed() < LEASE
    }

    fn touch(&self) {
        *self.last.lock().unwrap() = Instant::now();
    }
}

fn identity(asset: &Value) -> Result<(&str, &str)> {
    let id = asset["id"].as_str().filter(|id| api::valid_id(id));
    ensure!(
        asset["type"] == "video" && id.is_some(),
        "Invalid Immich video"
    );
    Ok((id.unwrap(), asset["revision"].as_str().unwrap_or_default()))
}

impl Video {
    pub(crate) async fn url(
        &self,
        client: Client,
        store: Store,
        asset: &Value,
        prefix: &str,
        pinned: bool,
    ) -> Result<String> {
        let (id, revision) = identity(asset)?;
        let authority = self
            .proxy
            .authority
            .get_or_try_init(|| async {
                let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
                let address = listener.local_addr()?.to_string();
                let routes = Router::new()
                    .route("/video/{handle}", get(serve))
                    .with_state(Arc::downgrade(&self.proxy));
                let shutdown = self.proxy.shutdown.clone();
                tokio::spawn(async move {
                    let _ = axum::serve(listener, routes)
                        .with_graceful_shutdown(shutdown.cancelled_owned())
                        .await;
                });
                Ok::<_, io::Error>(address)
            })
            .await?;
        let mut sessions = self.proxy.sessions.lock().unwrap();
        sessions.prune();
        let asset = sessions.asset(client, store, id, prefix, revision, &self.proxy.shutdown);
        if let Some((handle, route)) = sessions
            .routes
            .iter()
            .find(|(_, route)| Arc::ptr_eq(&route.asset, &asset) && route.pinned == pinned)
        {
            route.touch();
            return Ok(format!("http://{authority}/video/{handle}"));
        }
        if sessions.routes.len() == MAX_ROUTES {
            let oldest = sessions
                .routes
                .iter()
                .filter(|(_, route)| Arc::strong_count(route) == 1)
                .min_by_key(|(_, route)| *route.last.lock().unwrap())
                .map(|(handle, _)| handle.clone());
            let Some(oldest) = oldest else {
                anyhow::bail!("Too many active Immich video links");
            };
            sessions.routes.remove(&oldest);
        }
        let handle = format!("{:032x}", rand::rng().random::<u128>());
        let url = format!("http://{authority}/video/{handle}");
        sessions.routes.insert(
            handle,
            Arc::new(Route {
                asset,
                pinned,
                last: Mutex::new(Instant::now()),
            }),
        );
        Ok(url)
    }

    pub(crate) async fn clear(&self) {
        self.clear_prefix("").await;
    }

    pub(crate) async fn clear_prefix(&self, prefix: &str) {
        let assets = {
            let mut sessions = self.proxy.sessions.lock().unwrap();
            let mut revoked = Vec::new();
            sessions.assets.retain(|key, weak| {
                if !key.starts_with(prefix) {
                    return true;
                }
                if let Some(asset) = weak.upgrade() {
                    asset.cancel.cancel();
                    revoked.push(asset);
                }
                false
            });
            sessions
                .routes
                .retain(|_, route| !route.asset.cancel.is_cancelled());
            revoked
        };
        // A canceled operation drops its lock before returning. Mutations already
        // submitted to Store are ordered before the caller's subsequent purge.
        for asset in assets {
            let _guard = asset.serial.lock().await;
        }
    }

    pub(crate) async fn download(
        &self,
        client: Client,
        store: Store,
        asset: &Value,
        prefix: &str,
    ) -> Result<()> {
        let (id, revision) = identity(asset)?;
        let asset = {
            let mut sessions = self.proxy.sessions.lock().unwrap();
            sessions.prune();
            sessions.asset(client, store, id, prefix, revision, &self.proxy.shutdown)
        };
        let _download = asset
            .until_revoked(async {
                self.proxy
                    .downloads
                    .acquire()
                    .await
                    .map_err(|_| Failure::Revoked)
            })
            .await
            .map_err(Failure::error)?;
        let result = match asset.download(&self.proxy).await {
            Err(Failure::Changed) => asset.download(&self.proxy).await,
            result => result,
        };
        result.map_err(Failure::error)
    }
}

struct Asset {
    client: Client,
    store: Store,
    id: String,
    prefix: String,
    revision: String,
    cancel: CancellationToken,
    serial: AsyncMutex<()>,
}

impl Asset {
    async fn until_revoked<T>(&self, work: impl Future<Output = VResult<T>>) -> VResult<T> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Failure::Revoked),
            result = work => result,
        }
    }

    async fn run<T>(&self, proxy: &Proxy, work: impl Future<Output = VResult<T>>) -> VResult<T> {
        self.until_revoked(async {
            let _serial = self.serial.lock().await;
            let _slot = proxy
                .fetches
                .acquire()
                .await
                .map_err(|_| Failure::Revoked)?;
            work.await
        })
        .await
    }

    async fn download(&self, proxy: &Proxy) -> VResult<()> {
        let opened = self
            .run(proxy, async {
                self.store
                    .pin_prefix(&self.prefix, true)
                    .await
                    .map_err(|_| Failure::Storage)?;
                self.open(true, true).await
            })
            .await?;
        let Opened::Seekable { media, first } = opened else {
            return Err(Failure::NotCacheable);
        };
        let mut start = if first.is_some() { CHUNK } else { 0 };
        drop(first);
        while start < media.layout.total {
            let span = Span::chunk(start, media.layout.total);
            self.run(proxy, async {
                if !self
                    .store
                    .contains(&self.chunk_key(&media.layout, span))
                    .await
                    .map_err(|_| Failure::Storage)?
                {
                    self.piece(&media, span, true, true).await?;
                }
                Ok(())
            })
            .await?;
            start = span.end;
        }
        Ok(())
    }

    fn meta_key(&self) -> String {
        format!("{}meta", self.prefix)
    }

    fn chunk_key(&self, layout: &Layout, span: Span) -> String {
        format!(
            "{}{}:{}:{}",
            self.prefix,
            layout.total,
            layout.version,
            span.start / CHUNK
        )
    }

    async fn cached_layout(&self) -> Option<Layout> {
        let bytes = self.store.get(&self.meta_key()).await.ok()??;
        serde_json::from_slice::<Layout>(&bytes)
            .ok()
            .filter(Layout::valid)
    }

    async fn remember(
        &self,
        media: &Media,
        span: Span,
        bytes: Bytes,
        pinned: bool,
        required: bool,
    ) -> VResult<()> {
        if !media.retain {
            return if required {
                Err(Failure::NotCacheable)
            } else {
                Ok(())
            };
        }
        let layout = &media.layout;
        let existing = self.cached_layout().await;
        if existing.as_ref().is_some_and(|existing| existing != layout) {
            return Err(Failure::Changed);
        }
        let result = async {
            if existing.is_none() {
                // Without a layout the remaining chunks belong to an unknown revision.
                self.store.remove_prefix(&self.prefix).await?;
                self.store
                    .put(&self.meta_key(), serde_json::to_vec(layout)?.into(), pinned)
                    .await?;
            }
            self.store
                .put(&self.chunk_key(layout, span), bytes, pinned)
                .await
        }
        .await;
        if required {
            result.map_err(|_| Failure::Storage)
        } else {
            Ok(())
        }
    }

    async fn open(&self, pinned: bool, required: bool) -> VResult<Opened> {
        if let Some(layout) = self.cached_layout().await {
            return Ok(Opened::Seekable {
                media: Media {
                    layout,
                    retain: true,
                },
                first: None,
            });
        }
        let (media, response, span) = match self
            .fetch(Span {
                start: 0,
                end: CHUNK,
            })
            .await?
        {
            Fetched::Segment {
                media,
                response,
                span,
            } => (media, response, span),
            Fetched::Sequential(whole) => return Ok(Opened::Sequential(whole)),
        };
        let first = collect(response, span.len()).await?;
        if media.retain {
            self.remember(&media, span, first.clone(), pinned, required)
                .await?;
        } else {
            // no-store (or no reliable version): don't leave an earlier layout's
            // orphaned chunks on disk or report the new representation offline.
            let _ = self.store.remove_prefix(&self.prefix).await;
            if required {
                return Err(Failure::NotCacheable);
            }
        }
        Ok(Opened::Seekable {
            media,
            first: Some(first),
        })
    }

    async fn piece(
        &self,
        expected: &Media,
        span: Span,
        pinned: bool,
        required: bool,
    ) -> VResult<Bytes> {
        if expected.retain
            && !required
            && let Ok(Some(bytes)) = self
                .store
                .get(&self.chunk_key(&expected.layout, span))
                .await
            && bytes.len() as u64 == span.len()
        {
            return Ok(bytes);
        }
        let (media, response, actual) = match self.fetch(span).await {
            Ok(Fetched::Segment {
                media,
                response,
                span,
            }) => (media, response, span),
            Ok(Fetched::Sequential(_)) | Err(Failure::Unsatisfied) => {
                self.invalidate(expected).await?;
                return Err(Failure::Changed);
            }
            Err(failure @ (Failure::Forbidden | Failure::Missing)) => {
                self.invalidate(expected).await?;
                return Err(failure);
            }
            Err(failure) => return Err(failure),
        };
        if media.layout != expected.layout || (expected.retain && !media.retain) || span != actual {
            self.invalidate(expected).await?;
            return Err(Failure::Changed);
        }
        let bytes = collect(response, span.len()).await?;
        if media.retain && expected.retain {
            self.remember(&media, span, bytes.clone(), pinned, required)
                .await?;
        }
        Ok(bytes)
    }

    async fn invalidate(&self, expected: &Media) -> VResult<()> {
        if expected.retain && self.cached_layout().await.as_ref() == Some(&expected.layout) {
            self.store
                .remove_prefix(&self.prefix)
                .await
                .map_err(|_| Failure::Storage)?;
        }
        Ok(())
    }

    async fn fetch(&self, requested: Span) -> VResult<Fetched> {
        let range = format!("bytes={}-{}", requested.start, requested.end - 1);
        let response = self
            .client
            .video(&self.id, Some(&range))
            .await
            .map_err(|_| Failure::Upstream)?;
        match response.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Failure::Forbidden),
            StatusCode::NOT_FOUND | StatusCode::GONE => return Err(Failure::Missing),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                return Err(Failure::Busy);
            }
            StatusCode::RANGE_NOT_SATISFIABLE => return Err(Failure::Unsatisfied),
            _ => return Err(Failure::Upstream),
        }
        let headers = response.headers();
        let kind = mime(headers)?;
        let length = length(headers)?;
        let content_range = single(headers, header::CONTENT_RANGE)?;
        let (total, span) = if response.status() == StatusCode::PARTIAL_CONTENT {
            let (total, span) =
                response_span(content_range.ok_or(Failure::Invalid)?, requested, length)?;
            (total, span)
        } else {
            if content_range.is_some() {
                return Err(Failure::Invalid);
            }
            match length {
                // A short whole response is one independently verifiable segment.
                Some(total) if requested.start == 0 && total <= requested.end => (
                    total,
                    Span {
                        start: 0,
                        end: total,
                    },
                ),
                _ => {
                    return Ok(Fetched::Sequential(Sequential {
                        response,
                        length,
                        mime: kind,
                    }));
                }
            }
        };
        let media = media(headers, &self.revision, total, kind)?;
        Ok(Fetched::Segment {
            media,
            response,
            span,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Span {
    start: u64,
    end: u64,
}

impl Span {
    fn chunk(at: u64, total: u64) -> Self {
        let start = at / CHUNK * CHUNK;
        Self {
            start,
            end: (start + CHUNK).min(total),
        }
    }

    fn len(self) -> u64 {
        self.end - self.start
    }
}

fn number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn range_span(range: &str, total: u64) -> Option<Span> {
    let (unit, pair) = range.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (start, end) = pair.split_once('-')?;
    if start.is_empty() {
        let suffix = number(end)?;
        return (suffix != 0).then_some(Span {
            start: total.saturating_sub(suffix),
            end: total,
        });
    }
    let start = number(start)?;
    let end = if end.is_empty() {
        total
    } else {
        number(end)?.min(total - 1) + 1
    };
    (start < end).then_some(Span { start, end })
}

fn response_span(text: &str, requested: Span, length: Option<u64>) -> VResult<(u64, Span)> {
    let parsed = || {
        let (unit, range) = text.split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (pair, total) = range.split_once('/')?;
        let total = number(total)?;
        let (start, end) = pair.split_once('-')?;
        let span = Span {
            start: number(start)?,
            end: number(end)?.checked_add(1)?,
        };
        (total <= i64::MAX as u64
            && span.start < span.end
            && span.start == requested.start
            && span.end == requested.end.min(total)
            && length.is_none_or(|length| length == span.len()))
        .then_some((total, span))
    };
    parsed().ok_or(Failure::Invalid)
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Layout {
    total: u64,
    version: String,
    mime: String,
}

impl Layout {
    fn valid(&self) -> bool {
        (1..=i64::MAX as u64).contains(&self.total)
            && self.version.len() == 64
            && self.version.bytes().all(|b| b.is_ascii_hexdigit())
            && video_mime(&self.mime)
    }
}

struct Media {
    layout: Layout,
    retain: bool,
}

enum Opened {
    Seekable { media: Media, first: Option<Bytes> },
    Sequential(Sequential),
}

enum Fetched {
    Segment {
        media: Media,
        response: reqwest::Response,
        span: Span,
    },
    Sequential(Sequential),
}

struct Sequential {
    response: reqwest::Response,
    length: Option<u64>,
    mime: String,
}

enum Prepared {
    Seekable {
        media: Media,
        wanted: Span,
        partial: bool,
        first: Option<Bytes>,
    },
    Sequential(Sequential),
    Unsatisfiable(u64),
}

async fn prepare(
    route: &Route,
    proxy: &Proxy,
    requested: VResult<Option<&str>>,
    head: bool,
) -> VResult<Prepared> {
    let (media, first) = match route
        .asset
        .run(proxy, route.asset.open(route.pinned, false))
        .await?
    {
        Opened::Seekable { media, first } => (media, first),
        Opened::Sequential(whole) => return Ok(Prepared::Sequential(whole)),
    };
    let total = media.layout.total;
    let (wanted, partial) = match requested {
        Ok(None) => (
            Span {
                start: 0,
                end: total,
            },
            false,
        ),
        Ok(Some(range)) => {
            let Some(span) = range_span(range, total) else {
                return Ok(Prepared::Unsatisfiable(total));
            };
            (span, true)
        }
        Err(_) => return Ok(Prepared::Unsatisfiable(total)),
    };
    let first = if head {
        None
    } else {
        let span = Span::chunk(wanted.start, total);
        Some(match first.filter(|_| span.start == 0) {
            Some(bytes) => bytes,
            None => {
                route
                    .asset
                    .run(proxy, route.asset.piece(&media, span, route.pinned, false))
                    .await?
            }
        })
    };
    Ok(Prepared::Seekable {
        media,
        wanted,
        partial,
        first,
    })
}

fn single(headers: &HeaderMap, name: HeaderName) -> VResult<Option<&str>> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|value| value.to_str().map_err(|_| Failure::Invalid))
        .transpose()?;
    if values.next().is_some() {
        return Err(Failure::Invalid);
    }
    Ok(value)
}

fn length(headers: &HeaderMap) -> VResult<Option<u64>> {
    if single(headers, header::CONTENT_ENCODING)?
        .is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
    {
        return Err(Failure::Invalid);
    }
    single(headers, header::CONTENT_LENGTH)?
        .map(|s| {
            number(s)
                .filter(|n| (1..=i64::MAX as u64).contains(n))
                .ok_or(Failure::Invalid)
        })
        .transpose()
}

fn video_mime(mime: &str) -> bool {
    (mime.starts_with("video/")
        && mime.len() <= 80
        && mime.len() > "video/".len()
        && mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'+')))
        || matches!(mime, "application/octet-stream" | "application/mp4")
}

fn mime(headers: &HeaderMap) -> VResult<String> {
    let value = single(headers, header::CONTENT_TYPE)?.unwrap_or("application/octet-stream");
    let value = value.split(';').next().unwrap().trim().to_ascii_lowercase();
    if !video_mime(&value) {
        return Err(Failure::Invalid);
    }
    Ok(value)
}

fn entity_tag(tag: &str) -> bool {
    let tag = tag.strip_prefix("W/").unwrap_or(tag);
    (2..=512).contains(&tag.len())
        && tag.starts_with('"')
        && tag.ends_with('"')
        && tag[1..tag.len() - 1]
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
}

fn media(headers: &HeaderMap, revision: &str, total: u64, mime: String) -> VResult<Media> {
    let etag = single(headers, header::ETAG)?.filter(|s| entity_tag(s));
    let modified =
        single(headers, header::LAST_MODIFIED)?.filter(|s| !s.is_empty() && s.len() <= 128);
    let no_reuse = headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().ok().is_none_or(|value| {
            value.split(',').any(|directive| {
                let name = directive.split('=').next().unwrap().trim();
                ["no-store", "no-cache", "must-revalidate"]
                    .iter()
                    .any(|d| name.eq_ignore_ascii_case(d))
            })
        })
    });
    let strong = etag.is_some_and(|s| !s.starts_with("W/"));
    // Immich can use weak ETags; they're change hints, never sent as If-Range.
    // For those, bind resumable chunks to the asset revision and representation
    // size as well as the available response validators.
    let mut hash = Sha256::new();
    for value in [
        revision,
        etag.unwrap_or_default(),
        if strong {
            ""
        } else {
            modified.unwrap_or_default()
        },
    ] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    let version = format!("{:x}", hash.finalize());
    Ok(Media {
        layout: Layout {
            total,
            mime,
            version,
        },
        retain: !no_reuse && (strong || !revision.is_empty()),
    })
}

async fn collect(mut response: reqwest::Response, expected: u64) -> VResult<Bytes> {
    let mut first = loop {
        let bytes = response
            .chunk()
            .await
            .map_err(|_| Failure::Upstream)?
            .ok_or(Failure::Invalid)?;
        if !bytes.is_empty() {
            break bytes;
        }
    };
    if first.len() as u64 > expected {
        return Err(Failure::Invalid);
    }
    let mut data = None;
    while let Some(bytes) = response.chunk().await.map_err(|_| Failure::Upstream)? {
        if bytes.is_empty() {
            continue;
        }
        let len = data.as_ref().map_or(first.len(), BytesMut::len);
        if len as u64 + bytes.len() as u64 > expected {
            return Err(Failure::Invalid);
        }
        let data = data.get_or_insert_with(|| {
            let mut data = BytesMut::with_capacity(expected as usize);
            data.extend_from_slice(&std::mem::take(&mut first));
            data
        });
        data.extend_from_slice(&bytes);
    }
    let data = data.map_or(first, BytesMut::freeze);
    if data.len() as u64 != expected {
        return Err(Failure::Invalid);
    }
    Ok(data)
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Failure {
    Revoked,
    Forbidden,
    Missing,
    Busy,
    Unsatisfied,
    Upstream,
    Invalid,
    Changed,
    Storage,
    NotCacheable,
}

type VResult<T> = std::result::Result<T, Failure>;

impl std::fmt::Display for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Revoked => "Immich video access was revoked",
            Self::Forbidden => "Immich denied video access",
            Self::Missing => "Immich video is no longer available",
            Self::Busy => "Immich video server is busy",
            Self::Upstream => "Immich video server is unavailable",
            Self::Invalid | Self::Unsatisfied => "Immich returned an invalid video response",
            Self::Changed => "Immich video changed during transfer; retry the video",
            Self::Storage => "Could not save Immich video in the media cache",
            Self::NotCacheable => "Immich did not provide a cacheable video representation",
        })
    }
}

impl std::error::Error for Failure {}

impl Failure {
    fn error(self) -> anyhow::Error {
        self.into()
    }

    fn status(self) -> StatusCode {
        match self {
            Self::Revoked | Self::Missing => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Busy => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::BAD_GATEWAY,
        }
    }

    fn io(self) -> io::Error {
        io::Error::other(self)
    }
}

fn reply(status: StatusCode) -> http::response::Builder {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header("cross-origin-resource-policy", "same-origin")
}

fn failure(status: StatusCode) -> Response<Body> {
    reply(status).body(Body::empty()).unwrap()
}

async fn serve(
    State(proxy): State<Weak<Proxy>>,
    Path(handle): Path<String>,
    req: Request,
) -> Response<Body> {
    let Some(proxy) = proxy.upgrade() else {
        return failure(StatusCode::NOT_FOUND);
    };
    if req.uri().query().is_some()
        || req.uri().authority().is_some()
        || req.headers().contains_key(header::ORIGIN)
        || req.headers().contains_key("sec-fetch-site")
        || single(req.headers(), header::HOST).ok().flatten()
            != proxy.authority.get().map(String::as_str)
    {
        return failure(StatusCode::NOT_FOUND);
    }
    let route = {
        let mut sessions = proxy.sessions.lock().unwrap();
        sessions.prune();
        sessions.routes.get(&handle).cloned()
    };
    let Some(route) = route else {
        return failure(StatusCode::NOT_FOUND);
    };
    let Ok(permit) = proxy.responses.clone().try_acquire_owned() else {
        return failure(StatusCode::SERVICE_UNAVAILABLE);
    };
    route.touch();
    let head = req.method() == Method::HEAD;
    let requested = if req.headers().contains_key(header::IF_RANGE) {
        // This proxy advertises no validator; an If-Range is not a match.
        Ok(None)
    } else {
        single(req.headers(), header::RANGE)
    };
    let prepared = match prepare(&route, &proxy, requested, head).await {
        // An upstream rendition change invalidated the cache. Restart once
        // before committing response headers, but never mix bytes in a body.
        Err(Failure::Changed) => prepare(&route, &proxy, requested, head).await,
        result => result,
    };
    let (media, wanted, partial, first) = match prepared {
        Err(err) => return failure(err.status()),
        Ok(Prepared::Seekable {
            media,
            wanted,
            partial,
            first,
        }) => (media, wanted, partial, first),
        Ok(Prepared::Unsatisfiable(total)) => {
            return reply(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .unwrap();
        }
        Ok(Prepared::Sequential(Sequential {
            response,
            length,
            mime,
        })) => {
            let mut builder = reply(StatusCode::OK).header(header::CONTENT_TYPE, mime);
            if let Some(length) = length {
                builder = builder.header(header::CONTENT_LENGTH, length);
            }
            if head {
                return builder.body(Body::empty()).unwrap();
            }
            let stream = async_stream::stream! {
                let _permit = permit;
                let mut response = response;
                let mut sent = 0;
                loop {
                    match route.asset.until_revoked(async { response.chunk().await.map_err(|_| Failure::Upstream) }).await {
                        Ok(Some(bytes)) if length.is_none_or(|len| bytes.len() as u64 <= len - sent) => {
                            sent += bytes.len() as u64;
                            route.touch();
                            yield Ok(bytes);
                        }
                        Ok(None) if length.is_none_or(|len| len == sent) => break,
                        result => { yield Err(result.err().unwrap_or(Failure::Invalid).io()); break; }
                    }
                }
            };
            return builder.body(Body::from_stream(stream)).unwrap();
        }
    };
    let total = media.layout.total;
    let mut builder = reply(if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    })
    .header(header::ACCEPT_RANGES, "bytes")
    .header(header::CONTENT_LENGTH, wanted.len())
    .header(header::CONTENT_TYPE, media.layout.mime.as_str());
    if partial {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{total}", wanted.start, wanted.end - 1),
        );
    }
    let Some(bytes) = first else {
        return builder.body(Body::empty()).unwrap();
    };
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut span = Span::chunk(wanted.start, total);
        let mut bytes = bytes;
        loop {
            if route.asset.cancel.is_cancelled() { yield Err(Failure::Revoked.io()); break; }
            route.touch();
            let slice = bytes.slice((wanted.start.max(span.start) - span.start) as usize..(wanted.end.min(span.end) - span.start) as usize);
            drop(bytes);
            yield Ok(slice);
            if span.end >= wanted.end { break; }
            span = Span::chunk(span.end, total);
            bytes = match route.asset.run(&proxy, route.asset.piece(&media, span, route.pinned, false)).await {
                Ok(bytes) => bytes,
                Err(err) => { yield Err(err.io()); break; }
            };
        }
    };
    builder.body(Body::from_stream(stream)).unwrap()
}

pub(crate) fn status(keys: &HashSet<String>, prefix: &str) -> &'static str {
    let video = format!("{prefix}video:");
    let meta = format!("{video}meta");
    let mut family = None;
    let mut chunks = 0;
    for key in keys {
        let Some((layout, chunk)) = key.strip_prefix(&video).and_then(|s| s.rsplit_once(':'))
        else {
            continue;
        };
        let Some(total) = layout.split_once(':').and_then(|(total, _)| number(total)) else {
            continue;
        };
        let count = total.div_ceil(CHUNK);
        if !number(chunk).is_some_and(|index| index < count) {
            continue;
        }
        if family.is_some_and(|(current, _)| current != layout) {
            return "partial";
        }
        family = Some((layout, count));
        chunks += 1;
    }
    if chunks == 0 {
        "none"
    } else if family.is_some_and(|(_, count)| chunks == count) && keys.contains(&meta) {
        "full"
    } else {
        "partial"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        net::Ipv4Addr,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };

    const ID: &str = "00000000-0000-4000-8000-000000000001";
    const PREFIX: &str = "scope:album:video:rev:";
    const TOTAL: u64 = CHUNK + 4;

    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    enum Mode {
        #[default]
        Online,
        Replaced,
        Offline,
        NoStore,
        Blocked,
        Invalid,
    }

    #[derive(Default)]
    struct Origin {
        mode: Mutex<Mode>,
        hits: AtomicUsize,
        pending: tokio::sync::Notify,
    }

    async fn upstream(State(origin): State<Arc<Origin>>, req: Request) -> Response<Body> {
        origin.hits.fetch_add(1, Relaxed);
        if req.headers().get("x-api-key").and_then(|v| v.to_str().ok()) != Some("fixture-key") {
            return failure(StatusCode::FORBIDDEN);
        }
        let mode = *origin.mode.lock().unwrap();
        if mode == Mode::Offline {
            return failure(StatusCode::SERVICE_UNAVAILABLE);
        }
        if mode == Mode::Blocked {
            origin.pending.notify_one();
            std::future::pending::<()>().await;
        }
        let span = range_span(req.headers()[header::RANGE].to_str().unwrap(), TOTAL).unwrap();
        let byte = if mode == Mode::Replaced {
            b'b'
        } else if span.start == 0 {
            b'a'
        } else {
            b'z'
        };
        let start = span.start + u64::from(mode == Mode::Invalid);
        let mut reply = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "video/mp4")
            .header(header::CONTENT_LENGTH, span.len())
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{TOTAL}", span.end - 1),
            )
            .header(
                header::ETAG,
                if mode == Mode::Replaced {
                    "W/\"replacement\""
                } else {
                    "W/\"initial\""
                },
            );
        if mode == Mode::NoStore {
            reply = reply.header(header::CACHE_CONTROL, "private, no-store");
        }
        reply
            .body(Body::from(vec![byte; span.len() as usize]))
            .unwrap()
    }

    struct Fixture {
        origin: Arc<Origin>,
        client: Client,
        player: reqwest::Client,
        video: Video,
        store: Store,
        asset: Value,
        server: tokio::task::JoinHandle<io::Result<()>>,
        _tmp: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = Arc::new(Origin::default());
            let router = Router::new()
                .route("/api/assets/{id}/video/playback", get(upstream))
                .with_state(origin.clone());
            let server = tokio::spawn(async move { axum::serve(listener, router).await });
            let tmp = tempfile::tempdir().unwrap();
            let cache = crate::cache::Cache::open(tmp.path().join("cache"))
                .await
                .unwrap();
            cache.configure(20, 0).await;
            Self {
                origin,
                client: Client::connect(&format!("http://{addr}"), "fixture-key").unwrap(),
                player: reqwest::Client::builder().no_proxy().build().unwrap(),
                video: Video::default(),
                store: Store::new(cache),
                asset: json!({"id":ID,"type":"video","revision":"asset-revision"}),
                server,
                _tmp: tmp,
            }
        }

        async fn url(&self, prefix: &str) -> String {
            self.video
                .url(
                    self.client.clone(),
                    self.store.clone(),
                    &self.asset,
                    prefix,
                    false,
                )
                .await
                .unwrap()
        }

        async fn seek(&self, url: &str, range: &str) -> reqwest::Response {
            self.player
                .get(url)
                .header(header::RANGE, range)
                .send()
                .await
                .unwrap()
        }

        fn mode(&self, mode: Mode) {
            *self.origin.mode.lock().unwrap() = mode;
        }

        async fn status(&self) -> &'static str {
            status(&self.store.keys(PREFIX).await.unwrap(), PREFIX)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[tokio::test]
    async fn complete_download_supports_offline_seeks_and_revocation() {
        let fixture = Fixture::new().await;
        let url = fixture.url(PREFIX).await;
        let response = fixture.seek(&url, "bytes=0-1").await;
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"aa");
        assert_eq!(fixture.status().await, "partial");

        fixture
            .video
            .download(
                fixture.client.clone(),
                fixture.store.clone(),
                &fixture.asset,
                PREFIX,
            )
            .await
            .unwrap();
        assert_eq!(fixture.status().await, "full");
        let hits = fixture.origin.hits.load(Relaxed);
        fixture.mode(Mode::Offline);

        let response = fixture
            .seek(&url, &format!("bytes={}-{}", CHUNK - 2, CHUNK + 1))
            .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
            format!("bytes {}-{}/{TOTAL}", CHUNK - 2, CHUNK + 1)
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"aazz");
        assert_eq!(
            fixture
                .seek(&url, "bytes=-3")
                .await
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"zzz"
        );
        let head = fixture.player.head(&url).send().await.unwrap();
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
            TOTAL.to_string()
        );
        assert_eq!(
            fixture
                .seek(&url, &format!("bytes={TOTAL}-"))
                .await
                .status(),
            StatusCode::RANGE_NOT_SATISFIABLE
        );
        assert_eq!(fixture.origin.hits.load(Relaxed), hits);

        fixture.video.clear_prefix("scope:album:").await;
        assert_eq!(
            fixture.seek(&url, "bytes=0-1").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn changed_weak_etag_replaces_cached_rendition_before_playing() {
        let fixture = Fixture::new().await;
        let url = fixture.url(PREFIX).await;
        assert_eq!(
            fixture
                .seek(&url, "bytes=0-0")
                .await
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"a"
        );
        fixture.mode(Mode::Replaced);
        assert_eq!(
            fixture
                .seek(&url, "bytes=-4")
                .await
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"bbbb"
        );
        assert_eq!(
            fixture
                .seek(&url, "bytes=0-0")
                .await
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"b"
        );
        assert_eq!(fixture.status().await, "full");
    }

    #[tokio::test]
    async fn video_cache_rejects_bad_ranges_and_respects_no_store() {
        let fixture = Fixture::new().await;
        let url = fixture.url(PREFIX).await;
        fixture.mode(Mode::NoStore);
        assert_eq!(
            fixture
                .seek(&url, "bytes=-2")
                .await
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"zz"
        );
        assert_eq!(fixture.status().await, "none");
        assert!(
            fixture
                .video
                .download(
                    fixture.client.clone(),
                    fixture.store.clone(),
                    &fixture.asset,
                    PREFIX
                )
                .await
                .is_err()
        );

        fixture.mode(Mode::Invalid);
        assert_eq!(
            fixture.seek(&url, "bytes=-2").await.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(fixture.status().await, "none");
    }

    #[tokio::test]
    async fn dropping_video_service_cancels_pending_upstream_request() {
        let mut fixture = Fixture::new().await;
        let url = fixture.url(PREFIX).await;
        fixture.mode(Mode::Blocked);

        let pending = fixture.player.get(url).send();
        let video = &mut fixture.video;
        let received = &fixture.origin.pending;
        tokio::time::timeout(Duration::from_secs(2), async {
            let (response, ()) = tokio::join!(pending, async {
                received.notified().await;
                drop(std::mem::take(video));
            });
            assert!(!response.is_ok_and(|response| response.status().is_success()));
        })
        .await
        .expect("an upstream request kept the video service alive");
    }

    #[tokio::test]
    async fn selective_revocation_cancels_pending_upstream_request() {
        let fixture = Fixture::new().await;
        let url = fixture.url(PREFIX).await;
        let other = fixture.url("scope:other:video:rev:").await;
        fixture.mode(Mode::Blocked);
        let response = fixture.seek(&url, "bytes=0-0");
        let revoke = async {
            fixture.origin.pending.notified().await;
            fixture.video.clear_prefix("scope:album:").await;
        };
        let (response, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(response, revoke)
        })
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        fixture.mode(Mode::Online);
        assert_eq!(
            fixture
                .seek(&other, "bytes=0-0")
                .await
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"a"
        );
    }
}

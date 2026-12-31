//! The private media transport. Neither this listener nor the index accepts an upstream URL from a request.
mod completion;
mod flow;
mod origin;
mod seek;
mod store;
mod warm;

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path as RoutePath, State},
    routing::get,
};
use bytes::Bytes;
use flow::{End, Flight, Join, Read, Subscription};
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use origin::{Origin, Reply, Source, Upstream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    io,
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
pub(crate) use store::{Download, DownloadTrack, Kind};
use store::{Identity, Metrics, Revision, Snapshot, Store};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::{
        Notify, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore,
        mpsc::{self, error::TrySendError},
        oneshot,
    },
    task::JoinHandle,
};
use tokio_util::{
    io::ReaderStream,
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

use crate::startup::{RangeTiming, Transport};
use warm::{PREFIX_BUDGET, PREFIX_JOBS, Prefix, Staged};
pub(crate) use warm::{WarmStart, retryable_warm_error};

const GIB: u64 = 1 << 30;
const CHUNK: usize = 64 * 1024;
// Googlevideo can reject open-ended and large ranges on otherwise valid URLs.
const ORIGIN_CHUNK: u64 = 4 * 1024 * 1024;
const AUDIO_SEEK_PREFIX: u64 = 256 * 1024;
const BUDGET_STEP: u64 = 1024 * 1024;
const MAX_PHOTO_BYTES: usize = 64 * 1024 * 1024;
const HANDLE_AGE: Duration = Duration::from_secs(24 * 3600);
const MAX_HANDLES: usize = 64;
const COMPLETION_QUEUE: usize = 4;
const WRITE_SLACK: usize = 2 * 1024 * 1024;
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
// Accommodate a burst of 16 KiB TLS records without admitting arbitrarily many tiny buffers.
const WRITE_SLOTS: usize = WRITE_SLACK / (16 * 1024);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Span {
    start: u64,
    end: u64,
}

impl Span {
    fn whole(end: u64) -> Self {
        Self { start: 0, end }
    }
    fn len(self) -> u64 {
        self.end - self.start
    }
    fn intersect(self, other: Self) -> Option<Self> {
        let span = Self {
            start: self.start.max(other.start),
            end: self.end.min(other.end),
        };
        (span.start < span.end).then_some(span)
    }
}

#[derive(Clone, Copy, Debug)]
enum Range {
    From(u64, Option<u64>),
    Suffix(u64),
}

fn number(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

impl Range {
    fn parse(value: &str) -> Option<Self> {
        let (unit, args) = value.split_once('=')?;
        if !unit.eq_ignore_ascii_case("bytes") || args.len() > 41 {
            return None;
        }
        let (first, last) = args.split_once('-')?;
        if first.is_empty() {
            return Some(Self::Suffix(number(last)?));
        }
        let start = number(first)?;
        let end = if last.is_empty() {
            None
        } else {
            Some(number(last)?)
        };
        if end.is_some_and(|end| end < start) {
            return None;
        }
        Some(Self::From(start, end))
    }
    fn resolve(self, total: u64) -> Option<Span> {
        let span = match self {
            Self::From(start, last) => Span {
                start,
                end: last.map_or(total, |last| last.saturating_add(1).min(total)),
            },
            Self::Suffix(n) => Span {
                start: total.saturating_sub(n),
                end: total,
            },
        };
        (span.start < span.end).then_some(span)
    }
    fn requested(range: Option<Self>, total: u64) -> Option<Span> {
        range.map_or_else(|| Some(Span::whole(total)), |range| range.resolve(total))
    }

    fn exact(span: Span) -> Self {
        Self::From(span.start, Some(span.end - 1))
    }
    fn bounded(self) -> Self {
        let Self::From(start, last) = self else {
            unreachable!("media body needs an explicit start");
        };
        let cap = start.saturating_add(ORIGIN_CHUNK - 1);
        Self::From(start, Some(last.map_or(cap, |last| last.min(cap))))
    }
    fn header(self) -> String {
        match self {
            Self::From(start, None) => format!("bytes={start}-"),
            Self::From(start, Some(last)) => format!("bytes={start}-{last}"),
            Self::Suffix(n) => format!("bytes=-{n}"),
        }
    }
}

fn random_name() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn valid_photo_key(key: &str) -> bool {
    key.len() <= 512
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
}

#[derive(Clone)]
pub struct Cache(Arc<Inner>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Replay {
    Video,
    VideoFps,
    Audio,
    AudioScenes,
}

impl Replay {
    pub(crate) fn is_video(self) -> bool {
        matches!(self, Self::Video | Self::VideoFps)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Coverage {
    Full,
    Partial,
}

pub(crate) type CoverageMap = HashMap<String, Coverage>;

#[derive(PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DownloadKind {
    Audio,
    Video,
}

#[derive(PartialEq, Serialize)]
pub(crate) struct DownloadInfo {
    kind: DownloadKind,
    height: u64,
    fps: f64,
    bytes: u64,
    codec: String,
}

pub(crate) type DownloadMap = HashMap<String, DownloadInfo>;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DownloadMode {
    #[default]
    Media,
    Audio,
}

struct Inner {
    addr: SocketAddr,
    dir: PathBuf,
    origin: Origin,
    store: Mutex<Option<Arc<Mutex<Store>>>>,
    disk_tasks: TaskTracker,
    control: tokio::sync::Mutex<()>,
    photo_mutations: Arc<tokio::sync::Mutex<()>>,
    photo_reads: Arc<Semaphore>,
    sessions: Mutex<Sessions>,
    completion_ready: Arc<Notify>,
    repair_window: completion::RepairWindow,
    requests: Arc<Semaphore>,
    upstreams: Arc<Semaphore>,
    warming: Semaphore,
    prefix_memory: Arc<Semaphore>,
    prefix_jobs: Arc<Semaphore>,
    prefix_writes: Arc<Semaphore>,
    writers: Arc<Semaphore>,
    shutdown: CancellationToken,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[derive(Default)]
struct Sessions {
    handles: HashMap<String, Arc<Track>>,
    items: HashMap<String, ItemSession>,
    latest: Option<String>,
    completions: VecDeque<Completion>,
    completing: Option<(String, CancellationToken)>,
}

struct Completion {
    id: String,
    tracks: Vec<Arc<Track>>,
    finished: bool,
}

struct ItemSession {
    started: Instant,
    requested: bool,
    origin_rejected: CancellationToken,
    played: bool,
    finished: bool,
    status: &'static str,
    reason: &'static str,
}

struct Track {
    identity: Identity,
    source: Option<Source>,
    local: Option<Snapshot>,
    epoch: u64,
    transport: Option<TrackTransport>,
    released: CancellationToken,
    served_media: AtomicBool,
    pending_writes: AtomicUsize,
    writes_done: Notify,
    handshakes: Mutex<Handshakes>,
    next_exchange: AtomicU64,
    published: Arc<tokio::sync::Mutex<u64>>,
    observed: Mutex<Option<Observed>>,
    prefix: Mutex<Option<Staged>>,
    persist: bool,
    failure: Mutex<Option<CacheFault>>,
}

enum TrackTransport {
    Active(Transport),
    Staged {
        early: Transport,
        activated: OnceLock<Transport>,
    },
}

impl TrackTransport {
    fn current(&self) -> (&Transport, bool) {
        match self {
            Self::Active(transport) => (transport, false),
            Self::Staged { early, activated } => activated
                .get()
                .map_or((early, true), |transport| (transport, false)),
        }
    }
}

#[derive(Clone)]
struct Observed {
    revision: Revision,
    retain: bool,
}

impl Observed {
    fn validates(&self, revision: &Revision) -> bool {
        self.retain && self.revision.matches(revision)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CacheFault {
    WriterOverflow,
    WritersBusy,
    Disk,
    RetentionDenied,
    RevisionUnusable,
    Interrupted,
    InvalidResponse,
}

impl CacheFault {
    fn reason(self) -> &'static str {
        match self {
            Self::WriterOverflow => "Cache writer fell behind playback",
            Self::WritersBusy => "Cache writers are busy",
            Self::Disk => "Cache budget or disk write unavailable",
            Self::RetentionDenied => "Origin does not permit retaining this response",
            Self::RevisionUnusable => "Origin size changed or range has no strong validator",
            Self::Interrupted => "Origin interrupted the media response",
            Self::InvalidResponse => "Origin returned an invalid media response",
        }
    }
}

impl Track {
    fn new(
        identity: Identity,
        source: Option<Source>,
        local: Option<Snapshot>,
        epoch: u64,
    ) -> Self {
        Self {
            identity,
            source,
            local,
            epoch,
            transport: None,
            released: CancellationToken::new(),
            served_media: AtomicBool::new(false),
            pending_writes: AtomicUsize::new(0),
            writes_done: Notify::new(),
            handshakes: Default::default(),
            next_exchange: AtomicU64::new(1),
            published: Default::default(),
            observed: Default::default(),
            prefix: Default::default(),
            persist: true,
            failure: Default::default(),
        }
    }
    fn transport(&self) -> Option<&Transport> {
        self.transport.as_ref().map(|trace| trace.current().0)
    }

    fn range_timing(&self) -> Option<RangeTiming> {
        let (transport, staged) = self.transport.as_ref()?.current();
        // Staging borrows the preceding playback generation. Give this
        // trace a distinct label so its range IDs don't collide with that play.
        transport.range(match (self.identity.kind, staged) {
            (Kind::Audio, false) => "audio",
            (Kind::Video, false) => "video",
            (Kind::Combined, false) => "combined",
            (Kind::Audio, true) => "staged_audio",
            (Kind::Video, true) => "staged_video",
            (Kind::Combined, true) => "staged_combined",
        })
    }

    fn pending_write(self: &Arc<Self>) -> PendingWrite {
        self.pending_writes.fetch_add(1, Ordering::Relaxed);
        PendingWrite(self.clone())
    }

    fn size(&self) -> u64 {
        self.identity.track["size"].as_u64().unwrap_or_default()
    }
    fn fail(&self, reason: CacheFault) {
        *self.failure.lock().unwrap() = Some(reason);
    }
}

struct PendingWrite(Arc<Track>);

impl Drop for PendingWrite {
    fn drop(&mut self) {
        if self.0.pending_writes.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.writes_done.notify_waiters();
        }
    }
}

struct PlaybackPermit {
    _request: OwnedSemaphorePermit,
    // A scheduled writer may not exist yet, or a joined response may request
    // further gaps. Hold admission until the entire foreground body is dropped.
    _pending: PendingWrite,
}

impl Cache {
    pub async fn open(dir: PathBuf) -> Result<Self> {
        Self::open_inner(
            dir,
            Origin::new(
                #[cfg(test)]
                None,
            )?,
        )
        .await
    }

    async fn open_inner(dir: PathBuf, origin: Origin) -> Result<Self> {
        let store = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || Store::open(dir)
        })
        .await??;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let inner = Arc::new(Inner {
            addr,
            dir,
            origin,
            store: Mutex::new(Some(Arc::new(Mutex::new(store)))),
            disk_tasks: TaskTracker::new(),
            control: Default::default(),
            photo_mutations: Default::default(),
            photo_reads: Arc::new(Semaphore::new(4)),
            sessions: Default::default(),
            completion_ready: Arc::new(Notify::new()),
            repair_window: Default::default(),
            requests: Arc::new(Semaphore::new(16)),
            upstreams: Arc::new(Semaphore::new(12)),
            warming: Semaphore::new(1),
            prefix_memory: Arc::new(Semaphore::new(PREFIX_BUDGET)),
            prefix_jobs: Arc::new(Semaphore::new(PREFIX_JOBS)),
            prefix_writes: Arc::new(Semaphore::new(1)),
            writers: Arc::new(Semaphore::new(4)),
            shutdown: CancellationToken::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        });
        let router = Router::new()
            .route("/media/{handle}", get(proxy))
            .with_state(Arc::downgrade(&inner));
        let shutdown = inner.shutdown.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
        });
        tokio::spawn(Inner::run_completions(
            Arc::downgrade(&inner),
            inner.completion_ready.clone(),
            inner.shutdown.clone(),
        ));
        let weak = Arc::downgrade(&inner);
        let shutdown = inner.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! { _ = shutdown.cancelled() => break, _ = tokio::time::sleep(Duration::from_secs(30)) => {} }
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let cache = Self(inner);
                let old = cache
                    .0
                    .sessions
                    .lock()
                    .unwrap()
                    .items
                    .iter()
                    .filter(|(_, s)| s.started.elapsed() >= HANDLE_AGE)
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>();
                for id in old {
                    cache.release(&id).await;
                }
                let _ = cache
                    .0
                    .disk(|store| {
                        store.trim(0);
                    })
                    .await;
            }
        });
        Ok(Self(inner))
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _lock = self.0.control.lock().await;
        // Taking the store closes admission before canceling the transports. Existing
        // writers still own it while they flush any validator-backed prefix.
        let Some(store) = self.0.store.lock().unwrap().take() else {
            return Ok(());
        };
        self.0.shutdown.cancel();
        {
            let mut sessions = self.0.sessions.lock().unwrap();
            sessions.cancel_completions();
            *sessions = Sessions::default();
        }
        self.0.disk_tasks.close();
        self.0.disk_tasks.wait().await;
        tokio::task::spawn_blocking(move || store.lock().unwrap().release_all())
            .await
            .context("Could not close the media cache")
    }

    pub async fn configure(&self, percent: u64, gib: u64) {
        let _lock = self.0.control.lock().await;
        if percent == 0 && gib == 0 {
            self.0.sessions.lock().unwrap().discard_prepared();
        }
        let _ = self
            .0
            .disk(move |store| store.configure(percent, gib))
            .await;
    }

    pub async fn stats(&self) -> Value {
        self.stats_with(|store| (store.metrics(), ())).await.0
    }

    pub(crate) async fn stats_with_coverage(
        &self,
        ids: Arc<HashSet<String>>,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8> + Send + 'static,
    ) -> (Value, (CoverageMap, DownloadMap)) {
        self.stats_with(move |store| store.metrics_and_coverage(&ids, mode, priority))
            .await
    }

    pub(crate) async fn downloads(
        &self,
        ids: Vec<String>,
        mode: DownloadMode,
    ) -> Result<HashMap<String, Download>> {
        self.0.disk(move |store| store.downloads(ids, mode)).await
    }

    pub(crate) async fn export_file(&self, input_bytes: u64) -> Result<(std::fs::File, u64)> {
        self.0
            .blocking(move |store| Store::export_file(&store, input_bytes))
            .context("Media cache is closed")?
            .await
            .context("Could not prepare temporary media export")?
    }

    async fn stats_with<T: Default + Send + 'static>(
        &self,
        measure: impl FnOnce(&Store) -> (Metrics, T) + Send + 'static,
    ) -> (Value, T) {
        let (mut status, mut reason, tracks) = {
            let sessions = self.0.sessions.lock().unwrap();
            if let Some((id, session)) = sessions
                .latest
                .as_ref()
                .and_then(|id| Some((id, sessions.items.get(id)?)))
            {
                (
                    session.status,
                    session.reason,
                    if session.status == "Cached" {
                        Vec::new()
                    } else {
                        sessions
                            .handles
                            .values()
                            .filter(|t| t.identity.item == *id)
                            .cloned()
                            .collect()
                    },
                )
            } else {
                ("Streaming", "", Vec::new())
            }
        };
        let check_tracks = !tracks.is_empty();
        let Ok(((used, limit, free, entries), coverage, active, tracks)) = self
            .0
            .disk(move |store| {
                let (metrics, coverage) = measure(store);
                let active = check_tracks.then(|| {
                    let mut available = false;
                    let mut complete = true;
                    for track in &tracks {
                        let stored;
                        let snapshot = match &track.local {
                            Some(snapshot) => Some(snapshot),
                            None => {
                                stored = store.find(&track.identity.key);
                                stored.as_ref()
                            }
                        };
                        available |= snapshot.is_some();
                        complete &=
                            snapshot.is_some_and(|s| s.ranges == [Span::whole(s.revision.total)]);
                    }
                    (available, complete)
                });
                (metrics, coverage, active, tracks)
            })
            .await
        else {
            return (
                json!({"location":self.0.dir,"status":"Streaming","reason":"Cache unavailable"}),
                T::default(),
            );
        };
        if let Some((available, complete)) = active {
            if available {
                status = "Partially cached";
            }
            if complete && reason.is_empty() {
                status = "Cached";
            }
        }
        if status != "Cached"
            && let Some(failure) = tracks
                .iter()
                .filter_map(|t| *t.failure.lock().unwrap())
                .max()
        {
            reason = failure.reason();
        }
        (
            json!({"used":used,"limit":limit,"free":free,"entries":entries,"location":self.0.dir,
                "hits":self.0.hits.load(Ordering::Relaxed),"misses":self.0.misses.load(Ordering::Relaxed),"status":status,"reason":reason}),
            coverage,
        )
    }

    pub async fn clear(&self) -> Result<()> {
        let _lock = self.0.control.lock().await;
        self.0.sessions.lock().unwrap().discard_prepared();
        self.photo_mutate(|store| store.lock().unwrap().clear())
            .await
    }

    pub(crate) async fn photo_get(&self, key: &str) -> Result<Option<Bytes>> {
        ensure!(
            !key.is_empty() && valid_photo_key(key),
            "Invalid photo cache key"
        );
        let permit = self.0.photo_reads.clone().acquire_owned().await?;
        let key = key.to_owned();
        self.0
            .blocking(move |store| {
                let _permit = permit;
                Store::read_photo(&store, &key)
            })
            .context("Media cache is closed")?
            .await
            .context("Photo cache read did not complete")?
    }

    pub(crate) async fn photo_contains(&self, key: &str) -> Result<bool> {
        ensure!(
            !key.is_empty() && valid_photo_key(key),
            "Invalid photo cache key"
        );
        let key = key.to_owned();
        self.0.disk(move |store| store.contains_photo(&key)).await
    }

    pub(crate) async fn photo_put(&self, key: &str, data: Bytes, pinned: bool) -> Result<()> {
        ensure!(
            !key.is_empty() && valid_photo_key(key),
            "Invalid photo cache key"
        );
        ensure!(
            !data.is_empty() && data.len() <= MAX_PHOTO_BYTES,
            "Invalid photo cache entry size"
        );
        let key = key.to_owned();
        self.photo_mutate(move |store| Store::put_photo(store, key, &data, pinned))
            .await
    }

    pub(crate) async fn photo_remove_prefix(&self, prefix: &str) -> Result<()> {
        ensure!(valid_photo_key(prefix), "Invalid photo cache prefix");
        let prefix = prefix.to_owned();
        self.photo_mutate(move |store| store.lock().unwrap().remove_photo_prefix(&prefix))
            .await
    }

    pub(crate) async fn photo_pin_prefix(&self, prefix: &str, pinned: bool) -> Result<()> {
        ensure!(valid_photo_key(prefix), "Invalid photo cache prefix");
        let prefix = prefix.to_owned();
        self.photo_mutate(move |store| store.lock().unwrap().pin_photo_prefix(&prefix, pinned))
            .await
    }

    pub(crate) async fn photo_keys(&self, prefix: &str) -> Result<HashSet<String>> {
        ensure!(valid_photo_key(prefix), "Invalid photo cache prefix");
        let prefix = prefix.to_owned();
        self.0.disk(move |store| store.photo_keys(&prefix)).await
    }

    async fn photo_mutate(
        &self,
        op: impl FnOnce(&Mutex<Store>) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        // A canceled fetch must not leave a write queued behind account cleanup.
        let guard = self.0.photo_mutations.clone().lock_owned().await;
        self.0
            .blocking(move |store| {
                let _guard = guard;
                op(&store)
            })
            .context("Media cache is closed")?
            .await
            .context("Photo cache mutation did not complete")?
    }

    pub(crate) async fn scene_times(&self, id: &str) -> Vec<u64> {
        let id = id.to_owned();
        self.0
            .disk(move |store| store.scene_times(&id))
            .await
            .unwrap_or_default()
    }

    pub(crate) async fn scene_jpeg(&self, id: &str, ms: u64) -> Option<Vec<u8>> {
        let id = id.to_owned();
        self.0
            .disk(move |store| store.scene_jpeg(&id, ms))
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn save_scene(&self, id: &str, ms: u64, jpeg: Arc<Vec<u8>>) -> bool {
        if jpeg.len() > store::MAX_SCENE_BYTES {
            return false;
        }
        let id = id.to_owned();
        let Some(job) = self.0.blocking(move |store| {
            let allocation = store.lock().unwrap().allocation_gate();
            let _allocation = allocation.lock().unwrap();
            store.lock().unwrap().save_scene(&id, ms, &jpeg).is_ok()
        }) else {
            return false;
        };
        job.await.unwrap_or(false)
    }

    // A speculative lookup must not allocate a stream handle, pin a track,
    // change the active playback status or count as a replay.
    pub async fn has_replay(
        &self,
        id: &str,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8> + Send + 'static,
    ) -> bool {
        let id = id.to_owned();
        self.0
            .disk(move |store| store.has_replay(&id, mode, priority))
            .await
            .unwrap_or(false)
    }

    pub async fn lookup(
        &self,
        id: &str,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8> + Send + 'static,
        video_choice: impl Fn(Kind, &Value) -> bool + Send + 'static,
    ) -> Option<Value> {
        let _lock = self.0.control.lock().await;
        let id = id.to_owned();
        let count = self.0.sessions.lock().unwrap().handles.len();
        let found = if count + 2 <= MAX_HANDLES {
            self.0
                .disk({
                    let id = id.clone();
                    move |store| {
                        let mut heights = BTreeSet::new();
                        let found = store.lookup(&id, mode, |kind, track| {
                            // Replay only calls this for complete, eligible
                            // streams, including a usable audio partner.
                            if mode.is_video()
                                && kind != Kind::Audio
                                && let Some(height @ 1..=8640) = track["height"].as_u64()
                                && video_choice(kind, track)
                            {
                                heights.insert(height);
                            }
                            priority(kind, track)
                        })?;
                        store.pin(&id);
                        Some((found, store.epoch, heights))
                    }
                })
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let Some(((video, audio), epoch, heights)) = found else {
            self.0.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let mut sessions = self.0.sessions.lock().unwrap();
        self.0.repair_window.defer();
        sessions.begin(&id, "Cached", "", true);
        let mut localize = |snapshot: Option<Snapshot>, preview| {
            let Some(s) = snapshot else {
                return Value::Null;
            };
            let mut track = if preview {
                Value::Null
            } else {
                let mut track = s.identity.track.clone();
                track["size"] = json!(s.revision.total);
                track
            };
            let handle = sessions.add(Track::new(s.identity.clone(), None, Some(s), epoch));
            if preview {
                json!(self.0.media_url(&handle))
            } else {
                self.0.localize(&mut track, &handle);
                track
            }
        };
        let mut media = json!({"video":null,"cache_status":"Cached"});
        let muxed_audio = audio
            .as_ref()
            .is_some_and(|s| s.identity.kind == Kind::Combined);
        media["audio"] = localize(audio, false);
        if muxed_audio {
            media["audio"]["codec"] = media["audio"]["audio_codec"].take();
        }
        if mode == Replay::AudioScenes {
            media["preview_url"] = localize(video, true);
        } else {
            media["video"] = localize(video, false);
        }
        if !heights.is_empty() {
            media["video_heights"] = json!(heights);
        }
        self.0.hits.fetch_add(1, Ordering::Relaxed);
        Some(media)
    }

    fn media_tracks(&self, id: &str, media: &Value) -> Result<(Vec<MediaTrack>, &'static str)> {
        let separate = !media["audio"].is_null();
        let mut tracks = Vec::new();
        let mut reason = "";
        for (field, kind) in [
            (
                "video",
                if separate {
                    Kind::Video
                } else {
                    Kind::Combined
                },
            ),
            ("audio", Kind::Audio),
        ] {
            let track = &media[field];
            if track.is_null() {
                continue;
            }
            let source = self.0.origin.parse(track)?;
            let size = track["size"].as_u64().unwrap_or_default();
            // Some finite combined MP4 streams omit filesize in extractor metadata.
            // The first validated Content-Range or Content-Length establishes it.
            let direct = size > i64::MAX as u64
                || track["format"].as_str().is_none_or(str::is_empty)
                || media["live"].as_bool() == Some(true)
                || track["live"].as_bool() == Some(true)
                || track["cacheable"].as_bool() == Some(false)
                || media["cacheable"].as_bool() == Some(false)
                || ["transport", "protocol"].iter().any(|key| {
                    track[*key]
                        .as_str()
                        .is_some_and(|p| !matches!(p, "http" | "https"))
                })
                || source.url.path().split('/').any(|p| {
                    p.starts_with("manifest") || p.ends_with(".m3u8") || p.ends_with(".mpd")
                });
            if direct {
                reason = "Live, restricted, or unsupported media is not retained";
            } else {
                tracks.push(MediaTrack {
                    field,
                    identity: identity(id, kind, track, &source),
                    source,
                });
            }
        }
        Ok((tracks, reason))
    }

    pub(crate) async fn prepare(
        &self,
        id: &str,
        media: Value,
        transport: Option<Transport>,
    ) -> Result<Value> {
        self.prepare_warmed(id, media, transport, None).await
    }

    pub(crate) async fn prepare_warmed(
        &self,
        id: &str,
        media: Value,
        transport: Option<Transport>,
        warm: Option<WarmStart>,
    ) -> Result<Value> {
        self.prepare_session(id, media, transport, warm, true).await
    }

    pub(crate) async fn stage_warmed(
        &self,
        id: &str,
        media: Value,
        warm: WarmStart,
        transport: Option<Transport>,
    ) -> Result<Value> {
        self.prepare_session(id, media, transport, Some(warm), false)
            .await
    }

    pub(crate) fn activate_staged(&self, id: &str, transport: Option<Transport>) {
        let mut sessions = self.0.sessions.lock().unwrap();
        if sessions.items.contains_key(id) && sessions.latest.as_deref() != Some(id) {
            self.0.repair_window.defer();
            if let Some(transport) = transport {
                for track in sessions.handles.values().filter(|t| t.identity.item == id) {
                    if let Some(TrackTransport::Staged { activated, .. }) = &track.transport {
                        let _ = activated.set(transport.clone());
                    }
                }
            }
            sessions.latest = Some(id.to_owned());
        }
    }

    async fn prepare_session(
        &self,
        id: &str,
        mut media: Value,
        transport: Option<Transport>,
        mut warm: Option<WarmStart>,
        active: bool,
    ) -> Result<Value> {
        let _lock = self.0.control.lock().await;
        let (tracks, mut reason) = self.media_tracks(id, &media)?;
        ensure!(
            self.0.sessions.lock().unwrap().handles.len() + tracks.len() <= MAX_HANDLES,
            "too many media sessions"
        );
        if !tracks.is_empty() {
            self.0.repair_window.defer();
        }
        let id_owned = id.to_owned();
        let retain_snapshots = warm.is_some();
        let (tracks, epoch, enabled, partial, snapshots) = self
            .0
            .disk(move |store| {
                let enabled = store.enabled();
                let mut snapshots = [None, None];
                let mut partial = false;
                if enabled && !tracks.is_empty() {
                    store.pin(&id_owned);
                    for (n, input) in tracks.iter().enumerate() {
                        let found = store.find(&input.identity.key);
                        partial |= found.is_some();
                        if retain_snapshots {
                            snapshots[n] = found;
                        } else if partial {
                            break;
                        }
                    }
                }
                (tracks, store.epoch, enabled, partial, snapshots)
            })
            .await?;
        if warm.is_some() && !crate::source::reusable_media(&media, true) {
            warm = None;
        }
        let status = if partial {
            "Partially cached"
        } else {
            "Streaming"
        };
        if !enabled {
            reason = "Cache is off";
        }
        let mut sessions = self.0.sessions.lock().unwrap();
        sessions.begin(id, status, reason, active);
        for (input, snapshot) in tracks.into_iter().zip(snapshots) {
            let prefix = warm
                .as_mut()
                .and_then(|warm| warm.take(&input, enabled, epoch));
            // The bounded transport is also needed when disk caching is off.
            let mut track = Track::new(input.identity, Some(input.source), None, epoch);
            track.persist = enabled;
            track.transport = transport.clone().map(|transport| {
                if active {
                    TrackTransport::Active(transport)
                } else {
                    TrackTransport::Staged {
                        early: transport,
                        activated: OnceLock::new(),
                    }
                }
            });
            if let Some(prefix) = prefix {
                if prefix.span.start == 0 && !prefix.bytes.is_empty() {
                    media[input.field]["warmed"] = true.into();
                    if let Some(mime) = prefix.container(input.field) {
                        media[input.field]["warm_mime"] = mime.into();
                    }
                }
                *track.observed.get_mut().unwrap() = Some(Observed {
                    revision: prefix.revision.clone(),
                    retain: true,
                });
                *track.prefix.get_mut().unwrap() = Some(Staged::new(prefix, snapshot));
            }
            let handle = sessions.add(track);
            self.0.localize(&mut media[input.field], &handle);
        }
        media["cache_status"] = json!(status);
        media["cache_reason"] = json!(reason);
        Ok(media)
    }

    pub async fn played(&self, id: &str) {
        let _lock = self.0.control.lock().await;
        let played = {
            let mut sessions = self.0.sessions.lock().unwrap();
            sessions
                .items
                .get_mut(id)
                .is_some_and(|session| !std::mem::replace(&mut session.played, true))
        };
        if played {
            let id = id.to_owned();
            let _ = self
                .0
                .disk(move |store| {
                    let _ = store.played(&id);
                })
                .await;
        }
    }

    pub(crate) fn finished(&self, id: &str) {
        let mut sessions = self.0.sessions.lock().unwrap();
        if sessions
            .items
            .get_mut(id)
            .is_some_and(|session| !std::mem::replace(&mut session.finished, true))
            && sessions.latest.as_deref() == Some(id)
        {
            self.0.repair_window.defer();
        }
    }

    /// Signals that the active session needs a new signed media URL.
    pub(crate) fn origin_rejected(&self, id: &str) -> Option<CancellationToken> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .items
            .get(id)
            .map(|session| session.origin_rejected.clone())
    }

    pub async fn release(&self, id: &str) {
        let _lock = self.0.control.lock().await;
        let (finished, mut tracks) = {
            let mut sessions = self.0.sessions.lock().unwrap();
            let Some(released) = sessions.items.remove(id) else {
                return;
            };
            let mut tracks = Vec::new();
            sessions.handles.retain(|_, track| {
                if track.identity.item != id {
                    return true;
                }
                track.released.cancel();
                track.prefix.lock().unwrap().take();
                if track.persist
                    && (released.finished || released.played)
                    && track.source.is_some()
                    && track.served_media.load(Ordering::Acquire)
                {
                    tracks.push(track.clone());
                }
                false
            });
            if sessions.latest.as_deref() == Some(id) {
                sessions.latest = None;
                self.0.repair_window.defer();
            }
            (released.finished, tracks)
        };
        let released = id.to_owned();
        let Ok((released, enabled, epoch)) = self
            .0
            .disk(move |store| {
                store.unpin(&released);
                (released, store.enabled(), store.epoch)
            })
            .await
        else {
            return;
        };
        if !enabled {
            return;
        }
        tracks.retain(|track| track.epoch == epoch);
        if tracks.is_empty() {
            return;
        }
        let completion = Completion {
            id: released,
            tracks,
            finished,
        };
        if self
            .0
            .sessions
            .lock()
            .unwrap()
            .enqueue_completion(completion)
        {
            self.0.completion_ready.notify_one();
        }
    }
}

impl Sessions {
    fn begin(&mut self, id: &str, status: &'static str, reason: &'static str, active: bool) {
        self.completions.retain(|completion| completion.id != id);
        if let Some((active, cancel)) = &self.completing
            && active == id
        {
            cancel.cancel();
        }
        if active {
            self.latest = Some(id.to_owned());
        }
        let item = self
            .items
            .entry(id.to_owned())
            .or_insert_with(|| ItemSession {
                started: Instant::now(),
                requested: false,
                origin_rejected: CancellationToken::new(),
                played: false,
                finished: false,
                status,
                reason,
            });
        item.requested = false;
        item.status = status;
        item.reason = reason;
    }
    fn enqueue_completion(&mut self, completion: Completion) -> bool {
        if self.completions.len() == COMPLETION_QUEUE {
            // Drop old speculative repairs first; an abandoned item cannot
            // displace one known to have reached the end of playback.
            if let Some(old) = self.completions.iter().position(|c| !c.finished) {
                self.completions.remove(old);
            } else if completion.finished {
                self.completions.pop_front();
            } else {
                return false;
            }
        }
        self.completions.push_back(completion);
        true
    }

    fn cancel_completions(&mut self) {
        self.completions.clear();
        if let Some((_, cancel)) = &self.completing {
            cancel.cancel();
        }
    }

    fn discard_prepared(&mut self) {
        self.cancel_completions();
        for track in self.handles.values() {
            track.prefix.lock().unwrap().take();
        }
    }

    fn add(&mut self, track: Track) -> String {
        let handle = random_name();
        self.handles.insert(handle.clone(), Arc::new(track));
        handle
    }
}

struct MediaTrack {
    field: &'static str,
    identity: Identity,
    source: Source,
}

fn identity(id: &str, kind: Kind, track: &Value, source: &Source) -> Identity {
    // Persist only representation metadata. Signed URLs and request headers never reach SQLite.
    let mut safe = json!({});
    for key in [
        "format",
        "codec",
        "height",
        "width",
        "fps",
        "size",
        "language",
        "audio_track",
        "ext",
        "audio_codec",
        "revision",
    ] {
        if track[key].is_string() || track[key].is_number() {
            safe[key] = track[key].clone();
        }
    }
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&json!(["youtube", id, kind, safe])).unwrap());
    if let Some(origin) = source.request_origin() {
        // Separate Origin variants without persisting the request header itself.
        digest.update([0]);
        digest.update(origin);
    }
    // These describe the audio choice without partitioning the stored representation.
    for key in ["audio_label", "audio_identity"] {
        if let Some(value) = track[key].as_str() {
            safe[key] = value.into();
        }
    }
    Identity {
        key: format!("{:x}", digest.finalize()),
        item: id.to_owned(),
        track: safe,
        kind,
    }
}

impl Inner {
    fn blocking<T: Send + 'static>(
        &self,
        op: impl FnOnce(Arc<Mutex<Store>>) -> T + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        let disk = self.store.lock().unwrap();
        let store = disk.as_ref()?.clone();
        // Register under the same lock used to close admission at shutdown.
        let task = self.disk_tasks.token();
        Some(tokio::task::spawn_blocking(move || {
            let _task = task;
            op(store)
        }))
    }

    async fn disk<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Store) -> T + Send + 'static,
    ) -> Result<T> {
        self.blocking(move |store| op(&mut store.lock().unwrap()))
            .context("Media cache is closed")?
            .await
            .context("Cache disk operation did not complete")
    }
    fn media_url(&self, handle: &str) -> String {
        format!("http://{}/media/{handle}", self.addr)
    }

    fn localize(&self, track: &mut Value, handle: &str) {
        track["url"] = json!(self.media_url(handle));
        track["headers"] = json!({});
    }
    async fn snapshot(&self, track: &Track, allow_stale: bool) -> Option<Snapshot> {
        if !track.persist {
            return None;
        }
        if let Some(local) = &track.local {
            return Some(local.clone());
        }
        let key = track.identity.key.clone();
        let epoch = track.epoch;
        let observed = track.observed.lock().unwrap().clone();
        self.disk(move |store| {
            if !store.enabled() || store.epoch != epoch {
                return None;
            }
            store
                .candidate(&key, allow_stale)
                .filter(|s| observed.is_none_or(|o| o.validates(&s.revision)))
        })
        .await
        .ok()
        .flatten()
    }

    async fn run_completions(cache: Weak<Self>, ready: Arc<Notify>, shutdown: CancellationToken) {
        loop {
            let Some(cache) = cache.upgrade() else {
                return;
            };
            let job = {
                let mut sessions = cache.sessions.lock().unwrap();
                sessions.completions.pop_front().map(|completion| {
                    let cancel = shutdown.child_token();
                    sessions.completing = Some((completion.id, cancel.clone()));
                    (completion.tracks, completion.finished, cancel)
                })
            };
            let Some((tracks, finished, cancel)) = job else {
                drop(cache);
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = ready.notified() => {}
                }
                continue;
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = cache.complete(tracks, finished, &cancel) => {}
            }
            cache.sessions.lock().unwrap().completing = None;
        }
    }
}

type WriteBuffer = (Bytes, OwnedSemaphorePermit);

struct Writer {
    queue: mpsc::Sender<WriteBuffer>,
    slack: Arc<Semaphore>,
    end: oneshot::Sender<End>,
}

impl Writer {
    fn channel() -> (Self, mpsc::Receiver<WriteBuffer>, oneshot::Receiver<End>) {
        let (queue, rx) = mpsc::channel(WRITE_SLOTS);
        let (end, done) = oneshot::channel();
        let writer = Self {
            queue,
            slack: Arc::new(Semaphore::new(WRITE_SLACK)),
            end,
        };
        (writer, rx, done)
    }

    fn push(&self, bytes: &Bytes) -> Result<(), TrySendError<()>> {
        let slot = self.queue.try_reserve()?;
        let budget = self
            .slack
            .clone()
            .try_acquire_many_owned(bytes.len() as u32)
            .map_err(|_| TrySendError::Full(()))?;
        slot.send((bytes.clone(), budget));
        Ok(())
    }

    fn finish(self, end: End) {
        let _ = self.end.send(end);
    }
}

impl Inner {
    fn writer(
        &self,
        track: &Arc<Track>,
        revision: &Revision,
        span: Span,
        retain: bool,
    ) -> Option<Writer> {
        if !track.persist {
            return None;
        }
        if !retain {
            track.fail(CacheFault::RetentionDenied);
            return None;
        }
        if (track.size() != 0 && revision.total != track.size())
            || (revision.validator.is_none() && span != Span::whole(revision.total))
        {
            track.fail(CacheFault::RevisionUnusable);
            return None;
        }
        let Ok(permit) = self.writers.clone().try_acquire_owned() else {
            track.fail(CacheFault::WritersBusy);
            return None;
        };
        let (writer, rx, done) = Writer::channel();
        let pending = track.pending_write();
        let revision = revision.clone();
        drop(self.blocking(move |store| {
            let _permit = permit;
            if write_range(&store, &pending.0, revision, span, rx, done).is_err() {
                pending.0.fail(CacheFault::Disk);
            }
        })?);
        Some(writer)
    }
}

fn start_write(
    store: &Mutex<Store>,
    track: &Track,
    revision: &Revision,
) -> Result<Option<Arc<store::MediaFile>>> {
    let mut store = store.lock().unwrap();
    // A delayed writer must not resurrect a prefix after a later response
    // has invalidated its revision and retired the previous file.
    if track
        .observed
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|latest| {
            !latest.retain || (revision.validator.is_some() && !latest.validates(revision))
        })
    {
        return Ok(None);
    }
    store
        .start(&track.identity, revision, track.epoch)
        .map(Some)
}

fn write_range(
    store: &Mutex<Store>,
    track: &Track,
    revision: Revision,
    span: Span,
    rx: mpsc::Receiver<WriteBuffer>,
    done: oneshot::Receiver<End>,
) -> Result<()> {
    if let Some(file) = start_write(store, track, &revision)? {
        write_file_range(store, track, &file, revision, span, rx, done, || true)?;
    }
    Ok(())
}

fn write_file_range(
    store: &Mutex<Store>,
    track: &Track,
    file: &store::MediaFile,
    revision: Revision,
    span: Span,
    mut rx: mpsc::Receiver<WriteBuffer>,
    done: oneshot::Receiver<End>,
    live: impl Fn() -> bool,
) -> Result<()> {
    write_buffers(
        store,
        track,
        file,
        revision,
        span,
        std::iter::from_fn(|| rx.blocking_recv()),
        || done.blocking_recv().unwrap_or(End::Abandoned),
        live,
    )
}

fn write_buffers<G>(
    store: &Mutex<Store>,
    track: &Track,
    file: &store::MediaFile,
    revision: Revision,
    span: Span,
    buffers: impl Iterator<Item = (Bytes, G)>,
    end: impl FnOnce() -> End,
    live: impl Fn() -> bool,
) -> Result<()> {
    if !live() {
        return Ok(());
    }
    let output = file.open()?;
    let allocation = store.lock().unwrap().allocation_gate();
    let mut at = span.start;
    let mut through = at;
    let mut reserved = 0;
    let result = (|| -> Result<()> {
        for (bytes, _budget) in buffers {
            if !live() {
                return Ok(());
            }
            let mut bytes = bytes.as_ref();
            while !bytes.is_empty() {
                if at == through {
                    let _allocation = allocation.lock().unwrap();
                    let mut store = store.lock().unwrap();
                    if !live() {
                        return Ok(());
                    }
                    store.unreserve(file, &output, reserved);
                    reserved = 0;
                    (through, reserved) = store.reserve(file, track.epoch, at, span.end)?;
                }
                let n = (bytes.len() as u64).min(through - at) as usize;
                let (part, remaining) = bytes.split_at(n);
                output.write_all_at(part, at)?;
                at += n as u64;
                bytes = remaining;
            }
        }
        let end = match end() {
            End::Complete if at == span.end => at,
            // The final byte is only publishable after verified response framing.
            End::Abandoned | End::Interrupted if revision.validator.is_some() => {
                at.min(span.end - 1)
            }
            _ => span.start,
        };
        if end > span.start && live() {
            output.sync_data()?;
            let mut store = store.lock().unwrap();
            if !live() {
                return Ok(());
            }
            store.commit(
                file,
                &output,
                &revision,
                Span {
                    start: span.start,
                    end,
                },
                track.epoch,
            )?;
            track.publish_prefix(&store);
        }
        Ok(())
    })();
    store.lock().unwrap().unreserve(file, &output, reserved);
    result
}

struct Remote {
    span: Span,
    revision: Revision,
    partial: bool,
    body: Option<Subscription>,
}

enum Start {
    Local(Snapshot),
    Warm(Prefix, Option<Arc<Snapshot>>),
    Remote(Remote, Option<Snapshot>),
}

impl Start {
    fn revision(&self) -> &Revision {
        match self {
            Self::Warm(prefix, _) => &prefix.revision,
            Self::Local(snapshot) | Self::Remote(_, Some(snapshot)) => &snapshot.revision,
            Self::Remote(remote, None) => &remote.revision,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Exchange {
    Head,
    From(u64),
}

// Keep a completed response's window alive for any opens already waiting on
// these headers. Without a waiter the gate drops as soon as the headers return.
type ExchangeGate = tokio::sync::Mutex<Option<Arc<Flight>>>;

#[derive(Default)]
struct Handshakes {
    gates: Vec<(Exchange, Weak<ExchangeGate>)>,
    flights: Vec<Weak<Flight>>,
}

impl Handshakes {
    fn gate(&mut self, key: Exchange) -> Arc<ExchangeGate> {
        self.gates.retain(|(_, gate)| gate.strong_count() != 0);
        if let Some(gate) = self
            .gates
            .iter()
            .find_map(|(at, gate)| (*at == key).then(|| gate.upgrade()).flatten())
        {
            return gate;
        }
        let gate = Arc::new(tokio::sync::Mutex::new(None));
        self.gates.push((key, Arc::downgrade(&gate)));
        gate
    }

    fn register(&mut self, flight: &Arc<Flight>) {
        self.flights.retain(|f| f.strong_count() != 0);
        self.flights.push(Arc::downgrade(flight));
    }
}

enum FlightChoice {
    Attached(Remote),
    Fetch(Option<Range>),
}

impl Track {
    fn choose_flight(
        &self,
        range: Option<Range>,
        expected: Option<&Revision>,
        transfer: Transfer,
    ) -> Result<FlightChoice, Failure> {
        if transfer.head() {
            return Ok(FlightChoice::Fetch(range));
        }
        // Keep revision validation and subscriber admission together. A seek
        // can publish new headers at another offset while this request waits.
        let observed = self.observed.lock().unwrap();
        if !matches!(transfer, Transfer::Shared)
            && expected
                .zip(observed.as_ref())
                .is_some_and(|(expected, observed)| !observed.validates(expected))
        {
            return Err(Failure::Changed);
        }
        if !transfer.shares() {
            return Ok(FlightChoice::Fetch(range));
        }
        let mut handshakes = self.handshakes.lock().unwrap();
        handshakes.flights.retain(|f| f.strong_count() != 0);
        let mut preceding: Option<Span> = None;
        for flight in handshakes.flights.iter().filter_map(Weak::upgrade) {
            if expected.is_some_and(|r| !r.matches(&flight.revision))
                || observed
                    .as_ref()
                    .is_some_and(|o| !o.validates(&flight.revision))
            {
                continue;
            }
            let Some(wanted) = Range::requested(range, flight.revision.total) else {
                continue;
            };
            match flight.join(wanted) {
                Join::Attached(span, sub) => {
                    return Ok(FlightChoice::Attached(Remote {
                        span,
                        revision: flight.revision.clone(),
                        partial: range.is_some(),
                        body: Some(sub),
                    }));
                }
                Join::StartsAt(end)
                    if expected.is_some() && preceding.is_none_or(|span| end < span.end) =>
                {
                    preceding = Some(Span {
                        start: wanted.start,
                        end,
                    });
                }
                _ => {}
            }
        }
        Ok(FlightChoice::Fetch(preceding.map(Range::exact).or(range)))
    }
}

enum Failure {
    Status(StatusCode),
    Unsatisfied(u64),
    Changed,
}

#[derive(Clone, Copy)]
enum Transfer {
    Head,
    // Failed cache revalidation falls back to opening fresh media.
    Probe,
    Shared,
    // Unlike an initial request, a continuation can never restart at byte 0.
    Continuation,
    PreparedTail,
    Independent,
}

impl Transfer {
    fn head(self) -> bool {
        matches!(self, Self::Head | Self::Probe)
    }

    fn shares(self) -> bool {
        matches!(self, Self::Shared | Self::Continuation | Self::PreparedTail)
    }

    fn exchange(self, range: Option<Range>) -> Option<Exchange> {
        if self.head() {
            return Some(Exchange::Head);
        }
        if !self.shares() {
            return None;
        }
        // A seek at another offset must not queue behind these headers.
        Some(Exchange::From(match range {
            Some(Range::From(start, _)) => start,
            None => 0,
            Some(Range::Suffix(_)) => unreachable!("media body needs an explicit start"),
        }))
    }

    fn audio_prefix(
        self,
        track: &Track,
        range: Option<Range>,
        expected: Option<&Revision>,
    ) -> Option<Range> {
        // An explicit range gets the packets needed by the demuxer without the
        // origin pacing an open-ended audio transfer at playback rates.
        let Some(Range::From(start, None)) = range else {
            return None;
        };
        if start == 0
            || expected.is_some()
            || !matches!(self, Self::Shared)
            || track.identity.kind != Kind::Audio
        {
            return None;
        }
        let size = track.size();
        (size == 0 || size.saturating_sub(start) > AUDIO_SEEK_PREFIX).then_some(Range::From(
            start,
            Some(start.saturating_add(AUDIO_SEEK_PREFIX - 1)),
        ))
    }
}

fn origin_rejects_url(status: StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403 | 404 | 410)
}

async fn fetch_origin(
    origin: &Origin,
    source: &Source,
    head: bool,
    range: Option<Range>,
    expected: Option<&Revision>,
    timing: Option<RangeTiming>,
) -> Result<Reply, StatusCode> {
    if let Some(timing) = timing {
        timing.log(
            "origin_request",
            format_args!("head={head} wanted={range:?}"),
        );
    }
    let reply = tokio::time::timeout(HEADER_TIMEOUT, origin.fetch(source, head, range, expected))
        .await
        .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
    if let Some(timing) = timing {
        match &reply {
            Ok(Reply::Media(media)) => timing.log(
                "origin_headers",
                format_args!(
                    "head={head} start={} end={} total={} partial={}",
                    media.span.start, media.span.end, media.revision.total, media.partial,
                ),
            ),
            Ok(Reply::Invalid) => timing.log("origin_error", format_args!("reason=invalid")),
            Ok(Reply::Unsatisfied(_)) => {
                timing.log("origin_error", format_args!("status=416"));
            }
            Ok(Reply::Error(status)) | Err(status) => {
                timing.log("origin_error", format_args!("status={}", status.as_u16()));
            }
        }
    }
    reply
}

impl Inner {
    fn reject_origin(&self, track: &Track) {
        let sessions = self.sessions.lock().unwrap();
        if !track.released.is_cancelled()
            && !self.shutdown.is_cancelled()
            && let Some(session) = sessions.items.get(&track.identity.item)
        {
            session.origin_rejected.cancel();
        }
    }

    async fn remote(
        &self,
        track: &Arc<Track>,
        range: Option<Range>,
        expected: Option<&Revision>,
        transfer: Transfer,
        timing: Option<RangeTiming>,
    ) -> Result<Remote, Failure> {
        let source = track
            .source
            .as_ref()
            .ok_or(Failure::Status(StatusCode::GONE))?;
        let head = transfer.head();
        let gate = transfer
            .exchange(range)
            .map(|exchange| track.handshakes.lock().unwrap().gate(exchange));
        let queued = timing.map(|_| Instant::now());
        let mut gate_guard = match &gate {
            Some(gate) => Some(gate.lock().await),
            None => None,
        };
        if let Some((timing, queued)) = timing.zip(queued) {
            timing.log(
                "handshake",
                format_args!(
                    "lock_wait_ms={:.3}",
                    queued.elapsed().as_secs_f64() * 1_000.0
                ),
            );
        }
        let upstream_range = match track.choose_flight(range, expected, transfer)? {
            FlightChoice::Attached(remote) => {
                if let Some(timing) = timing {
                    let Span { start, end } = remote.span;
                    timing.log("shared", format_args!("start={start} end={end}"));
                }
                return Ok(remote);
            }
            FlightChoice::Fetch(range) => range,
        };
        let permit = self
            .upstreams
            .clone()
            .try_acquire_owned()
            .map_err(|_| Failure::Status(StatusCode::SERVICE_UNAVAILABLE))?;
        let prefix = transfer.audio_prefix(track, upstream_range, expected);
        let bounded = if head {
            upstream_range
        } else {
            Some(upstream_range.unwrap_or(Range::From(0, None)).bounded())
        };
        let wanted = |total| Range::requested(upstream_range, total);
        let exchange = track.next_exchange.fetch_add(1, Ordering::Relaxed);
        let mut reply = fetch_origin(
            &self.origin,
            source,
            head,
            prefix.or(bounded),
            expected,
            timing,
        )
        .await
        .map_err(Failure::Status)?;
        if prefix.is_some()
            && let Reply::Media(media) = &reply
            && media.partial
            && (!media.retain || media.revision.validator.is_none())
            && let Some(span) = wanted(media.revision.total)
            && media.span.end < span.end
            && span.len() <= ORIGIN_CHUNK
        {
            // Without a strong validator a short seek may use one response
            // instead of the startup optimization, but it never exceeds the cap.
            drop(reply);
            reply = fetch_origin(
                &self.origin,
                source,
                head,
                Some(Range::exact(span)),
                expected,
                timing,
            )
            .await
            .map_err(Failure::Status)?;
        }
        let (media, superseded, publication) = self
            .publish_origin(track, reply, exchange, expected, transfer)
            .await?;
        if !head
            && media.partial
            && wanted(media.revision.total).is_some_and(|span| media.span.end < span.end)
        {
            // Every subsequent response must be bound to this representation
            // before a GET spanning multiple responses can publish headers.
            if superseded {
                return Err(Failure::Changed);
            }
            if !media.retain || media.revision.validator.is_none() {
                track.fail(if media.retain {
                    CacheFault::RevisionUnusable
                } else {
                    CacheFault::RetentionDenied
                });
                return Err(Failure::Changed);
            }
        }
        let mut remote = Remote {
            span: media.span,
            revision: media.revision.clone(),
            partial: media.partial,
            body: None,
        };
        if !head {
            // A joined reader might lag and need to recover with If-Range.
            // Independent recovery requests do not have a gate or publish a flight.
            let replay = gate_guard
                .as_deref_mut()
                .filter(|_| !superseded && media.retain && media.revision.validator.is_some());
            let writer = (!superseded)
                .then(|| self.writer(track, &media.revision, media.span, media.retain))
                .flatten();
            remote.body =
                Some(self.start_flight(track, media, transfer, replay, writer, permit, timing));
        }
        // Keep the publication guard until the flight and writer are registered.
        drop(publication);
        Ok(remote)
    }

    async fn publish_origin(
        &self,
        track: &Track,
        reply: Reply,
        exchange: u64,
        expected: Option<&Revision>,
        transfer: Transfer,
    ) -> Result<(Upstream, bool, OwnedMutexGuard<u64>), Failure> {
        let head = transfer.head();
        // Serialize publication, not the network handshake. In particular a
        // slow pre-seek response cannot replace a revision already seen by a
        // newer request, or revive the previous prefix's writer.
        let mut published = track.published.clone().lock_owned().await;
        let media = match reply {
            Reply::Media(media) => media,
            Reply::Invalid => {
                if exchange >= *published {
                    track.prefix.lock().unwrap().take();
                }
                track.fail(CacheFault::InvalidResponse);
                return Err(Failure::Status(StatusCode::BAD_GATEWAY));
            }
            Reply::Error(status) => {
                if exchange >= *published
                    && track.next_exchange.load(Ordering::Relaxed) == exchange + 1
                    && origin_rejects_url(status)
                {
                    track.prefix.lock().unwrap().take();
                    if !matches!(transfer, Transfer::Probe) {
                        self.reject_origin(track);
                    }
                }
                return Err(Failure::Status(status));
            }
            Reply::Unsatisfied(total) => {
                if exchange >= *published
                    && track
                        .observed
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|o| o.revision.total != total)
                {
                    track.prefix.lock().unwrap().take();
                }
                return Err(Failure::Unsatisfied(total));
            }
        };
        let changed = expected.is_some_and(|expected| {
            (!head && !media.partial) || !media.revision.matches(expected) || !media.retain
        });
        let superseded = exchange < *published
            && (!media.retain
                || !track
                    .observed
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|o| o.validates(&media.revision)));
        if superseded && expected.is_some() {
            return Err(Failure::Changed);
        }
        if exchange >= *published {
            *published = exchange;
            let old = track.observed.lock().unwrap().replace(Observed {
                revision: media.revision.clone(),
                retain: media.retain,
            });
            let different = old
                .as_ref()
                .is_some_and(|o| !media.revision.matches(&o.revision));
            if !media.retain || different || changed {
                track.prefix.lock().unwrap().take();
            }
            if track.persist
                && (!media.retain
                    || different && media.revision.validator.is_some()
                    || expected.is_some_and(|r| !r.matches(&media.revision)))
            {
                let key = track.identity.key.clone();
                let epoch = track.epoch;
                // Cancellation can leave a blocking job running. Move the
                // publication guard with it so it cannot retire a newer file.
                let Some(retire) = self.blocking(move |store| {
                    let _ = store.lock().unwrap().invalidate(&key, epoch);
                    published
                }) else {
                    return Err(Failure::Status(StatusCode::GONE));
                };
                published = retire
                    .await
                    .map_err(|_| Failure::Status(StatusCode::BAD_GATEWAY))?;
            }
        }
        // A 200 to If-Range can replace an initial response in full, but once
        // headers are published no part of it may enter the response or writer.
        if changed && (media.partial || !matches!(transfer, Transfer::Shared)) {
            return Err(Failure::Changed);
        }
        Ok((media, superseded, published))
    }

    fn start_flight(
        &self,
        track: &Arc<Track>,
        media: Upstream,
        transfer: Transfer,
        replay: Option<&mut Option<Arc<Flight>>>,
        writer: Option<Writer>,
        permit: OwnedSemaphorePermit,
        timing: Option<RangeTiming>,
    ) -> Subscription {
        // A prepared audio tail can be paced by the origin. A seek past its
        // cursor opens a separate range, while an exact reopen can still join.
        let share_ahead =
            !matches!(transfer, Transfer::PreparedTail) || track.identity.kind != Kind::Audio;
        let (flight, sub) = Flight::new(media.span, &media.revision, share_ahead);
        if let Some(gate) = replay {
            track.handshakes.lock().unwrap().register(&flight);
            *gate = Some(flight.clone());
        }
        let track = track.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => (),
                _ = track.released.cancelled() => (),
                _ = flight.drive(media, writer, &track, timing) => (),
            }
        });
        sub
    }
}

#[derive(Clone, Copy)]
enum Part {
    Disk(Span),
    Prepared(Span),
    Origin(Span),
}

impl Part {
    fn gap(&self) -> Option<Span> {
        match self {
            Self::Origin(span) => Some(*span),
            Self::Disk(_) | Self::Prepared(_) => None,
        }
    }
}

fn parts(wanted: Span, ranges: &[Span]) -> Vec<Part> {
    let mut out = Vec::new();
    append_parts(&mut out, wanted, ranges);
    out
}

fn append_parts(out: &mut Vec<Part>, wanted: Span, ranges: &[Span]) {
    let mut at = wanted.start;
    let first = ranges.partition_point(|s| s.end <= wanted.start);
    let covered = ranges[first..]
        .iter()
        .take_while(|s| s.start < wanted.end)
        .filter_map(|s| s.intersect(wanted));
    for covered in covered {
        if at < covered.start {
            out.push(Part::Origin(Span {
                start: at,
                end: covered.start,
            }));
        }
        out.push(Part::Disk(covered));
        at = covered.end;
    }
    if at < wanted.end {
        out.push(Part::Origin(Span {
            start: at,
            end: wanted.end,
        }));
    }
}

fn error(failure: Failure) -> Response<Body> {
    match failure {
        Failure::Status(status) => Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap(),
        Failure::Unsatisfied(total) => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{total}"))
            .body(Body::empty())
            .unwrap(),
        Failure::Changed => error(Failure::Status(StatusCode::BAD_GATEWAY)),
    }
}

fn respond<T>(revision: &Revision, span: Span, partial: bool, body: T) -> Response<T> {
    let mut builder = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_LENGTH, span.len())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(
            header::CONTENT_TYPE,
            revision
                .mime
                .as_deref()
                .unwrap_or("application/octet-stream"),
        );
    if partial {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", span.start, span.end - 1, revision.total),
        );
    }
    builder.body(body).unwrap()
}

async fn proxy(
    State(cache): State<Weak<Inner>>,
    RoutePath(handle): RoutePath<String>,
    request: Request<Body>,
) -> Response<Body> {
    let Some(cache) = cache.upgrade() else {
        return error(Failure::Status(StatusCode::GONE));
    };
    if request.uri().query().is_some()
        || request.headers().contains_key(header::ORIGIN)
        || request.headers().contains_key("sec-fetch-site")
        || request
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            != Some(cache.addr.to_string().as_str())
    {
        return error(Failure::Status(StatusCode::NOT_FOUND));
    }
    let track = {
        let mut sessions = cache.sessions.lock().unwrap();
        let Sessions { handles, items, .. } = &mut *sessions;
        handles.get(&handle).and_then(|track| {
            let session = items.get_mut(&track.identity.item)?;
            if session.started.elapsed() >= HANDLE_AGE {
                return None;
            }
            // Registration can precede mpv opening the stream by seconds.
            // Protect the first actual request, not every steady-state range.
            if !std::mem::replace(&mut session.requested, true) {
                cache.repair_window.defer();
            }
            Some((track.clone(), track.pending_write()))
        })
    };
    let Some((track, pending)) = track else {
        return error(Failure::Status(StatusCode::NOT_FOUND));
    };
    let Ok(request_permit) = cache.requests.clone().try_acquire_owned() else {
        return error(Failure::Status(StatusCode::SERVICE_UNAVAILABLE));
    };
    let range = match parse_range(request.headers()) {
        Ok(range) => range,
        Err(()) => {
            return error(Failure::Unsatisfied(
                track
                    .local
                    .as_ref()
                    .map_or_else(|| track.size(), |s| s.revision.total),
            ));
        }
    };
    let released = track.released.clone();
    let permit = PlaybackPermit {
        _request: request_permit,
        _pending: pending,
    };
    let head = request.method() == Method::HEAD;
    let timing = track.range_timing();
    if let Some(timing) = timing {
        timing.log("request", format_args!("head={head} wanted={range:?}"));
    }
    let response = tokio::select! {
        biased;
        _ = cache.shutdown.cancelled() => error(Failure::Status(StatusCode::GONE)),
        _ = released.cancelled() => error(Failure::Status(StatusCode::GONE)),
        result = cache.serve(track, range, head, permit, timing) => {
            result.unwrap_or_else(error)
        }
    };
    if let Some(timing) = timing {
        timing.log(
            "response",
            format_args!(
                "status={} content_range={:?} content_length={:?}",
                response.status().as_u16(),
                response.headers().get(header::CONTENT_RANGE),
                response.headers().get(header::CONTENT_LENGTH),
            ),
        );
    }
    response
}

fn parse_range(headers: &HeaderMap) -> Result<Option<Range>, ()> {
    let mut values = headers.get_all(header::RANGE).iter();
    match values.next() {
        None => Ok(None),
        Some(value) if values.next().is_none() => Ok(Some(
            Range::parse(value.to_str().map_err(|_| ())?).ok_or(())?,
        )),
        _ => Err(()),
    }
}

impl Inner {
    async fn playback_snapshot(
        &self,
        track: &Arc<Track>,
        timing: Option<RangeTiming>,
    ) -> Option<Snapshot> {
        let snapshot = self.snapshot(track, true).await;
        if let Some(timing) = timing {
            timing.log("cache_lookup", format_args!("hit={}", snapshot.is_some()));
        }
        let snapshot = snapshot?;
        if track.local.is_some() {
            return snapshot
                .revision
                .allows_replay_at(store::now())
                .then_some(snapshot);
        }
        if snapshot.revision.fresh() {
            return Some(snapshot);
        }
        // The resolver supplied a new signed URL for this play. Confirm the
        // old representation with HEAD before serving even one expired byte.
        let probe = self
            .remote(
                track,
                None,
                Some(&snapshot.revision),
                Transfer::Probe,
                timing,
            )
            .await
            .ok()?;
        let epoch = track.epoch;
        self.disk(move |store| store.renew(snapshot, probe.revision, epoch))
            .await
            .ok()
            .flatten()
    }

    async fn serve(
        self: &Arc<Self>,
        track: Arc<Track>,
        range: Option<Range>,
        head: bool,
        permit: PlaybackPermit,
        timing: Option<RangeTiming>,
    ) -> Result<Response<Body>, Failure> {
        let partial = range.is_some();
        let snapshot = if let Some((prefix, cached)) = track.prepared_prefix() {
            let total = prefix.revision.total;
            let span = Range::requested(range, total).ok_or(Failure::Unsatisfied(total))?;
            if head {
                return Ok(respond(&prefix.revision, span, partial, Body::empty()));
            }
            let plan = prefix.plan(span, cached.as_deref());
            if plan.first().is_some_and(|part| part.gap().is_none()) {
                if self.save_prefix(&track, span, &prefix.revision) {
                    return Ok(self.assemble(
                        track,
                        plan,
                        span,
                        partial,
                        Start::Warm(prefix, cached),
                        permit,
                        timing,
                    ));
                }
                // A concurrent request retired the prepared revision.
                self.playback_snapshot(&track, timing).await
            } else {
                cached.as_deref().cloned()
            }
        } else {
            self.playback_snapshot(&track, timing).await
        };
        if let Some(snapshot) = snapshot {
            let total = snapshot.revision.total;
            let span = Range::requested(range, total).ok_or(Failure::Unsatisfied(total))?;
            if snapshot.ranges == [Span::whole(total)] {
                if head {
                    return Ok(respond(&snapshot.revision, span, partial, Body::empty()));
                }
                return Ok(self.assemble(
                    track,
                    vec![Part::Disk(span)],
                    span,
                    partial,
                    Start::Local(snapshot),
                    permit,
                    timing,
                ));
            }
            if !head {
                let plan = parts(span, &snapshot.ranges);
                if let Some(start) = self.cached_start(&track, snapshot, &plan, timing).await? {
                    if let Start::Remote(remote, None) = start {
                        // A replacement 200 body cannot be spliced into the cached plan.
                        return self.respond_remote(track, remote, range, head, permit, timing);
                    }
                    return Ok(self.assemble(track, plan, span, partial, start, permit, timing));
                }
            }
        }
        let initial = self.open_initial(&track, range, head, timing).await?;
        self.respond_remote(track, initial, range, head, permit, timing)
    }

    async fn cached_start(
        &self,
        track: &Arc<Track>,
        snapshot: Snapshot,
        plan: &[Part],
        timing: Option<RangeTiming>,
    ) -> Result<Option<Start>, Failure> {
        if !plan.iter().any(|part| matches!(part, Part::Disk(_))) {
            return Ok(None);
        }
        // Validate the representation before emitting any cached bytes.
        let (range, transfer) = match plan.iter().find_map(Part::gap) {
            Some(gap) => (Some(Range::exact(gap)), Transfer::Shared),
            None => {
                if track
                    .observed
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|o| o.validates(&snapshot.revision))
                {
                    return Ok(Some(Start::Local(snapshot)));
                }
                // Cross-session partial hits require a confirmed strong validator.
                (None, Transfer::Head)
            }
        };
        match self
            .remote(track, range, Some(&snapshot.revision), transfer, timing)
            .await
        {
            Ok(_) if transfer.head() => Ok(Some(Start::Local(snapshot))),
            Ok(remote) => {
                let cached = remote.partial.then_some(snapshot);
                Ok(Some(Start::Remote(remote, cached)))
            }
            Err(Failure::Changed | Failure::Unsatisfied(_)) => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    async fn open_initial(
        &self,
        track: &Arc<Track>,
        range: Option<Range>,
        head: bool,
        timing: Option<RangeTiming>,
    ) -> Result<Remote, Failure> {
        let transfer = if head {
            Transfer::Head
        } else {
            Transfer::Shared
        };
        let upstream_range = match range {
            Some(suffix @ Range::Suffix(_)) if !head => {
                // Resolve suffixes before issuing the bounded start-end GETs.
                // A shortened suffix would select the wrong starting byte.
                let metadata = self
                    .remote(track, None, None, Transfer::Head, timing)
                    .await?;
                let total = metadata.revision.total;
                Some(Range::exact(
                    suffix.resolve(total).ok_or(Failure::Unsatisfied(total))?,
                ))
            }
            _ => range,
        };
        self.remote(track, upstream_range, None, transfer, timing)
            .await
    }

    fn respond_remote(
        self: &Arc<Self>,
        track: Arc<Track>,
        initial: Remote,
        range: Option<Range>,
        head: bool,
        permit: PlaybackPermit,
        timing: Option<RangeTiming>,
    ) -> Result<Response<Body>, Failure> {
        let total = initial.revision.total;
        let range = range.filter(|_| initial.partial);
        let partial = range.is_some();
        let span = Range::requested(range, total).ok_or(Failure::Changed)?;
        if head {
            return Ok(respond(&initial.revision, span, partial, Body::empty()));
        }
        if initial.span.start != span.start {
            return Err(Failure::Changed);
        }
        Ok(self.assemble(
            track,
            vec![Part::Origin(span)],
            span,
            partial,
            Start::Remote(initial, None),
            permit,
            timing,
        ))
    }

    fn assemble(
        self: &Arc<Self>,
        track: Arc<Track>,
        plan: Vec<Part>,
        span: Span,
        partial: bool,
        start: Start,
        permit: PlaybackPermit,
        timing: Option<RangeTiming>,
    ) -> Response<Body> {
        track.served_media.store(true, Ordering::Release);
        let revision = start.revision();
        let expected = revision.clone();
        let response = respond(revision, span, partial, ());
        let (mut prefix, cached_file, mut initial) = match start {
            Start::Warm(prefix, cached) => (Some(prefix), cached.map(|s| s.file.clone()), None),
            Start::Local(snapshot) => (None, Some(snapshot.file), None),
            Start::Remote(remote, snapshot) => (None, snapshot.map(|s| s.file), Some(remote)),
        };
        // Start the If-Range handshake concurrently with loopback delivery. A
        // dropped player body aborts the request; an attached Flight only reads
        // its small window until the player has consumed the prepared bytes.
        let mut continuation = if prefix.is_some() {
            plan.iter().find_map(Part::gap).map(|span| {
                let cache = self.clone();
                let track = track.clone();
                let wanted = Range::exact(span);
                let revision = expected.clone();
                AbortOnDropHandle::new(tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = cache.shutdown.cancelled() => Err(Failure::Status(StatusCode::GONE)),
                        _ = track.released.cancelled() => Err(Failure::Status(StatusCode::GONE)),
                        result = cache.remote(
                            &track, Some(wanted), Some(&revision), Transfer::PreparedTail, timing,
                        ) => result,
                    }
                }))
            })
        } else {
            None
        };
        let cache = Arc::downgrade(self);
        let released = track.released.clone();
        let stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = io::Result<Bytes>> + Send>> =
            Box::pin(async_stream::try_stream! {
                let _permit = permit;
                let mut first_body = timing;
                let mut file = None;
                for part in plan {
                    match part {
                        Part::Prepared(span) => {
                            let prefix = prefix.take().unwrap();
                            let begin = (span.start - prefix.span.start) as usize;
                            let end = (span.end - prefix.span.start) as usize;
                            let bytes = prefix.bytes.slice(begin..end);
                            drop(prefix);
                            if let Some(transport) = track.transport() {
                                transport.first_byte();
                            }
                            if let Some(timing) = first_body.take() {
                                timing.log("first_body", format_args!("bytes={} source=prepared", end - begin));
                            }
                            yield bytes;
                        }
                        Part::Disk(span) => {
                            let file = match &mut file {
                                Some(file) => file,
                                slot @ None => slot.insert(cached_file.as_ref().unwrap().read().await?),
                            };
                            file.seek(io::SeekFrom::Start(span.start)).await?;
                            let mut read = ReaderStream::with_capacity(file.take(span.len()), CHUNK);
                            let mut remaining = span.len();
                            while let Some(bytes) = read.next().await {
                                let bytes = bytes?;
                                remaining -= bytes.len() as u64;
                                if let Some(timing) = first_body.take() {
                                    timing.log("first_body", format_args!("bytes={} source=local", bytes.len()));
                                }
                                yield bytes;
                            }
                            if remaining != 0 {
                                Err(io::Error::other("local cache coverage truncated"))?;
                            }
                        }
                        Part::Origin(span) => {
                            let mut at = span.start;
                            let mut transfer = Transfer::Continuation;
                            while at < span.end {
                                let wanted = Span { start: at, end: span.end };
                                let first_request = initial.is_some();
                                let remote = if let Some(first) = initial.take() {
                                    first
                                } else if let Some(task) = continuation.take() {
                                    task.await.map_err(io::Error::other)?
                                        .map_err(|_| io::Error::other("prepared media revision or upstream changed"))?
                                } else {
                                    let cache = cache.upgrade().ok_or_else(|| io::Error::other("media cache closed"))?;
                                    cache.remote(&track, Some(Range::exact(wanted)), Some(&expected), transfer, timing).await
                                        .map_err(|_| io::Error::other("media revision or upstream changed"))?
                                };
                                if remote.span.start != at || remote.span.end > span.end ||
                                    (remote.span.end < span.end && expected.validator.is_none()) ||
                                    (!remote.partial && !first_request) ||
                                    (remote.partial && expected.validator.is_some() && !remote.revision.matches(&expected)) {
                                    Err(io::Error::other("invalid upstream media range"))?;
                                }
                                let mut sub = remote.body.ok_or_else(|| io::Error::other("missing upstream body"))?;
                                transfer = loop {
                                    match sub.next().await? {
                                        Read::Chunk(bytes) => {
                                            at += bytes.len() as u64;
                                            if let Some(timing) = first_body.take() {
                                                timing.log("first_body", format_args!("bytes={} source=upstream", bytes.len()));
                                            }
                                            yield bytes;
                                        }
                                        Read::Complete => break Transfer::Continuation,
                                        // The faster reader keeps moving; fetch only the unserved
                                        // tail of this gap on a separate validator-bound response.
                                        Read::Lagged => {
                                            if let Some(timing) = timing {
                                                timing.log("lagged", format_args!("offset={at}"));
                                            }
                                            break Transfer::Independent;
                                        }
                                    }
                                };
                            }
                        }
                    }
                }
            });
        use futures_util::StreamExt;
        let shutdown = self.shutdown.clone();
        response.map(|_| {
            Body::from_stream(stream.take_until(async move {
                tokio::select! {
                    _ = released.cancelled() => {}
                    _ = shutdown.cancelled() => {}
                }
            }))
        })
    }
}

#[cfg(test)]
mod tests;

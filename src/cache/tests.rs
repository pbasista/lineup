use super::*;
use axum::response::IntoResponse;
use std::io::{Read, Write};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ranges,
    Ignore,
    Changed,
    ChangedBlocked,
    RangesBlocked,
    Weak,
    Modified,
    MustRevalidate,
    NoStore,
    InvalidRange,
    Expired,
    Slow,
    Aging,
    Interrupted,
    Redirect,
    Large,
    LargeBlocked,
    LargeStalled,
    WarmBodiesBlocked,
    LargeWeak,
    LargeInterrupted,
    Limited,
    LimitedInterrupted,
    ExpiredBlocked,
    ContinuationForbidden,
}

impl Mode {
    fn large(self) -> bool {
        matches!(
            self,
            Self::Large
                | Self::LargeBlocked
                | Self::LargeStalled
                | Self::WarmBodiesBlocked
                | Self::LargeWeak
                | Self::LargeInterrupted
        )
    }

    fn limited(self) -> bool {
        matches!(self, Self::Limited | Self::LimitedInterrupted)
    }

    fn total(self) -> u64 {
        if self.limited() {
            LIMITED_TOTAL
        } else if self.large() {
            LARGE_TOTAL
        } else {
            DATA.len() as u64
        }
    }
}

#[derive(Debug, PartialEq)]
struct Seen {
    method: Method,
    range: Option<String>,
    validator: Option<String>,
}

struct Fixture {
    addr: SocketAddr,
    log: Arc<Mutex<Vec<Seen>>>,
    mode: Arc<Mutex<Mode>>,
    gate: Arc<Semaphore>,
    server: tokio::task::JoinHandle<io::Result<()>>,
}

const DATA: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const NEW: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz";
const MODIFIED: &str = "Sat, 01 Jan 2000 00:00:00 GMT";
const LARGE_TOTAL: u64 = 32 * CHUNK as u64;
const FIXTURE_ORIGIN_LIMIT: u64 = 4 * 1024 * 1024 + 512 * 1024;
const LIMITED_TOTAL: u64 = 5 * 1024 * 1024 + 97;

fn seek_bytes(start: u64, end: u64) -> Bytes {
    (start..end)
        .map(|offset| (offset % 251) as u8)
        .collect::<Vec<_>>()
        .into()
}

impl Fixture {
    async fn new(mode: Mode) -> Self {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let mode = Arc::new(Mutex::new(mode));
        let gate = Arc::new(Semaphore::new(0));
        let router = Router::new()
            .route("/track", get(fixture_request))
            .with_state((log.clone(), mode.clone(), gate.clone()));
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        Self {
            addr,
            log,
            mode,
            gate,
            server,
        }
    }

    async fn open(&self, dir: &tempfile::TempDir) -> Cache {
        let cache = Cache::open_inner(
            dir.path().join("cache"),
            Origin::new(Some(self.addr)).unwrap(),
        )
        .await
        .unwrap();
        cache.configure(20, 0).await;
        cache
    }

    fn track(&self, format: &str, height: u64) -> Value {
        let size = self.mode.lock().unwrap().total();
        json!({"url":format!("http://{}/track?signed=secret", self.addr), "headers":{"User-Agent":"player"},
            "format":format, "codec":if height > 0 { "avc1" } else { "opus" }, "height":height, "fps":30, "size":size})
    }

    async fn prepare(&self, cache: &Cache, id: &str) -> String {
        self.prepare_with_origin(cache, id, None).await
    }

    async fn prepare_with_origin(&self, cache: &Cache, id: &str, origin: Option<&str>) -> String {
        let mut track = self.track("251", 0);
        if let Some(origin) = origin {
            track["headers"]["Origin"] = json!(origin);
        }
        let media = cache
            .prepare(id, json!({"audio":track}), None)
            .await
            .unwrap();
        assert_eq!(media["audio"]["headers"], json!({}));
        media["audio"]["url"].as_str().unwrap().to_owned()
    }

    fn log(&self) -> Vec<(Option<String>, Option<String>)> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|r| (r.range.clone(), r.validator.clone()))
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

type FixtureState = (Arc<Mutex<Vec<Seen>>>, Arc<Mutex<Mode>>, Arc<Semaphore>);

async fn fixture_request(
    State((log, mode, gate)): State<FixtureState>,
    request: Request<Body>,
) -> Response<Body> {
    let (request, _) = request.into_parts();
    let value = |name| {
        request
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let asked = value(header::RANGE);
    let validator = value(header::IF_RANGE);
    log.lock().unwrap().push(Seen {
        method: request.method.clone(),
        range: asked.clone(),
        validator: validator.clone(),
    });
    let mode = *mode.lock().unwrap();
    if mode == Mode::ExpiredBlocked {
        gate.acquire().await.unwrap().forget();
    }
    if matches!(mode, Mode::Expired | Mode::ExpiredBlocked) {
        return (StatusCode::FORBIDDEN, "signed=secret").into_response();
    }
    if mode == Mode::ContinuationForbidden
        && request.method == Method::GET
        && matches!(asked.as_deref().and_then(Range::parse), Some(Range::From(start, _)) if start > 0)
    {
        return (StatusCode::FORBIDDEN, "signed=secret").into_response();
    }
    if mode.limited()
        && request.method == Method::GET
        && !matches!(asked.as_deref().and_then(Range::parse),
            Some(Range::From(start, Some(last))) if last - start < FIXTURE_ORIGIN_LIMIT)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if mode == Mode::Redirect {
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, "http://127.0.0.1:1/private")
            .body(Body::empty())
            .unwrap();
    }
    let (data, tag) = match mode {
        Mode::Changed | Mode::ChangedBlocked => (NEW, "\"new\""),
        Mode::Weak | Mode::LargeWeak => (DATA, "W/\"old\""),
        Mode::Modified if value(header::ORIGIN).as_deref() == Some("https://music.youtube.com") => {
            (NEW, MODIFIED)
        }
        Mode::Modified => (DATA, MODIFIED),
        _ => (DATA, "\"old\""),
    };
    if matches!(
        mode,
        Mode::LargeBlocked | Mode::ChangedBlocked | Mode::RangesBlocked
    ) || (mode == Mode::WarmBodiesBlocked
        && value(header::USER_AGENT).as_deref() == Some("slow audio"))
    {
        gate.acquire().await.unwrap().forget();
    }
    let total = mode.total();
    let span = if mode == Mode::Ignore || validator.as_deref().is_some_and(|v| v != tag) {
        None
    } else if let Some(range) = asked.as_deref() {
        match Range::parse(range).and_then(|r| r.resolve(total)) {
            Some(span) => Some(span),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .body(Body::empty())
                    .unwrap();
            }
        }
    } else {
        None
    };
    let mut response = if mode == Mode::Modified {
        // Hyper supplies the current response Date. Expires is deliberately
        // stale so this response is retainable only under max-age.
        Response::builder()
            .header(header::LAST_MODIFIED, tag)
            .header(header::EXPIRES, "Thu, 01 Jan 1970 00:00:00 GMT")
            .header(header::CACHE_CONTROL, "private, max-age=21298")
            .header(header::VARY, "Origin")
            .header(header::CONTENT_TYPE, "audio/mp4")
    } else {
        Response::builder()
            .header(header::ETAG, tag)
            .header(header::CONTENT_TYPE, "audio/webm")
    };
    if mode == Mode::NoStore {
        response = response.header(header::CACHE_CONTROL, "private, no-store");
    } else if mode == Mode::MustRevalidate {
        response = response.header(
            header::CACHE_CONTROL,
            "private, max-age=21298, must-revalidate",
        );
    } else if mode == Mode::Aging {
        response = response.header(header::CACHE_CONTROL, "private, max-age=1");
    }
    if let Some(span) = span {
        let start = span.start + u64::from(mode == Mode::InvalidRange);
        response = response.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{total}", span.end - 1),
        );
    }
    let Span { start, end } = span.unwrap_or(Span::whole(total));
    let interrupted =
        mode == Mode::LargeInterrupted || (mode == Mode::LimitedInterrupted && validator.is_some());
    let body = if request.method == Method::HEAD {
        Body::empty()
    } else if interrupted {
        Body::from_stream(async_stream::stream! {
            yield Ok::<_, io::Error>(seek_bytes(start, end.min(start + 12)));
            let permit = gate.acquire().await.unwrap();
            permit.forget();
            yield Err(io::Error::other("fixture disconnected"));
        })
    } else if mode == Mode::LargeStalled || (mode == Mode::WarmBodiesBlocked && start > 0) {
        Body::from_stream(async_stream::stream! {
            gate.acquire().await.unwrap().forget();
            yield Ok::<_, io::Error>(seek_bytes(start, end));
        })
    } else if mode.limited() {
        Body::from_stream(futures_util::stream::iter((start..end).step_by(CHUNK).map(
            move |at| Ok::<_, io::Error>(seek_bytes(at, end.min(at + CHUNK as u64))),
        )))
    } else if mode.large() {
        Body::from(seek_bytes(start, end))
    } else {
        let bytes = &data[start as usize..end as usize];
        if matches!(mode, Mode::Slow | Mode::Aging | Mode::Interrupted) {
            Body::from_stream(async_stream::stream! {
                let (first, rest) = bytes.split_at(bytes.len().min(12));
                yield Ok::<_, io::Error>(Bytes::from_static(first));
                let permit = gate.acquire().await.unwrap();
                permit.forget();
                if mode == Mode::Interrupted {
                    yield Err(io::Error::other("fixture disconnected"));
                } else {
                    yield Ok(Bytes::from_static(rest));
                }
            })
        } else {
            Body::from(bytes)
        }
    };
    if !interrupted && mode != Mode::Interrupted {
        response = response.header(header::CONTENT_LENGTH, end - start);
    }
    response.body(body).unwrap()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap()
}

async fn writers_done(cache: &Cache) {
    let _all = tokio::time::timeout(
        Duration::from_secs(3),
        cache.0.writers.clone().acquire_many_owned(4),
    )
    .await
    .unwrap()
    .unwrap();
}

async fn fetch(client: &reqwest::Client, url: &str, range: &str) -> (StatusCode, Bytes) {
    let response = client
        .get(url)
        .header(header::RANGE, range)
        .send()
        .await
        .unwrap();
    (response.status(), response.bytes().await.unwrap())
}

#[test]
fn writer_absorbs_tls_bursts_and_retains_the_prefix_on_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path().join("cache")).unwrap();
    store.configure(0, 1);
    let span = Span::whole(4 * 1024 * 1024);
    let track = Track::new(
        Identity {
            key: "burst".into(),
            item: "burst".into(),
            kind: Kind::Audio,
            track: json!({"size":span.end}),
        },
        None,
        None,
        store.epoch,
    );
    let (writer, rx, done) = Writer::channel();
    let data = Bytes::from_static(&[0xA5; 16 * 1024]);
    let mut queued = 0;
    loop {
        match writer.push(&data) {
            Ok(()) => queued += data.len() as u64,
            Err(TrySendError::Full(())) => break,
            Err(error) => panic!("writer queue unexpectedly closed: {error}"),
        }
        assert!(queued <= 2 * 1024 * 1024);
    }
    assert!(queued >= 1024 * 1024);
    writer.finish(End::Abandoned);

    let revision = Revision {
        total: span.end,
        validator: Some("\"burst\"".into()),
        mime: None,
        expires: None,
        must_revalidate: false,
    };
    let store = Mutex::new(store);
    write_range(&store, &track, revision, span, rx, done).unwrap();
    let entry = store.lock().unwrap().find("burst").unwrap();
    assert_eq!(entry.ranges, [Span::whole(queued)]);
    let mut recorded = [0; 16];
    entry
        .file
        .open()
        .unwrap()
        .read_exact_at(&mut recorded, queued - 16)
        .unwrap();
    assert_eq!(recorded, [0xA5; 16]);
}

#[test]
fn writer_byte_budget_is_independent_of_queue_slots() {
    let (writer, mut rx, _done) = Writer::channel();
    let data = Bytes::from_static(&[1; CHUNK]);
    for _ in 0..WRITE_SLACK / CHUNK {
        writer.push(&data).unwrap();
    }
    assert!(matches!(writer.push(&data), Err(TrySendError::Full(()))));
    drop(rx.try_recv().unwrap());
    writer.push(&data).unwrap();
}

fn expire_saved_tracks(dir: &tempfile::TempDir) {
    rusqlite::Connection::open(dir.path().join("cache/index.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE media SET detail=json_set(detail, '$.revision.expires', 1)",
            [],
        )
        .unwrap();
}

#[tokio::test]
async fn expired_complete_media_replays_and_downloads_after_restart_while_partial_needs_origin() {
    let fixture = Fixture::new(Mode::Modified).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let audio = fixture.track("251", 0);
    let mut combined = fixture.track("22", 720);
    combined["audio_codec"] = json!("mp4a.40.2");
    for (id, tracks) in [
        ("audio", json!({"audio":audio})),
        ("combined", json!({"video":combined})),
        (
            "split",
            json!({"video":fixture.track("136",720), "audio":audio}),
        ),
    ] {
        let media = cache.prepare(id, tracks, None).await.unwrap();
        for kind in ["video", "audio"] {
            if let Some(url) = media[kind]["url"].as_str() {
                assert_eq!(fetch(&client, url, "bytes=0-").await.1.as_ref(), DATA);
                writers_done(&cache).await;
            }
        }
        cache.release(id).await;
    }
    let partial = fixture.prepare(&cache, "partial").await;
    assert_eq!(
        fetch(&client, &partial, "bytes=0-9").await.1.as_ref(),
        &DATA[..10]
    );
    writers_done(&cache).await;
    cache.release("partial").await;
    cache.shutdown().await.unwrap();

    let db = rusqlite::Connection::open(dir.path().join("cache/index.sqlite3")).unwrap();
    db.execute(
        "UPDATE media SET detail=json_set(json_remove(detail, '$.revision.must_revalidate'),
                                         '$.revision.expires', 1)",
        [],
    )
    .unwrap();
    drop(db);
    *fixture.mode.lock().unwrap() = Mode::Expired;
    fixture.log.lock().unwrap().clear();

    let cache = fixture.open(&dir).await;
    let ids = ["audio", "combined", "split", "partial"].map(str::to_owned);
    let coverage_ids = Arc::new(HashSet::from(ids.clone()));
    let complete = HashSet::from(["audio", "combined", "split"]);
    for (mode, audio_coverage) in [
        (Replay::Video, Coverage::Partial),
        (Replay::AudioScenes, Coverage::Full),
    ] {
        let (stats, (coverage, downloads)) = cache
            .stats_with_coverage(coverage_ids.clone(), mode, |_, _| Some(0))
            .await;
        assert_eq!(stats["entries"], 3);
        assert_eq!(
            coverage,
            HashMap::from([
                ("audio".into(), audio_coverage),
                ("combined".into(), Coverage::Full),
                ("split".into(), Coverage::Full),
            ])
        );
        assert_eq!(
            downloads.keys().map(String::as_str).collect::<HashSet<_>>(),
            complete
        );
    }
    let check_track = |track: DownloadTrack, kind| {
        assert_eq!(track.kind, kind);
        let mut bytes = Vec::new();
        track.open().unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.as_slice(), DATA);
    };
    for mode in [DownloadMode::Media, DownloadMode::Audio] {
        let downloads = cache.downloads(ids.to_vec(), mode).await.unwrap();
        assert_eq!(
            downloads.keys().map(String::as_str).collect::<HashSet<_>>(),
            complete
        );
        for (id, download) in downloads {
            match (id.as_str(), mode, download) {
                ("audio", _, Download::Direct(track))
                | ("split", DownloadMode::Audio, Download::Direct(track)) => {
                    check_track(track, Kind::Audio);
                }
                ("combined", DownloadMode::Media, Download::Direct(track)) => {
                    check_track(track, Kind::Combined);
                }
                ("combined", DownloadMode::Audio, Download::ExtractAudio { track, codec }) => {
                    assert_eq!(codec.as_deref(), Some("mp4a.40.2"));
                    check_track(track, Kind::Combined);
                }
                ("split", DownloadMode::Media, Download::Split { video, audio }) => {
                    check_track(video, Kind::Video);
                    check_track(audio, Kind::Audio);
                }
                _ => panic!("Unexpected download for {id}"),
            }
        }
    }
    assert!(
        cache
            .has_replay("split", Replay::Video, |_, _| Some(0))
            .await
    );
    assert!(
        !cache
            .has_replay("partial", Replay::Audio, |_, _| Some(0))
            .await
    );

    let media = cache
        .lookup("split", Replay::Video, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    assert_eq!(media["cache_status"], "Cached");
    for (kind, range, expected) in [
        ("video", "bytes=13-26", &DATA[13..27]),
        ("audio", "bytes=-8", &DATA[DATA.len() - 8..]),
    ] {
        let url = media[kind]["url"].as_str().unwrap();
        let (status, data) = fetch(&client, url, range).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(data.as_ref(), expected);
    }
    assert!(fixture.log().is_empty());
    cache.release("split").await;

    let url = fixture.prepare(&cache, "partial").await;
    assert_eq!(
        fetch(&client, &url, "bytes=0-").await.0,
        StatusCode::FORBIDDEN
    );
    assert!(
        !cache
            .has_replay("partial", Replay::Audio, |_, _| Some(0))
            .await
    );
    cache.release("partial").await;
    *fixture.mode.lock().unwrap() = Mode::Modified;
    fixture.log.lock().unwrap().clear();
    let url = fixture.prepare(&cache, "partial").await;
    assert_eq!(fetch(&client, &url, "bytes=0-").await.1.as_ref(), DATA);
    assert_eq!(
        fixture.log(),
        [
            (None, None),
            (Some("bytes=10-61".into()), Some(MODIFIED.into())),
        ]
    );
    assert_eq!(fixture.log.lock().unwrap()[0].method, Method::HEAD);
}

#[tokio::test]
async fn expired_must_revalidate_media_needs_revalidation_before_replay_or_download() {
    let fixture = Fixture::new(Mode::MustRevalidate).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    for id in ["same", "changed", "denied", "restricted"] {
        let url = fixture.prepare(&cache, id).await;
        if id == "denied" {
            // A restrictive middle response must constrain the whole track,
            // even when earlier and later ranges omit the directive.
            for (mode, range, expected) in [
                (Mode::Ranges, "bytes=0-9", &DATA[..10]),
                (Mode::MustRevalidate, "bytes=10-19", &DATA[10..20]),
                (Mode::Ranges, "bytes=20-", &DATA[20..]),
            ] {
                *fixture.mode.lock().unwrap() = mode;
                assert_eq!(fetch(&client, &url, range).await.1.as_ref(), expected);
                writers_done(&cache).await;
            }
            *fixture.mode.lock().unwrap() = Mode::MustRevalidate;
        } else {
            assert_eq!(fetch(&client, &url, "bytes=0-").await.1.as_ref(), DATA);
            writers_done(&cache).await;
        }
        cache.release(id).await;
        assert!(cache.has_replay(id, Replay::Audio, |_, _| Some(0)).await);
    }
    cache.shutdown().await.unwrap();
    expire_saved_tracks(&dir);
    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let cache = fixture.open(&dir).await;
    let ids = ["same", "changed", "denied", "restricted"].map(str::to_owned);
    let coverage_ids = Arc::new(HashSet::from(ids.clone()));
    let (stats, (coverage, downloads)) = cache
        .stats_with_coverage(coverage_ids.clone(), Replay::Audio, |_, _| Some(0))
        .await;
    assert_eq!(stats["entries"], 0);
    assert!(coverage.is_empty());
    assert!(downloads.is_empty());
    assert!(
        !cache
            .has_replay("same", Replay::Audio, |_, _| Some(0))
            .await
    );
    for mode in [DownloadMode::Media, DownloadMode::Audio] {
        let downloads = cache.downloads(ids.to_vec(), mode).await.unwrap();
        assert!(downloads.is_empty());
    }

    fixture.log.lock().unwrap().clear();
    let url = fixture.prepare(&cache, "same").await;
    assert_eq!(
        fetch(&client, &url, "bytes=5-").await.1.as_ref(),
        &DATA[5..]
    );
    assert_eq!(fixture.log(), [(None, None)]);
    assert_eq!(fixture.log.lock().unwrap()[0].method, Method::HEAD);
    cache.release("same").await;
    assert!(
        cache
            .has_replay("same", Replay::Audio, |_, _| Some(0))
            .await
    );
    for mode in [DownloadMode::Media, DownloadMode::Audio] {
        let downloads = cache.downloads(ids.to_vec(), mode).await.unwrap();
        assert!(matches!(&downloads["same"], Download::Direct(track) if track.kind == Kind::Audio));
        assert_eq!(downloads.len(), 1);
    }

    *fixture.mode.lock().unwrap() = Mode::Changed;
    let url = fixture.prepare(&cache, "changed").await;
    assert_eq!(fetch(&client, &url, "bytes=2-").await.1.as_ref(), &NEW[2..]);
    writers_done(&cache).await;
    cache.release("changed").await;
    assert!(
        !cache
            .has_replay("changed", Replay::Audio, |_, _| Some(0))
            .await
    );

    for (id, mode, status) in [
        ("denied", Mode::Expired, StatusCode::FORBIDDEN),
        ("restricted", Mode::NoStore, StatusCode::PARTIAL_CONTENT),
    ] {
        *fixture.mode.lock().unwrap() = mode;
        let url = fixture.prepare(&cache, id).await;
        assert_eq!(fetch(&client, &url, "bytes=0-").await.0, status);
        cache.release(id).await;
        assert!(!cache.has_replay(id, Replay::Audio, |_, _| Some(0)).await);
    }
    cache.shutdown().await.unwrap();
    let reopened = fixture.open(&dir).await;
    assert!(
        reopened
            .has_replay("same", Replay::Audio, |_, _| Some(0))
            .await
    );
    let (stats, (_, downloads)) = reopened
        .stats_with_coverage(coverage_ids, Replay::Audio, |_, _| Some(0))
        .await;
    assert_eq!(stats["entries"], 1);
    assert!(downloads.contains_key("same"));
    assert_eq!(downloads.len(), 1);
    for mode in [DownloadMode::Media, DownloadMode::Audio] {
        let downloads = reopened.downloads(ids.to_vec(), mode).await.unwrap();
        assert!(downloads.contains_key("same"));
        assert_eq!(downloads.len(), 1);
    }
}

#[tokio::test]
async fn interrupted_body_keeps_a_validated_prefix_for_the_next_range() {
    let fixture = Fixture::new(Mode::Interrupted).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "interrupted").await;
    let client = client();
    let mut response = client
        .get(&url)
        .header(header::RANGE, "bytes=0-")
        .send()
        .await
        .unwrap();
    let first = response.chunk().await.unwrap().unwrap();
    assert_eq!(first.as_ref(), &DATA[..12]);
    fixture.gate.add_permits(1);
    assert!(response.bytes().await.is_err());
    writers_done(&cache).await;
    let stats = cache.stats().await;
    assert_eq!(stats["status"], "Partially cached");
    assert_eq!(stats["reason"], "Origin interrupted the media response");

    *fixture.mode.lock().unwrap() = Mode::Ranges;
    assert_eq!(
        fetch(&client, &url, "bytes=4-").await,
        (StatusCode::PARTIAL_CONTENT, Bytes::from_static(&DATA[4..]))
    );
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=12-61".into()), Some("\"old\"".into()))
    );
    writers_done(&cache).await;
    assert!(
        cache
            .lookup("interrupted", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_some()
    );
}

#[tokio::test]
async fn shutdown_drains_an_active_writer_and_releases_the_cache_lock() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();

    let url = fixture.prepare(&cache, "complete").await;
    assert_eq!(fetch(&client, &url, "bytes=0-").await.1.as_ref(), DATA);
    writers_done(&cache).await;
    cache.release("complete").await;
    let hit = cache
        .lookup("complete", Replay::Audio, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    let cached_response = client
        .get(hit["audio"]["url"].as_str().unwrap())
        .send()
        .await
        .unwrap();

    *fixture.mode.lock().unwrap() = Mode::Slow;
    let pending_url = fixture.prepare(&cache, "pending").await;
    let mut pending_response = client.get(pending_url).send().await.unwrap();
    let prefix = pending_response.chunk().await.unwrap().unwrap();
    assert_eq!(prefix.as_ref(), &DATA[..12]);

    // Neither a paused client nor a remaining Cache clone/lease may keep the index locked.
    tokio::time::timeout(Duration::from_secs(3), cache.shutdown())
        .await
        .unwrap()
        .unwrap();
    cache.release("complete").await;
    assert!(cache.clear().await.is_err());
    assert!(pending_response.bytes().await.is_err());
    drop(cached_response);

    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let reopened = fixture.open(&dir).await;
    assert!(
        reopened
            .lookup("complete", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_some()
    );
    let pending_url = fixture.prepare(&reopened, "pending").await;
    assert_eq!(
        fetch(&client, &pending_url, "bytes=4-").await.1.as_ref(),
        &DATA[4..]
    );
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=12-61".into()), Some("\"old\"".into()))
    );
    writers_done(&reopened).await;
}

#[tokio::test]
async fn streaming_coalesces_overlap_then_replays_offline_after_restart() {
    let fixture = Fixture::new(Mode::Slow).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "id").await;
    let client = client();
    let mut first = client.get(&url).send().await.unwrap();
    let prefix = first.chunk().await.unwrap().unwrap();
    assert_eq!(prefix.as_ref(), &DATA[..12]);
    let (status, overlap) = fetch(&client, &url, "bytes=4-9").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(overlap.as_ref(), &DATA[4..10]);
    assert_eq!(fixture.log().len(), 1);
    fixture.gate.add_permits(1);
    assert_eq!(first.bytes().await.unwrap().as_ref(), &DATA[12..]);
    writers_done(&cache).await;
    cache.release("id").await;
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    drop(cache);
    drop(fixture);
    let cache = Cache::open(dir.path().join("cache")).await.unwrap();
    cache.configure(20, 0).await;
    let media = cache
        .lookup("id", Replay::Audio, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    let url = media["audio"]["url"].as_str().unwrap();
    let (status, bytes) = fetch(&client, url, "bytes=-8").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes.as_ref(), &DATA[DATA.len() - 8..]);
    let head = client
        .head(url)
        .header(header::RANGE, "bytes=59-9999")
        .send()
        .await
        .unwrap();
    assert_eq!(head.headers()[header::CONTENT_RANGE], "bytes 59-61/62");
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "3");
    assert!(head.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn combined_video_without_extractor_size_replays_using_origin_size() {
    let fixture = Fixture::new(Mode::Modified).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let mut track = fixture.track("18", 360);
    track["size"] = json!(0);
    let stream = cache
        .prepare("movie", json!({"video":track}), None)
        .await
        .unwrap();
    let (_, bytes) = fetch(
        &client(),
        stream["video"]["url"].as_str().unwrap(),
        "bytes=0-",
    )
    .await;
    assert_eq!(bytes.as_ref(), DATA);
    writers_done(&cache).await;
    cache.release("movie").await;
    drop(cache);
    fixture.server.abort();
    let cache = fixture.open(&dir).await;
    let replay = cache
        .lookup("movie", Replay::Video, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    assert_eq!(replay["video"]["size"], DATA.len());
    let (_, bytes) = fetch(
        &client(),
        replay["video"]["url"].as_str().unwrap(),
        "bytes=20-",
    )
    .await;
    assert_eq!(bytes.as_ref(), &DATA[20..]);
}

#[tokio::test]
async fn partial_seek_uses_only_validated_gaps_and_does_not_splice_new_revision() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "id").await;
    let client = client();
    for (range, want) in [("bytes=0-9", &DATA[..10]), ("bytes=20-", &DATA[20..])] {
        let (status, body) = fetch(&client, &url, range).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body.as_ref(), want);
        writers_done(&cache).await;
    }
    assert!(
        cache
            .lookup("id", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_none()
    );
    cache.release("id").await;
    drop(cache);
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "id").await;
    let (status, body) = fetch(&client, &url, "bytes=21-27").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.as_ref(), &DATA[21..28]);
    assert_eq!(
        fixture.log.lock().unwrap().last().unwrap(),
        &Seen {
            method: Method::HEAD,
            range: None,
            validator: None,
        }
    );
    let (status, body) = fetch(&client, &url, "bytes=4-25").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.as_ref(), &DATA[4..26]);
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=10-19".into()), Some("\"old\"".into()))
    );
    writers_done(&cache).await;
    assert!(
        cache
            .lookup("id", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_some()
    );
    cache.release("id").await;

    let url = fixture.prepare(&cache, "changed").await;
    assert_eq!(
        fetch(&client, &url, "bytes=0-6").await.1.as_ref(),
        &DATA[..7]
    );
    writers_done(&cache).await;
    *fixture.mode.lock().unwrap() = Mode::Changed;
    let (status, body) = fetch(&client, &url, "bytes=2-22").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), NEW);
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=7-22".into()), Some("\"old\"".into()))
    );
    writers_done(&cache).await;
    let media = cache
        .lookup("changed", Replay::Audio, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    let body = client
        .get(media["audio"]["url"].as_str().unwrap())
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), NEW);
}

#[tokio::test]
async fn bounded_cold_video_and_suffix_keep_the_full_downstream_range_with_cache_off() {
    let fixture = Fixture::new(Mode::Limited).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    cache.configure(0, 0).await;
    let client = client();
    let mut track = fixture.track("18", 360);
    track["size"] = json!(0);
    let promoted = cache
        .prepare("limited", json!({"video": track}), None)
        .await
        .unwrap();
    let url = promoted["video"]["url"].as_str().unwrap();

    let response = client.get(url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::CONTENT_RANGE));
    assert_eq!(response.content_length(), Some(LIMITED_TOTAL));
    assert_eq!(
        response.bytes().await.unwrap(),
        seek_bytes(0, LIMITED_TOTAL)
    );

    let suffix = FIXTURE_ORIGIN_LIMIT + 321;
    let start = LIMITED_TOTAL - suffix;
    let response = client
        .get(url)
        .header(header::RANGE, format!("bytes=-{suffix}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.content_length(), Some(suffix));
    assert_eq!(
        response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes {start}-{}/{LIMITED_TOTAL}", LIMITED_TOTAL - 1),
    );
    assert_eq!(
        response.bytes().await.unwrap(),
        seek_bytes(start, LIMITED_TOTAL)
    );
    assert!(!cache.origin_rejected("limited").unwrap().is_cancelled());

    // Turning retention on later must not reveal media written by this lease.
    cache.release("limited").await;
    cache.configure(20, 0).await;
    assert!(
        !cache
            .has_replay("limited", Replay::Video, |_, _| Some(0))
            .await
    );
    assert_eq!(cache.stats().await["entries"], 0);
}

#[tokio::test]
async fn interrupted_bounded_warm_tail_retains_only_the_received_prefix() {
    use futures_util::StreamExt;

    let fixture = Fixture::new(Mode::Limited).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("limited", &media).await.unwrap().unwrap();
    assert_eq!(
        fixture.log().last().unwrap(),
        &(
            Some(format!(
                "bytes={AUDIO_SEEK_PREFIX}-{}",
                AUDIO_SEEK_PREFIX + ORIGIN_CHUNK - 1
            )),
            Some("\"old\"".into()),
        ),
    );
    let promoted = cache
        .prepare_warmed("limited", media, None, Some(warm))
        .await
        .unwrap();
    let url = promoted["audio"]["url"].as_str().unwrap();
    let handle = url.rsplit('/').next().unwrap();
    let track = cache.0.sessions.lock().unwrap().handles[handle].clone();

    *fixture.mode.lock().unwrap() = Mode::LimitedInterrupted;
    let start = AUDIO_SEEK_PREFIX / 2;
    let through = AUDIO_SEEK_PREFIX + 12;
    let request = Request::get("/")
        .header(header::HOST, cache.0.addr.to_string())
        .header(header::RANGE, format!("bytes={start}-"))
        .body(Body::empty())
        .unwrap();
    let response = proxy(
        State(Arc::downgrade(&cache.0)),
        RoutePath(handle.to_owned()),
        request,
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes {start}-{}/{LIMITED_TOTAL}", LIMITED_TOTAL - 1),
    );
    let mut body = response.into_body().into_data_stream();
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while (received.len() as u64) < through - start {
            received.extend_from_slice(&body.next().await.unwrap().unwrap());
        }
        fixture.gate.add_permits(1);
        assert!(matches!(body.next().await, Some(Err(_))));
    })
    .await
    .unwrap();
    assert_eq!(received.as_slice(), seek_bytes(start, through).as_ref());
    drop(body);
    drop(
        tokio::time::timeout(
            Duration::from_secs(3),
            cache.0.prefix_jobs.acquire_many(PREFIX_JOBS as u32),
        )
        .await
        .unwrap()
        .unwrap(),
    );
    writers_done(&cache).await;
    assert_eq!(
        cache.0.snapshot(&track, false).await.unwrap().ranges,
        [Span::whole(through)]
    );

    *fixture.mode.lock().unwrap() = Mode::Limited;
    let first_resume = fixture.log().len();
    assert_eq!(
        fetch(&client(), url, &format!("bytes={start}-")).await,
        (
            StatusCode::PARTIAL_CONTENT,
            seek_bytes(start, LIMITED_TOTAL)
        ),
    );
    let (range, validator) = &fixture.log()[first_resume];
    assert!(matches!(range.as_deref().and_then(Range::parse),
        Some(Range::From(at, Some(_))) if at == through));
    assert_eq!(validator.as_deref(), Some("\"old\""));
}

#[tokio::test]
async fn a_superseded_403_does_not_request_fresh_extraction() {
    let fixture = Fixture::new(Mode::ExpiredBlocked).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "might-expire").await;
    let rejected = cache.origin_rejected("might-expire").unwrap();
    let client = client();
    let try_old = fetch(&client, &url, "bytes=0-9");
    let seek = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while fixture.log().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        *fixture.mode.lock().unwrap() = Mode::Ranges;
        assert_eq!(
            fetch(&client, &url, "bytes=20-30").await.1.as_ref(),
            &DATA[20..31]
        );
        fixture.gate.add_permits(1);
    };
    let ((status, _), ()) = tokio::join!(try_old, seek);
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!rejected.is_cancelled());

    *fixture.mode.lock().unwrap() = Mode::Expired;
    assert_eq!(
        fetch(&client, &url, "bytes=42-51").await.0,
        StatusCode::FORBIDDEN
    );
    assert!(rejected.is_cancelled());
    cache.release("might-expire").await;
    fixture.prepare(&cache, "might-expire").await;
    assert!(
        !cache
            .origin_rejected("might-expire")
            .unwrap()
            .is_cancelled()
    );
}

#[tokio::test]
async fn audio_seek_prefix_preserves_the_full_requested_range() {
    let fixture = Fixture::new(Mode::Large).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "seek-prefix").await;
    let start = 123_456;
    let split = start + AUDIO_SEEK_PREFIX;
    let last = LARGE_TOTAL - 1;

    let response = client()
        .get(url)
        .header(header::RANGE, format!("bytes={start}-"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes {start}-{last}/{LARGE_TOTAL}"),
    );
    assert_eq!(
        response.bytes().await.unwrap(),
        seek_bytes(start, LARGE_TOTAL)
    );
    assert_eq!(
        fixture.log(),
        [
            (Some(format!("bytes={start}-{}", split - 1)), None),
            (
                Some(format!("bytes={split}-{last}")),
                Some("\"old\"".into())
            ),
        ],
    );
}

#[tokio::test]
async fn audio_seek_without_a_strong_validator_falls_back_to_one_response() {
    let fixture = Fixture::new(Mode::LargeWeak).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "seek-weak").await;
    let start = 123_456;
    let requested = format!("bytes={start}-");
    assert_eq!(
        fetch(&client(), &url, &requested).await,
        (StatusCode::PARTIAL_CONTENT, seek_bytes(start, LARGE_TOTAL)),
    );
    assert_eq!(
        fixture.log(),
        [
            (
                Some(format!("bytes={start}-{}", start + AUDIO_SEEK_PREFIX - 1)),
                None
            ),
            (Some(format!("bytes={start}-{}", LARGE_TOTAL - 1)), None),
        ],
    );
}

#[tokio::test]
async fn interrupted_audio_seek_continuation_does_not_finish_the_range() {
    use futures_util::StreamExt;

    let fixture = Fixture::new(Mode::Large).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "seek-dropped").await;
    let start = 123_456;
    let split = start + AUDIO_SEEK_PREFIX;
    let request = Request::get("/")
        .header(header::HOST, cache.0.addr.to_string())
        .header(header::RANGE, format!("bytes={start}-"))
        .body(Body::empty())
        .unwrap();
    let response = proxy(
        State(Arc::downgrade(&cache.0)),
        RoutePath(url.rsplit('/').next().unwrap().to_owned()),
        request,
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    *fixture.mode.lock().unwrap() = Mode::LargeInterrupted;

    // Change the origin after the prefix headers, but before reading the
    // response body can trigger the continuation.
    let mut body = response.into_body().into_data_stream();
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while received.len() < AUDIO_SEEK_PREFIX as usize + 12 {
            received.extend_from_slice(&body.next().await.unwrap().unwrap());
        }
        fixture.gate.add_permits(1);
        assert!(matches!(body.next().await, Some(Err(_))));
    })
    .await
    .unwrap();
    assert_eq!(received.as_slice(), seek_bytes(start, split + 12).as_ref());
}

#[tokio::test]
async fn partial_seek_resumes_at_first_unread_byte_after_parallel_reader_advances() {
    use futures_util::StreamExt;

    let fixture = Fixture::new(Mode::Large).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "seek").await;
    let client = client();
    let end = LARGE_TOTAL;
    let gap_end = end - 32;
    let gap_start = gap_end - 12 * CHUNK as u64;
    let start = gap_start - 32;
    let exact = |start, end| Range::exact(Span { start, end }).header();

    for (from, to) in [(start, gap_start), (gap_end, end)] {
        assert_eq!(
            fetch(&client, &url, &exact(from, to)).await,
            (StatusCode::PARTIAL_CONTENT, seek_bytes(from, to)),
        );
        writers_done(&cache).await;
    }

    // Poll this response directly so socket buffering cannot advance its playhead.
    let response = proxy(
        State(Arc::downgrade(&cache.0)),
        RoutePath(url.rsplit('/').next().unwrap().to_owned()),
        Request::get("/")
            .header(header::HOST, cache.0.addr.to_string())
            .header(header::RANGE, format!("bytes={start}-"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes {start}-{}/{end}", end - 1),
    );
    let mut body = response.into_body().into_data_stream();
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while received.len() as u64 <= gap_start - start {
            received.extend_from_slice(&body.next().await.unwrap().unwrap());
        }
    })
    .await
    .unwrap();
    let resume = start + received.len() as u64;

    // The second reader shares this gap, then advances well beyond the replay window.
    let remaining_gap = exact(resume, gap_end);
    assert_eq!(
        fetch(&client, &url, &remaining_gap).await,
        (StatusCode::PARTIAL_CONTENT, seek_bytes(resume, gap_end)),
    );
    let requests = fixture.log();
    assert_eq!(
        &requests[2..],
        &[(Some(exact(gap_start, gap_end)), Some("\"old\"".into()))],
    );

    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(bytes) = body.next().await {
            received.extend_from_slice(&bytes.unwrap());
        }
    })
    .await
    .unwrap();
    assert_eq!(received.as_slice(), seek_bytes(start, end).as_ref());
    assert_eq!(
        &fixture.log()[requests.len()..],
        &[(Some(remaining_gap), Some("\"old\"".into()))],
    );
}

#[tokio::test]
async fn last_modified_ranges_resume_after_restart_without_crossing_origin_variants() {
    let fixture = Fixture::new(Mode::Modified).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let origin = Some("https://www.youtube.com");
    let id = "last-modified";
    let url = fixture.prepare_with_origin(&cache, id, origin).await;
    assert_eq!(
        fetch(&client, &url, "bytes=0-9").await.1.as_ref(),
        &DATA[..10]
    );
    writers_done(&cache).await;
    cache.release(id).await;
    drop(cache);

    let cache = fixture.open(&dir).await;
    let url = fixture
        .prepare_with_origin(&cache, id, Some("https://music.youtube.com"))
        .await;
    assert_eq!(
        fetch(&client, &url, "bytes=4-9").await.1.as_ref(),
        &NEW[4..10]
    );
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=4-9".into()), None)
    );
    writers_done(&cache).await;
    cache.release(id).await;

    let url = fixture.prepare_with_origin(&cache, id, origin).await;
    let (status, body) = fetch(&client, &url, "bytes=4-").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.as_ref(), &DATA[4..]);
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=10-61".into()), Some(MODIFIED.into()))
    );
    writers_done(&cache).await;
    cache.release(id).await;
    drop(cache);
    drop(fixture);

    let cache = Cache::open(dir.path().join("cache")).await.unwrap();
    cache.configure(20, 0).await;
    let hit = cache
        .lookup(id, Replay::Audio, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    let (status, body) = fetch(&client, hit["audio"]["url"].as_str().unwrap(), "bytes=0-").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.as_ref(), DATA);
}

#[tokio::test]
async fn ignores_unsound_ranges_and_honors_retention_and_source_errors() {
    let fixture = Fixture::new(Mode::Ignore).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let url = fixture.prepare(&cache, "ignored").await;
    let (status, body) = fetch(&client, &url, "bytes=9-17").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), DATA);
    assert_eq!(fixture.log().len(), 1);
    writers_done(&cache).await;
    assert!(
        cache
            .lookup("ignored", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_some()
    );
    cache.release("ignored").await;

    for (mode, id, range, status) in [
        (
            Mode::InvalidRange,
            "invalid",
            "bytes=2-9",
            StatusCode::BAD_GATEWAY,
        ),
        (
            Mode::NoStore,
            "restricted",
            "bytes=0-",
            StatusCode::PARTIAL_CONTENT,
        ),
        (Mode::Weak, "weak", "bytes=3-9", StatusCode::PARTIAL_CONTENT),
        (Mode::Weak, "weak", "bytes=0-2", StatusCode::PARTIAL_CONTENT),
        (Mode::Weak, "weak", "bytes=10-", StatusCode::PARTIAL_CONTENT),
        (Mode::Expired, "expired", "bytes=0-", StatusCode::FORBIDDEN),
        (
            Mode::Redirect,
            "redirect",
            "bytes=0-",
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        *fixture.mode.lock().unwrap() = mode;
        let url = fixture.prepare(&cache, id).await;
        let (got, bytes) = fetch(&client, &url, range).await;
        assert_eq!(got, status);
        if matches!(mode, Mode::InvalidRange | Mode::Expired | Mode::Redirect) {
            assert!(bytes.is_empty());
        }
        if mode == Mode::InvalidRange {
            assert_eq!(
                cache.stats().await["reason"],
                "Origin returned an invalid media response"
            );
        }
        writers_done(&cache).await;
        assert!(
            cache
                .lookup(id, Replay::Audio, |_, _| Some(0), |_, _| false)
                .await
                .is_none()
        );
        cache.release(id).await;
    }
    *fixture.mode.lock().unwrap() = Mode::Weak;
    let url = fixture.prepare(&cache, "weak-full").await;
    assert_eq!(
        client
            .get(&url)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .as_ref(),
        DATA
    );
    writers_done(&cache).await;
    assert!(
        cache
            .lookup("weak-full", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_some()
    );
}

#[tokio::test]
async fn protects_loopback_and_active_files_and_requires_both_video_tracks() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let media = cache
        .prepare(
            "pair",
            json!({"video":fixture.track("136",720), "audio":fixture.track("251",0)}),
            None,
        )
        .await
        .unwrap();
    let video = media["video"]["url"].as_str().unwrap();
    let audio = media["audio"]["url"].as_str().unwrap();
    for invalid in [
        client.get(format!("{video}?url=http://127.0.0.1")),
        client.get(video).header(header::HOST, "untrusted.example"),
        client
            .get(video)
            .header(header::ORIGIN, "https://untrusted.example"),
        client.get(video).header("sec-fetch-site", "cross-site"),
    ] {
        assert_eq!(
            invalid.send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    assert!(fixture.log().is_empty());
    for range in [
        "bytes=10-1",
        "bytes=0-1,3-4",
        "bytes=-0",
        "bytes=62-",
        "bytes=18446744073709551616-",
    ] {
        let (status, body) = fetch(&client, video, range).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert!(body.is_empty());
    }
    assert_eq!(fetch(&client, audio, "bytes=0-").await.1.as_ref(), DATA);
    writers_done(&cache).await;
    assert!(
        cache
            .lookup("pair", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_some()
    );
    assert!(
        cache
            .lookup("pair", Replay::Video, |_, _| Some(0), |_, _| false)
            .await
            .is_none()
    );
    assert_eq!(fetch(&client, video, "bytes=0-").await.1.as_ref(), DATA);
    writers_done(&cache).await;
    let below_480 = |kind, track: &Value| {
        (kind == Kind::Audio || track["height"].as_u64().is_some_and(|height| height <= 480))
            .then_some(0)
    };
    assert!(
        cache
            .lookup("pair", Replay::Video, below_480, |_, _| false)
            .await
            .is_none()
    );
    let before = cache.stats().await;
    assert!(!cache.has_replay("pair", Replay::Video, below_480).await);
    assert!(
        cache
            .has_replay("pair", Replay::Video, |_, _| Some(0))
            .await
    );
    let after = cache.stats().await;
    for field in ["hits", "misses", "status"] {
        assert_eq!(after[field], before[field]);
    }
    let hit = cache
        .lookup("pair", Replay::Video, |_, _| Some(0), |_, _| true)
        .await
        .unwrap();
    assert_eq!(hit["video_heights"], json!([720]));
    assert!(hit["audio"]["url"].is_string());
    let pinned = hit["video"]["url"].as_str().unwrap();
    let strict = cache
        .lookup("pair", Replay::Audio, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    assert!(strict["preview_url"].is_null());
    let scenes = cache
        .lookup("pair", Replay::AudioScenes, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    assert!(scenes["video"].is_null());
    let preview = scenes["preview_url"].as_str().unwrap();
    let requests = fixture.log().len();
    assert_eq!(
        fetch(&client, preview, "bytes=4-10").await.1.as_ref(),
        &DATA[4..11]
    );
    assert_eq!(fixture.log().len(), requests);
    cache.clear().await.unwrap();
    assert!(
        cache
            .lookup("pair", Replay::Video, |_, _| Some(0), |_, _| false)
            .await
            .is_none()
    );
    assert_eq!(
        fetch(&client, pinned, "bytes=4-10").await.1.as_ref(),
        &DATA[4..11]
    );
    cache.release("pair").await;
    assert_eq!(
        client.get(pinned).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(cache.stats().await["used"], 0);
}

#[tokio::test]
async fn replays_the_best_measured_complete_track_under_the_ceiling() {
    use crate::source::VideoPolicy;

    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    for (format, height, fps, codec) in [
        ("low", 360, 24, "avc1"),
        ("best", 480, 30, "avc1"),
        ("no-audio", 720, 30, "avc1"),
        ("fast", 720, 60, "avc1"),
        ("unsupported", 720, 30, "av01"),
        ("above", 1080, 30, "avc1"),
        ("full-rate", 1080, 60, "avc1"),
        ("software", 1080, 60, "vp09.00"),
    ] {
        let mut track = fixture.track(format, height);
        track["fps"] = json!(fps);
        track["codec"] = json!(codec);
        track["audio_codec"] = json!("mp4a.40.2");
        let audio = (format == "no-audio").then(|| fixture.track("251", 0));
        let media = cache
            .prepare("variants", json!({"video":track, "audio":audio}), None)
            .await
            .unwrap();
        let url = media["video"]["url"].as_str().unwrap();
        assert_eq!(fetch(&client, url, "bytes=0-").await.1.as_ref(), DATA);
        writers_done(&cache).await;
        cache.release("variants").await;
    }
    drop(cache);
    drop(fixture);
    let cache = Cache::open(dir.path().join("cache")).await.unwrap();
    cache.configure(20, 0).await;
    let mut device = json!({"display":true, "recommended":"video", "max_height":1080, "fps":60,
        "codecs":[{"name":"h264","status":"verified","hardware":true,"height":720,"fps":30},
            {"name":"vp9","status":"verified","hardware":false,"height":1080,"fps":60}]});
    let priority = |device: &Value, hwdec| {
        let video = VideoPolicy::new(&json!({"mode":"auto", "hwdec":hwdec}), device).unwrap();
        move |_: Kind, track: &Value| {
            video.priority(
                track["codec"].as_str().unwrap(),
                track["height"].as_u64().unwrap(),
                track["width"].as_u64().unwrap_or_default(),
                track["fps"].as_f64().unwrap(),
            )
        }
    };
    let hit = cache
        .lookup(
            "variants",
            Replay::Video,
            priority(&device, true),
            |_, _| false,
        )
        .await
        .unwrap();
    assert_eq!(hit["video"]["format"], "best");
    let url = hit["video"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client, url, "bytes=-8").await.1.as_ref(),
        &DATA[DATA.len() - 8..]
    );
    let target = VideoPolicy::new(&json!({"max_height":1080}), &device).unwrap();
    let supported = VideoPolicy::uncapped(&Value::Null, &device).unwrap();
    let explicit = cache
        .lookup(
            "variants",
            Replay::Video,
            move |_, track| target.track_priority(track),
            move |_, track| supported.track_priority(track).is_some(),
        )
        .await
        .unwrap();
    assert_eq!(explicit["video"]["format"], "software");
    assert_eq!(explicit["video_heights"], json!([360, 480, 1080]));

    let software = cache
        .lookup(
            "variants",
            Replay::Video,
            priority(&device, false),
            |_, _| false,
        )
        .await
        .unwrap();
    assert_eq!(software["video"]["format"], "software");

    device["codecs"][0]["height"] = json!(1080);
    device["tests"] = json!([
        {"name":"h264","status":"passed","hardware":true,"height":720,"fps":60},
        {"name":"h264","status":"failed","hardware":true,"height":1080,"fps":60},
    ]);
    let smooth = cache
        .lookup(
            "variants",
            Replay::Video,
            priority(&device, true),
            |_, _| false,
        )
        .await
        .unwrap();
    assert_eq!(smooth["video"]["format"], "fast");

    device["tests"][1]["status"] = json!("passed");
    let full_rate = cache
        .lookup(
            "variants",
            Replay::Video,
            priority(&device, true),
            |_, _| false,
        )
        .await
        .unwrap();
    assert_eq!(full_rate["video"]["format"], "full-rate");

    let audio = cache
        .lookup("variants", Replay::Audio, |_, _| Some(0), |_, _| false)
        .await
        .unwrap();
    assert!(audio["video"].is_null());
    assert_eq!(audio["audio"]["codec"], "mp4a.40.2");
    assert_ne!(audio["audio"]["format"], "no-audio");
    let url = audio["audio"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client, url, "bytes=4-10").await.1.as_ref(),
        &DATA[4..11]
    );
}

#[tokio::test]
async fn offline_replay_prioritizes_nominal_fps_without_exceeding_decode_limits() {
    use crate::source::VideoPolicy;

    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    for (format, height, width, fps, codec) in [
        ("large", 2160, 3840, 30.0, "avc1"),
        ("smooth", 1080, 1920, 60.0, "vp09.00"),
        ("large-smooth", 2160, 3840, 59.94, "vp09.00"),
    ] {
        let mut track = fixture.track(format, height);
        track["width"] = json!(width);
        track["fps"] = json!(fps);
        track["codec"] = json!(codec);
        track["audio_codec"] = json!("mp4a.40.2");
        let media = cache
            .prepare("variants", json!({"video":track}), None)
            .await
            .unwrap();
        let url = media["video"]["url"].as_str().unwrap();
        assert_eq!(fetch(&client, url, "bytes=0-").await.1.as_ref(), DATA);
        writers_done(&cache).await;
        cache.release("variants").await;
    }
    cache.shutdown().await.unwrap();
    drop(cache);
    drop(fixture);
    let cache = Cache::open(dir.path().join("cache")).await.unwrap();
    cache.configure(20, 0).await;

    let mut device = json!({
        "display":true, "recommended":"video", "display_refresh":59.94,
        "codecs":[{"name":"h264","status":"verified","hardware":true,"height":2160,"fps":30},
            {"name":"vp9","status":"verified","hardware":false,"height":1080,"fps":60}]
    });
    let replay = async |mode, device: &Value| {
        let policy = VideoPolicy::new(&Value::Null, device).unwrap();
        let hit = cache
            .lookup(
                "variants",
                mode,
                move |_, track| policy.track_priority(track),
                |_, _| false,
            )
            .await
            .unwrap();
        cache.release("variants").await;
        hit["video"]["format"].clone()
    };
    assert_eq!(replay(Replay::Video, &device).await, "large");
    assert_eq!(replay(Replay::VideoFps, &device).await, "smooth");
    device["codecs"][1]["height"] = json!(2160);
    assert_eq!(replay(Replay::VideoFps, &device).await, "large-smooth");
    device["display_refresh"] = json!(50);
    assert_eq!(replay(Replay::VideoFps, &device).await, "large");
}

#[tokio::test]
async fn recovers_abandoned_and_truncated_files_and_forwards_on_disk_error() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    let cache = fixture.open(&dir).await;
    let url = fixture.prepare(&cache, "id").await;
    let client = client();
    assert_eq!(fetch(&client, &url, "bytes=0-").await.1.as_ref(), DATA);
    writers_done(&cache).await;
    cache.release("id").await;
    cache.shutdown().await.unwrap();
    expire_saved_tracks(&dir);
    let media = root.join("media");
    let cached = std::fs::read_dir(&media)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(cached)
        .unwrap();
    let orphan = media.join(format!("{}.track", random_name()));
    std::fs::write(&orphan, DATA).unwrap();
    let unrelated = media.join("keep");
    std::fs::write(&unrelated, DATA).unwrap();
    let cache = fixture.open(&dir).await;
    assert!(
        cache
            .lookup("id", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_none()
    );
    assert!(!orphan.exists());
    assert_eq!(std::fs::read(&unrelated).unwrap(), DATA);
    let url = fixture.prepare(&cache, "broken").await;
    std::fs::rename(&media, root.join("aside")).unwrap();
    std::fs::File::create(&media)
        .unwrap()
        .write_all(b"not a directory")
        .unwrap();
    assert_eq!(fetch(&client, &url, "bytes=0-").await.1.as_ref(), DATA);
    writers_done(&cache).await;
    assert!(
        cache
            .lookup("broken", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_none()
    );
    assert_eq!(cache.stats().await["status"], "Streaming");
}

async fn seed_ranges(cache: &Cache, client: &reqwest::Client, url: &str, ranges: &[&str]) {
    for range in ranges {
        assert_eq!(
            fetch(client, url, range).await.0,
            StatusCode::PARTIAL_CONTENT
        );
        writers_done(cache).await;
    }
}

async fn wait_for_replay(cache: &Cache, id: &str, mode: Replay) -> Value {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let Some(media) = cache.lookup(id, mode, |_, _| Some(0), |_, _| false).await {
                return media;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("released item was not completed")
}

async fn wait_for_repair_request(fixture: &Fixture, wanted: &str, since: usize) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while !fixture
            .log()
            .iter()
            .skip(since)
            .any(|(range, validator)| range.as_deref() == Some(wanted) && validator.is_some())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("completion did not reach the blocked origin");
}

#[tokio::test]
async fn both_warmed_tracks_play_before_continuation_headers_and_become_replayable() {
    let fixture = Fixture::new(Mode::LargeBlocked).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    fixture.prepare(&cache, "playing").await;
    let before = cache.stats().await;
    let media = json!({
        "item": {"duration": 1202.0},
        "video": fixture.track("137", 480),
        "audio": fixture.track("251", 0)
    });
    // Prefix fetches and validation are each concurrent across the two tracks.
    let unblock = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            for count in [2, 4] {
                while fixture.log().len() < count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                fixture.gate.add_permits(2);
            }
        })
        .await
        .unwrap();
    };
    let (warm, ()) = tokio::join!(cache.warm_start("pair", &media), unblock);
    let warm = warm.unwrap().unwrap();
    assert_eq!(
        fixture.log(),
        [
            (Some("bytes=0-1048575".into()), None),
            (Some("bytes=0-1048575".into()), None),
            (Some("bytes=1048576-2097151".into()), Some("\"old\"".into())),
            (Some("bytes=1048576-2097151".into()), Some("\"old\"".into())),
        ]
    );
    let after = cache.stats().await;
    for field in ["entries", "hits", "misses", "status"] {
        assert_eq!(before[field], after[field]);
    }
    {
        let sessions = cache.0.sessions.lock().unwrap();
        assert_eq!(sessions.latest.as_deref(), Some("playing"));
        assert_eq!(sessions.handles.len(), 1);
    }
    let promoted = cache
        .prepare_warmed("pair", media, None, Some(warm))
        .await
        .unwrap();
    let video = promoted["video"]["url"].as_str().unwrap();
    let audio = promoted["audio"]["url"].as_str().unwrap();
    assert_eq!(
        client.head(video).send().await.unwrap().status(),
        StatusCode::OK
    );
    let head = client
        .head(video)
        .header(header::RANGE, "bytes=-16")
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        head.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!(
            "bytes {}-{}/{}",
            LARGE_TOTAL - 16,
            LARGE_TOTAL - 1,
            LARGE_TOTAL
        )
    );
    let outside = client
        .get(audio)
        .header(header::RANGE, format!("bytes={LARGE_TOTAL}-"))
        .send()
        .await
        .unwrap();
    assert_eq!(outside.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    let prefix_writes = cache.0.prefix_writes.acquire().await.unwrap();
    let probe = fetch(&client, audio, "bytes=3-17").await;
    assert_eq!(probe.1, seek_bytes(3, 18));
    assert_eq!(fixture.log().len(), 4);

    // The demuxer's intro-skip seek lands past the former 256 KiB prefix.
    // The origin is still blocked, so its first bytes must come from memory.
    let seek = 332_215;
    let mut video = client.get(video).send().await.unwrap();
    let mut audio = client
        .get(audio)
        .header(header::RANGE, format!("bytes={seek}-"))
        .send()
        .await
        .unwrap();
    assert_eq!(video.status(), StatusCode::OK);
    assert_eq!(audio.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        audio.headers()[header::CONTENT_RANGE].to_str().unwrap(),
        format!("bytes {seek}-{}/{LARGE_TOTAL}", LARGE_TOTAL - 1)
    );
    for (stream, start) in [(&mut video, 0), (&mut audio, seek)] {
        let first = stream.chunk().await.unwrap().unwrap();
        assert_eq!(first, seek_bytes(start, start + first.len() as u64));
    }
    fixture.gate.add_permits(2);
    for stream in [video, audio] {
        let tail = stream.bytes().await.unwrap();
        assert_eq!(
            tail,
            seek_bytes(LARGE_TOTAL - tail.len() as u64, LARGE_TOTAL)
        );
    }
    // Even when the prefix flushes after both upstream tails, playback does not
    // starve the tail writers and neither representation has a cache hole.
    writers_done(&cache).await;
    drop(prefix_writes);
    let replay = wait_for_replay(&cache, "pair", Replay::Video).await;
    let url = replay["audio"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client, url, "bytes=0-").await.1,
        seek_bytes(0, LARGE_TOTAL)
    );
    assert_eq!(
        &fixture.log()[4..],
        &[
            (Some("bytes=1048576-2097151".into()), Some("\"old\"".into())),
            (Some("bytes=1048576-2097151".into()), Some("\"old\"".into())),
        ]
    );
}

#[tokio::test]
async fn prediction_caps_small_split_tracks_even_with_long_reported_duration() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({
        "item": {"duration": 1202.0},
        "video": fixture.track("137", 480),
        "audio": fixture.track("251", 0)
    });

    assert!(cache.warm_start("short", &media).await.unwrap().is_some());
    let mut requests = fixture.log();
    requests.sort_unstable();
    assert_eq!(
        requests,
        [
            (Some("bytes=0-30".into()), None),
            (Some("bytes=0-30".into()), None),
            (Some("bytes=31-61".into()), Some("\"old\"".into())),
            (Some("bytes=31-61".into()), Some("\"old\"".into())),
        ]
    );
}

#[tokio::test]
async fn warming_only_fills_the_first_hole_in_an_existing_partial() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let url = fixture.prepare(&cache, "partial").await;
    seed_ranges(&cache, &client, &url, &["bytes=0-4", "bytes=12-21"]).await;
    cache.release("partial").await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("partial", &media).await.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("partial", media, None, Some(warm))
        .await
        .unwrap();
    let url = promoted["audio"]["url"].as_str().unwrap();
    assert_eq!(fetch(&client, url, "bytes=3-").await.1.as_ref(), &DATA[3..]);
    assert_eq!(
        &fixture.log()[2..],
        [
            (Some("bytes=5-11".into()), Some("\"old\"".into())),
            (Some("bytes=22-61".into()), Some("\"old\"".into())),
            (Some("bytes=22-61".into()), Some("\"old\"".into())),
        ]
    );
    wait_for_replay(&cache, "partial", Replay::Audio).await;
}

#[tokio::test]
async fn staging_preserves_active_cache_stats_until_the_next_lease_is_activated() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let current = fixture.prepare(&cache, "current").await;
    assert_eq!(fetch(&client, &current, "bytes=0-").await.1.as_ref(), DATA);
    writers_done(&cache).await;

    let next = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("next", &next).await.unwrap().unwrap();
    let staged = cache.stage_warmed("next", next, warm, None).await.unwrap();
    let url = staged["audio"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client, url, "bytes=3-9").await.1.as_ref(),
        &DATA[3..10]
    );
    assert_eq!(cache.stats().await["status"], "Cached");

    cache.activate_staged("next", None);
    let _prefix_jobs = tokio::time::timeout(
        Duration::from_secs(3),
        cache.0.prefix_jobs.acquire_many(PREFIX_JOBS as u32),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cache.stats().await["status"], "Partially cached");
    cache.release("next").await;
    cache.activate_staged("current", None);
    cache.activate_staged("next", None);
    assert_eq!(cache.stats().await["status"], "Cached");
}

#[tokio::test]
async fn changed_continuation_cannot_be_spliced_onto_a_prepared_prefix() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    let since = fixture.log().len();
    *fixture.mode.lock().unwrap() = Mode::ChangedBlocked;
    let client = client();
    let url = promoted["audio"]["url"].as_str().unwrap();
    let mut response = client.get(url).send().await.unwrap();
    let mut received = 0;
    while received < DATA.len() / 2 {
        let chunk = response.chunk().await.unwrap().unwrap();
        assert_eq!(chunk.as_ref(), &DATA[received..received + chunk.len()]);
        received += chunk.len();
    }
    wait_for_repair_request(&fixture, "bytes=31-61", since).await;
    fixture.gate.add_permits(1);
    assert!(response.chunk().await.is_err());
    *fixture.mode.lock().unwrap() = Mode::Changed;
    assert_eq!(fetch(&client, url, "bytes=0-").await.1.as_ref(), NEW);
}

#[tokio::test]
async fn warmed_range_reopens_share_the_tail_and_reuse_its_committed_coverage() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    let url = promoted["audio"]["url"].as_str().unwrap();
    let client = client();

    let since = fixture.log().len();
    *fixture.mode.lock().unwrap() = Mode::RangesBlocked;
    let first = client
        .get(url)
        .header(header::RANGE, "bytes=0-")
        .send()
        .await
        .unwrap();
    wait_for_repair_request(&fixture, "bytes=31-61", since).await;
    let second = client
        .get(url)
        .header(header::RANGE, "bytes=3-")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::PARTIAL_CONTENT);
    fixture.gate.add_permits(1);
    let (a, b) = tokio::join!(first.bytes(), second.bytes());
    assert_eq!(a.unwrap().as_ref(), DATA);
    assert_eq!(b.unwrap().as_ref(), &DATA[3..]);
    wait_for_replay(&cache, "item", Replay::Audio).await;
    assert_eq!(fetch(&client, url, "bytes=9-").await.1.as_ref(), &DATA[9..]);
    assert_eq!(
        &fixture.log()[since..],
        &[(Some("bytes=31-61".into()), Some("\"old\"".into()))]
    );
}

#[tokio::test]
async fn seek_does_not_wait_for_old_warm_headers_or_restore_the_old_revision() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    let client = client();
    let url = promoted["audio"]["url"].as_str().unwrap();

    let since = fixture.log().len();
    *fixture.mode.lock().unwrap() = Mode::RangesBlocked;
    let mut old = client.get(url).send().await.unwrap();
    assert_eq!(old.status(), StatusCode::OK);
    let mut bytes = Vec::new();
    while bytes.len() < 31 {
        bytes.extend_from_slice(&old.chunk().await.unwrap().unwrap());
    }
    wait_for_repair_request(&fixture, "bytes=31-61", since).await;
    *fixture.mode.lock().unwrap() = Mode::Changed;
    let (status, seek) = fetch(&client, url, "bytes=58-61").await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(seek.as_ref(), &NEW[58..]);
    fixture.gate.add_permits(1);

    loop {
        match old.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Err(error) => {
                assert!(!error.is_timeout());
                break;
            }
            Ok(None) => panic!("a seek to the new revision did not retire the old continuation"),
        }
    }
    assert_eq!(bytes.as_slice(), &DATA[..31]);
    assert_eq!(fetch(&client, url, "bytes=0-").await.1.as_ref(), NEW);
}

#[tokio::test]
async fn warmed_audio_seek_does_not_wait_for_a_tail_to_reach_the_offset() {
    let fixture = Fixture::new(Mode::Large).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    let url = promoted["audio"]["url"].as_str().unwrap();
    let client = client();

    let since = fixture.log().len();
    *fixture.mode.lock().unwrap() = Mode::LargeStalled;
    let initial = client.get(url).send().await.unwrap();
    let tail = format!("bytes={AUDIO_SEEK_PREFIX}-{}", LARGE_TOTAL - 1);
    wait_for_repair_request(&fixture, &tail, since).await;

    // An exact reopen shares the tail: its headers confirm the flight has
    // been published, but the origin has not sent a body byte yet.
    let reopen = client
        .get(url)
        .header(
            header::RANGE,
            format!("bytes={AUDIO_SEEK_PREFIX}-{AUDIO_SEEK_PREFIX}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(reopen.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(fixture.log().len(), since + 1);
    drop(reopen);

    // This offset used to fall within the flight's ahead-of-cursor window.
    *fixture.mode.lock().unwrap() = Mode::Large;
    let wanted = "bytes=332215-332246";
    assert_eq!(
        fetch(&client, url, wanted).await,
        (StatusCode::PARTIAL_CONTENT, seek_bytes(332_215, 332_247))
    );
    assert_eq!(
        &fixture.log()[since..],
        &[
            (Some(tail), Some("\"old\"".into())),
            (Some(wanted.into()), None),
        ]
    );

    fixture.gate.add_permits(1);
    assert_eq!(initial.bytes().await.unwrap(), seek_bytes(0, LARGE_TOTAL));
}

#[tokio::test]
async fn activation_keeps_one_validated_track_without_waiting_for_any_tail_body() {
    let fixture = Fixture::new(Mode::WarmBodiesBlocked).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    cache.configure(0, 0).await;
    let mut audio = fixture.track("251", 0);
    audio["headers"]["User-Agent"] = json!("slow audio");
    let media = json!({"video":fixture.track("137", 480), "audio":audio});
    let (activate, playing) = oneshot::channel();
    let warming = cache.warm_start_until("item", &media, async {
        let _ = playing.await;
    });
    let unblock_one = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while fixture.log().len() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Audio headers and the video continuation body both remain
            // blocked. Validation must finish from the video headers alone.
            let spare = cache.0.upstreams.acquire_many(11).await.unwrap();
            drop(spare);
            activate.send(()).unwrap();
        })
        .await
        .unwrap();
    };
    let (warm, ()) = tokio::join!(warming, unblock_one);
    let warm = warm.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    let mut warmed = ["video", "audio"]
        .into_iter()
        .filter(|&field| promoted[field]["warmed"] == true);
    let field = warmed.next().expect("completed track was discarded");
    assert!(warmed.next().is_none());
    let url = promoted[field]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client(), url, "bytes=0-31").await.1,
        seek_bytes(0, 32)
    );
    assert_eq!(fixture.log().len(), 3);
}

#[tokio::test]
async fn warming_rejects_nonzero_403_even_with_the_startup_bytes_on_disk() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let client = client();
    let url = fixture.prepare(&cache, "partial").await;
    seed_ranges(&cache, &client, &url, &["bytes=0-40", "bytes=45-50"]).await;
    cache.release("partial").await;
    let since = fixture.log().len();

    *fixture.mode.lock().unwrap() = Mode::ContinuationForbidden;
    for id in ["cold", "partial"] {
        let Err(error) = cache.warm_start(id, &media).await else {
            panic!("a source forbidding continuation was retained for {id}");
        };
        assert_eq!(error.to_string(), "media URL rejected (HTTP 403)");
        assert!(super::retryable_warm_error(&error));
    }
    assert_eq!(
        &fixture.log()[since..],
        &[
            (Some("bytes=0-30".into()), None),
            (Some("bytes=31-61".into()), Some("\"old\"".into())),
            (Some("bytes=41-44".into()), Some("\"old\"".into())),
        ]
    );

    *fixture.mode.lock().unwrap() = Mode::Ranges;
    assert!(cache.warm_start("partial", &media).await.unwrap().is_some());
    assert_eq!(fixture.log().len(), since + 4);
}

#[tokio::test]
async fn warm_failures_distinguish_rejected_urls_from_unusable_prefixes() {
    let fixture = Fixture::new(Mode::Expired).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let mut media = json!({"audio":fixture.track("251", 0)});
    for mode in [Mode::Expired, Mode::InvalidRange] {
        *fixture.mode.lock().unwrap() = mode;
        let result = cache.warm_start("item", &media).await;
        assert!(
            result.is_err_and(
                |e| super::retryable_warm_error(&e) && !e.to_string().contains("secret")
            )
        );
    }
    fixture.gate.add_permits(1);
    for mode in [Mode::Weak, Mode::NoStore, Mode::Ignore, Mode::Interrupted] {
        *fixture.mode.lock().unwrap() = mode;
        assert!(cache.warm_start("item", &media).await.unwrap().is_none());
    }
    media["live"] = json!(true);
    assert!(cache.warm_start("item", &media).await.unwrap().is_none());
    media["live"] = json!(false);
    media["audio"]["expires"] = json!(1);
    assert!(
        cache
            .warm_start("item", &media)
            .await
            .is_err_and(|e| super::retryable_warm_error(&e))
    );
    media["audio"]["url"] = json!("http://127.0.0.1:1/unapproved");
    assert!(
        cache
            .warm_start("item", &media)
            .await
            .is_err_and(|e| !super::retryable_warm_error(&e))
    );
    assert_eq!(fixture.log().len(), 6);
}

#[tokio::test]
async fn prefix_expiring_before_the_body_finishes_is_not_promoted() {
    let fixture = Fixture::new(Mode::Aging).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let expire = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while fixture.log().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // The origin has sent headers and part of the body while the rest is
        // gated. Its single second of freshness elapses before giving EOF.
        tokio::time::sleep(Duration::from_secs(1)).await;
        fixture.gate.add_permits(1);
    };
    let (warm, ()) = tokio::join!(cache.warm_start("item", &media), expire);
    let warm = warm.unwrap();
    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let promoted = cache
        .prepare_warmed("item", media, None, warm)
        .await
        .unwrap();
    let url = promoted["audio"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client(), url, "bytes=0-15").await.1.as_ref(),
        &DATA[..16]
    );
    assert_eq!(
        fixture.log(),
        [
            (Some("bytes=0-30".into()), None),
            (Some("bytes=0-15".into()), None)
        ]
    );
}

#[tokio::test]
async fn cancelled_prediction_releases_capacity_and_clear_retires_staged_bytes() {
    let fixture = Fixture::new(Mode::LargeBlocked).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let media = json!({"audio":fixture.track("251", 0)});
    {
        let warming = cache.warm_start("item", &media);
        tokio::select! {
            _ = warming => panic!("upstream should still be waiting"),
            result = tokio::time::timeout(Duration::from_secs(2), async {
                while fixture.log().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }) => result.unwrap(),
        }
    }
    *fixture.mode.lock().unwrap() = Mode::Large;
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    cache.clear().await.unwrap();
    *fixture.mode.lock().unwrap() = Mode::Expired;
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    let url = promoted["audio"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client(), url, "bytes=0-15").await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn off_uses_only_exact_source_memory_and_never_starts_persistent_writers() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    cache.configure(0, 0).await;
    let media = json!({"audio":fixture.track("251", 0)});
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    let mut changed = media.clone();
    changed["audio"]["headers"]["User-Agent"] = json!("different");
    let streaming = cache
        .prepare_warmed("item", changed, None, Some(warm))
        .await
        .unwrap();
    *fixture.mode.lock().unwrap() = Mode::Changed;
    let url = streaming["audio"]["url"].as_str().unwrap();
    assert_eq!(
        fetch(&client(), url, "bytes=0-15").await.1.as_ref(),
        &NEW[..16]
    );
    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let warm = cache.warm_start("item", &media).await.unwrap().unwrap();
    let promoted = cache
        .prepare_warmed("item", media, None, Some(warm))
        .await
        .unwrap();
    assert_eq!(promoted["cache_reason"], "Cache is off");
    let url = promoted["audio"]["url"].as_str().unwrap();
    cache.configure(20, 0).await;
    assert_eq!(fetch(&client(), url, "bytes=0-").await.1.as_ref(), DATA);
    assert_eq!(
        fixture.log().last().unwrap(),
        &(Some("bytes=31-61".into()), Some("\"old\"".into()))
    );
    writers_done(&cache).await;
    cache.release("item").await;
    assert_eq!(cache.stats().await["entries"], 0);
}

#[tokio::test]
async fn completed_clip_repairs_both_tracks_while_next_clip_streams() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let pair = cache
        .prepare(
            "pair",
            json!({"video":fixture.track("137", 480), "audio":fixture.track("251", 0)}),
            None,
        )
        .await
        .unwrap();
    let video = pair["video"]["url"].as_str().unwrap();
    let audio = pair["audio"]["url"].as_str().unwrap();
    seed_ranges(&cache, &client, video, &["bytes=0-8", "bytes=16-45"]).await;
    seed_ranges(&cache, &client, audio, &["bytes=0-18", "bytes=30-59"]).await;

    // Leave the final video request open, with bytes still only in its writer.
    // Releasing the clip must finalize that prefix before planning repairs.
    *fixture.mode.lock().unwrap() = Mode::Slow;
    let mut previous = client
        .get(video)
        .header(header::RANGE, "bytes=46-")
        .send()
        .await
        .unwrap();
    assert_eq!(
        previous.chunk().await.unwrap().unwrap().as_ref(),
        &DATA[46..58]
    );
    let next = fixture.prepare(&cache, "next").await;
    let mut next = client.get(next).send().await.unwrap();
    assert_eq!(next.chunk().await.unwrap().unwrap().as_ref(), &DATA[..12]);
    *fixture.mode.lock().unwrap() = Mode::Ranges;

    cache.finished("pair");
    cache.release("pair").await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            wait_for_repair_request(&fixture, "bytes=19-29", 0),
        )
        .await
        .is_err(),
        "completion competed with the next clip's first request"
    );
    let replay = wait_for_replay(&cache, "pair", Replay::Video).await;
    let log = fixture.log();
    let mut repaired = log
        .iter()
        .filter_map(|(range, validator)| {
            validator.as_deref().map(|value| {
                assert_eq!(value, "\"old\"");
                range.as_deref().unwrap()
            })
        })
        .collect::<Vec<_>>();
    repaired.sort_unstable();
    assert_eq!(
        repaired,
        ["bytes=19-29", "bytes=58-61", "bytes=60-61", "bytes=9-15"]
    );
    for field in ["video", "audio"] {
        assert_eq!(
            fetch(&client, replay[field]["url"].as_str().unwrap(), "bytes=0-")
                .await
                .1
                .as_ref(),
            DATA
        );
    }
    assert_eq!(fixture.log(), log);
    assert!(previous.bytes().await.is_err());
    fixture.gate.add_permits(1);
    assert_eq!(next.bytes().await.unwrap().as_ref(), &DATA[12..]);
}

#[tokio::test]
async fn foreground_start_interrupts_a_repair_and_it_resumes_afterward() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let old = fixture.prepare(&cache, "old").await;
    seed_ranges(&cache, &client, &old, &["bytes=0-8", "bytes=23-"]).await;

    // The first repair sends only 12 of its 14 bytes and never unblocks.
    *fixture.mode.lock().unwrap() = Mode::Slow;
    cache.finished("old");
    cache.release("old").await;
    wait_for_repair_request(&fixture, "bytes=9-22", 0).await;

    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let next = fixture.prepare(&cache, "next").await;
    assert_eq!(fetch(&client, &next, "bytes=0-").await.1.as_ref(), DATA);
    let repaired = wait_for_replay(&cache, "old", Replay::Audio).await;
    assert_eq!(
        fixture
            .log()
            .iter()
            .filter(|(range, validator)| {
                range.as_deref() == Some("bytes=9-22") && validator.is_some()
            })
            .count(),
        2
    );
    assert_eq!(
        fetch(
            &client,
            repaired["audio"]["url"].as_str().unwrap(),
            "bytes=0-",
        )
        .await
        .1
        .as_ref(),
        DATA
    );
}

#[tokio::test]
async fn clear_cancels_active_and_queued_completion() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let active = fixture.prepare(&cache, "active").await;
    let queued = fixture.prepare(&cache, "queued").await;
    seed_ranges(&cache, &client, &active, &["bytes=0-8", "bytes=23-"]).await;
    seed_ranges(&cache, &client, &queued, &["bytes=0-18", "bytes=34-"]).await;
    *fixture.mode.lock().unwrap() = Mode::Slow;
    cache.finished("active");
    cache.release("active").await;
    wait_for_repair_request(&fixture, "bytes=9-22", 0).await;

    cache.finished("queued");
    cache.release("queued").await;
    cache.clear().await.unwrap();
    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let fresh = fixture.prepare(&cache, "fresh").await;
    seed_ranges(&cache, &client, &fresh, &["bytes=0-6", "bytes=21-"]).await;
    cache.finished("fresh");
    cache.release("fresh").await;
    // The origin never releases the first repair body. Progress on the new
    // item requires canceling that repair, not just refusing its disk writes.
    wait_for_replay(&cache, "fresh", Replay::Audio).await;
    for id in ["active", "queued"] {
        assert!(!cache.has_replay(id, Replay::Audio, |_, _| Some(0)).await);
    }
    let log = fixture.log();
    let requested = |wanted| {
        log.iter()
            .any(|(range, _)| range.as_deref() == Some(wanted))
    };
    assert!(!requested("bytes=19-33"));
    assert!(requested("bytes=7-20"));
}

#[tokio::test]
async fn starting_the_same_item_again_cancels_its_background_request() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let active = fixture.prepare(&cache, "active").await;
    let queued = fixture.prepare(&cache, "queued").await;
    seed_ranges(&cache, &client, &active, &["bytes=0-8", "bytes=23-"]).await;
    seed_ranges(&cache, &client, &queued, &["bytes=0-18", "bytes=34-"]).await;
    *fixture.mode.lock().unwrap() = Mode::Slow;
    cache.finished("active");
    cache.release("active").await;
    wait_for_repair_request(&fixture, "bytes=9-22", 0).await;
    cache.finished("queued");
    cache.release("queued").await;

    *fixture.mode.lock().unwrap() = Mode::Ranges;
    let resumed = fixture.prepare(&cache, "active").await;
    wait_for_replay(&cache, "queued", Replay::Audio).await;
    assert!(
        !cache
            .has_replay("active", Replay::Audio, |_, _| Some(0))
            .await
    );
    assert_eq!(fetch(&client, &resumed, "bytes=0-").await.1.as_ref(), DATA);
}

#[tokio::test]
async fn completing_audio_leaves_an_unused_video_rendition_partial() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();
    let media = json!({"video":fixture.track("137", 480), "audio":fixture.track("251", 0)});
    let original = cache.prepare("pair", media.clone(), None).await.unwrap();
    seed_ranges(
        &cache,
        &client,
        original["video"]["url"].as_str().unwrap(),
        &["bytes=0-18", "bytes=30-"],
    )
    .await;
    cache.release("pair").await;

    let audio_only = cache.prepare("pair", media, None).await.unwrap();
    seed_ranges(
        &cache,
        &client,
        audio_only["audio"]["url"].as_str().unwrap(),
        &["bytes=0-6", "bytes=21-"],
    )
    .await;
    cache.finished("pair");
    cache.release("pair").await;

    // Waiting on the following repair lets the single worker finish the prior
    // item without reopening it and thereby canceling its remaining tracks.
    let later = fixture.prepare(&cache, "later").await;
    seed_ranges(&cache, &client, &later, &["bytes=0-8", "bytes=10-"]).await;
    cache.played("later").await;
    cache.release("later").await;
    wait_for_replay(&cache, "later", Replay::Audio).await;
    assert!(
        cache
            .has_replay("pair", Replay::Audio, |_, _| Some(0))
            .await
    );
    assert!(
        !cache
            .has_replay("pair", Replay::Video, |_, _| Some(0))
            .await
    );
    assert!(
        !fixture
            .log()
            .iter()
            .any(|(range, _)| range.as_deref() == Some("bytes=19-29"))
    );
}

#[tokio::test]
async fn release_without_eof_repairs_only_small_played_gaps() {
    let fixture = Fixture::new(Mode::Ranges).await;
    let dir = tempfile::tempdir().unwrap();
    let cache = fixture.open(&dir).await;
    let client = client();

    for (id, played, ranges) in [
        ("prefetch-only", false, ["bytes=0-12", "bytes=14-"]),
        ("abandoned", true, ["bytes=0-8", "bytes=23-"]),
        ("one-gap", true, ["bytes=0-8", "bytes=10-"]),
    ] {
        let url = fixture.prepare(&cache, id).await;
        seed_ranges(&cache, &client, &url, &ranges).await;
        if played {
            cache.played(id).await;
        }
        cache.release(id).await;
    }
    let media = wait_for_replay(&cache, "one-gap", Replay::Audio).await;
    let repaired = fixture
        .log()
        .into_iter()
        .filter(|(_, validator)| validator.is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        repaired,
        [(Some("bytes=9-9".into()), Some("\"old\"".into()))]
    );
    for id in ["prefetch-only", "abandoned"] {
        assert!(!cache.has_replay(id, Replay::Audio, |_, _| Some(0)).await);
    }
    assert_eq!(
        fetch(&client, media["audio"]["url"].as_str().unwrap(), "bytes=0-")
            .await
            .1
            .as_ref(),
        DATA
    );
    cache.release("one-gap").await;
    cache.configure(0, 0).await;
    assert_eq!(cache.stats().await["limit"], 0);
    assert!(
        cache
            .lookup("one-gap", Replay::Audio, |_, _| Some(0), |_, _| false)
            .await
            .is_none()
    );
}

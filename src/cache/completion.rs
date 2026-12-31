use super::{
    CHUNK, End, Inner, Kind, Range, Reply, Snapshot, Span, Track, Writer, store, write_file_range,
};
use std::{
    iter,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, watch},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

const EOF_BUDGET: u64 = 128 * 1024 * 1024;
const RELEASE_BUDGET: u64 = 256 * 1024;
// Repair is deliberately smaller than the foreground origin range cap.
const REPAIR_CHUNK: u64 = 1024 * 1024;
const DRAIN_WAIT: Duration = Duration::from_secs(3);
const CAPACITY_WAIT: Duration = Duration::from_secs(3);
const REPAIR_YIELD: Duration = Duration::from_millis(25);
const FETCH_WAIT: Duration = Duration::from_secs(20);
// On a Pi 3, observed healthy cold handoffs can take around two seconds to
// present motion. This window delays only repairs, never either player's I/O.
const HANDOFF_WINDOW: Duration = Duration::from_millis(2500);

pub(super) struct RepairWindow(watch::Sender<Option<Instant>>);

impl Default for RepairWindow {
    fn default() -> Self {
        Self(watch::channel(None).0)
    }
}

impl RepairWindow {
    pub(super) fn defer(&self) {
        self.0
            .send_modify(|until| *until = Some(Instant::now() + HANDOFF_WINDOW));
    }

    async fn quiet(&self) -> watch::Receiver<Option<Instant>> {
        let mut activity = self.0.subscribe();
        loop {
            let until = *activity.borrow_and_update();
            let Some(until) = until.filter(|t| *t > Instant::now()) else {
                return activity;
            };
            tokio::select! {
                biased;
                _ = activity.changed() => {},
                _ = time::sleep_until(until) => {},
            }
        }
    }
}

struct RepairTurn {
    activity: watch::Receiver<Option<Instant>>,
    cancel: CancellationToken,
}

impl RepairTurn {
    fn live(&self) -> bool {
        !self.cancel.is_cancelled() && matches!(self.activity.has_changed(), Ok(false))
    }
}

fn gaps(total: u64, ranges: &[Span]) -> impl Iterator<Item = Span> + '_ {
    iter::once(0)
        .chain(ranges.iter().map(|r| r.end))
        .zip(ranges.iter().map(|r| r.start).chain(iter::once(total)))
        .filter_map(|(start, end)| (start < end).then_some(Span { start, end }))
}

fn repairable(total: u64, ranges: &[Span], finished: bool, budget: u64) -> bool {
    // EOF alone is not evidence of substantial playback: seeking near the end
    // must not turn a short session into a download of almost the whole track.
    let (divisor, max_gaps) = if finished { (4, 32) } else { (50, 4) };
    let limit = budget.min(total / divisor);
    let mut missing = 0;
    for (i, gap) in gaps(total, ranges).enumerate() {
        missing += gap.len();
        if i >= max_gaps || missing > limit {
            return false;
        }
    }
    missing != 0
}

async fn drained(track: &Track) -> bool {
    time::timeout(DRAIN_WAIT, async {
        loop {
            let changed = track.writes_done.notified();
            if track.pending_writes.load(Ordering::Acquire) == 0 {
                return;
            }
            changed.await;
        }
    })
    .await
    .is_ok()
}

impl Inner {
    pub(super) async fn complete(
        self: &Arc<Self>,
        mut tracks: Vec<Arc<Track>>,
        finished: bool,
        cancel: &CancellationToken,
    ) {
        tracks.sort_unstable_by_key(|track| track.identity.kind != Kind::Audio);
        let mut budget = if finished { EOF_BUDGET } else { RELEASE_BUDGET };
        for track in tracks {
            if track.source.is_none() {
                continue;
            }
            let mut file = None;
            while budget > 0 {
                let mut activity = self.repair_window.quiet().await;
                if !drained(&track).await {
                    break;
                }
                let Some(target) = self.snapshot(&track, false).await else {
                    break;
                };
                let total = target.revision.total;
                if let Some(file) = &file {
                    if !Arc::ptr_eq(file, &target.file) {
                        break;
                    }
                } else {
                    if target.revision.validator.is_none()
                        || (track.size() != 0 && track.size() != total)
                        || !repairable(total, &target.ranges, finished, budget)
                    {
                        break;
                    }
                    file = Some(target.file.clone());
                }
                let Some(mut gap) = gaps(total, &target.ranges).next() else {
                    break;
                };
                gap.end = gap.end.min(gap.start.saturating_add(REPAIR_CHUNK));
                if gap.len() > budget {
                    break;
                }
                let turn = RepairTurn {
                    activity: activity.clone(),
                    cancel: cancel.clone(),
                };
                let repaired = tokio::select! {
                    biased;
                    // Re-read coverage after yielding; a canceled writer may
                    // already have committed a fully validated range.
                    _ = activity.changed() => continue,
                    result = time::timeout(FETCH_WAIT, self.repair_chunk(&track, &target, gap, turn)) => {
                        result.unwrap_or(false)
                    }
                };
                if !repaired && matches!(activity.has_changed(), Ok(true)) {
                    continue;
                }
                budget -= gap.len();
                if !repaired {
                    break;
                }
                // During steady playback, leave room for the player's next
                // range. An idle cache can proceed when the disk commit returns.
                if self.sessions.lock().unwrap().latest.is_some() {
                    time::sleep(REPAIR_YIELD).await;
                }
            }
        }
    }

    async fn repair_capacity(&self) -> Option<OwnedSemaphorePermit> {
        // Don't queue on the foreground semaphores. Wait briefly for spare
        // capacity without taking the last available slot.
        time::timeout(CAPACITY_WAIT, async {
            loop {
                if self.upstreams.available_permits() > 1
                    && self.writers.available_permits() > 1
                    && let Ok(permit) = self.upstreams.clone().try_acquire_owned()
                {
                    return permit;
                }
                time::sleep(REPAIR_YIELD).await;
            }
        })
        .await
        .ok()
    }

    async fn repair_chunk(
        &self,
        track: &Arc<Track>,
        target: &Snapshot,
        gap: Span,
        turn: RepairTurn,
    ) -> bool {
        let Some(source) = &track.source else {
            return false;
        };
        let Some(_upstream) = self.repair_capacity().await else {
            return false;
        };
        let expected = &target.revision;
        if !turn.live()
            || expected
                .expires
                .is_some_and(|expires| expires <= store::now())
        {
            return false;
        }
        let response = self
            .origin
            .fetch(source, false, Some(Range::exact(gap)), Some(expected))
            .await;
        let mut media = match response {
            Ok(Reply::Media(media)) => media,
            Ok(Reply::Unsatisfied(total)) if total != expected.total => {
                self.retire_repair_target(track.epoch, target, turn).await;
                return false;
            }
            _ => return false,
        };
        if !media.retain || !media.revision.matches(expected) {
            self.retire_repair_target(track.epoch, target, turn).await;
            return false;
        }
        // Unlike foreground playback, a range repair must never consume a
        // 200 response or start a writer for an inexact Content-Range.
        if !turn.live()
            || !media.partial
            || media.span != gap
            || self.writers.available_permits() <= 1
        {
            return false;
        }
        let Ok(permit) = self.writers.clone().try_acquire_owned() else {
            return false;
        };
        media.revision.expires = expected
            .expires
            .into_iter()
            .chain(media.revision.expires)
            .min();
        let (writer, rx, done) = Writer::channel();
        let writer = RepairWriter(Some(writer));
        let pending = track.pending_write();
        let file = target.file.clone();
        let Some(commit) = self.blocking(move |store| {
            let _permit = permit;
            // Keep the existing file leased. A queued blocking job must never
            // recreate an old revision if this target was retired meanwhile.
            let written = write_file_range(
                &store,
                &pending.0,
                &file,
                media.revision,
                gap,
                rx,
                done,
                || turn.live(),
            );
            written.is_ok() && turn.live()
        }) else {
            return false;
        };
        let complete = writer.transfer(media.response, gap.len()).await;
        // A subsequent snapshot must see committed bytes, not just a queued write.
        commit.await.unwrap_or(false) && complete
    }

    async fn retire_repair_target(&self, epoch: u64, target: &Snapshot, turn: RepairTurn) {
        let key = target.identity.key.clone();
        let file = target.file.clone();
        let _ = self
            .disk(move |store| {
                // An in-flight response must not retire a newer replacement.
                if store.epoch == epoch
                    && store
                        .candidate(&key, true)
                        .is_some_and(|s| Arc::ptr_eq(&s.file, &file))
                    && turn.live()
                {
                    let _ = store.invalidate(&key, epoch);
                }
            })
            .await;
    }
}

struct RepairWriter(Option<Writer>);

impl RepairWriter {
    async fn transfer(mut self, mut response: reqwest::Response, mut remaining: u64) -> bool {
        let writer = self.0.as_ref().unwrap();
        loop {
            let Ok(chunk) = response.chunk().await else {
                return false;
            };
            let Some(mut chunk) = chunk else {
                break;
            };
            let Some(left) = remaining.checked_sub(chunk.len() as u64) else {
                return false;
            };
            remaining = left;
            while !chunk.is_empty() {
                let bytes = chunk.split_to(chunk.len().min(CHUNK));
                let Ok(slot) = writer.queue.reserve().await else {
                    return false;
                };
                let Ok(permit) = writer
                    .slack
                    .clone()
                    .acquire_many_owned(bytes.len() as u32)
                    .await
                else {
                    return false;
                };
                slot.send((bytes, permit));
            }
        }
        if remaining != 0 {
            return false;
        }
        self.0.take().unwrap().finish(End::Complete);
        true
    }
}

impl Drop for RepairWriter {
    fn drop(&mut self) {
        if let Some(writer) = self.0.take() {
            // Cancellation and malformed or truncated repair bodies must not
            // publish a range. Foreground playback may retain a valid prefix.
            writer.finish(End::Invalid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{Cache, Replay, origin::Origin};
    use axum::{
        Router,
        body::Body,
        extract::{Path, State},
        routing::get,
    };
    use bytes::Bytes;
    use http::{HeaderMap, Response, StatusCode, header};
    use serde_json::{Value, json};
    use std::{io, net::Ipv4Addr, sync::Mutex};

    static DATA: [u8; 100] = {
        let mut data = [0; 100];
        let mut i = 0;
        while i < data.len() {
            data[i] = i as u8;
            i += 1;
        }
        data
    };
    const OLD: &str = "\"original\"";

    fn span(start: u64, end: u64) -> Span {
        Span { start, end }
    }

    #[test]
    fn selects_eof_gaps_but_not_a_track_mostly_skipped() {
        let total = 338_244_852;
        let played = [span(0, 5_423_072), span(73_060_534, total)];
        assert!(repairable(total, &played, true, EOF_BUDGET));
        assert!(!repairable(total, &played, false, RELEASE_BUDGET));
        assert!(!repairable(
            total,
            &[span(total - 1024, total)],
            true,
            EOF_BUDGET
        ));
        assert!(!repairable(total, &played, true, 64 * 1024 * 1024));

        let played = [span(3, 10), span(23, 99)];
        assert_eq!(
            gaps(100, &played).collect::<Vec<_>>(),
            [span(0, 3), span(10, 23), span(99, 100)]
        );
        assert!(repairable(100, &[span(0, 99)], false, RELEASE_BUDGET));
        let fragmented: Vec<_> = (0..33).map(|i| span(i * 10, i * 10 + 9)).collect();
        assert!(!repairable(330, &fragmented, true, EOF_BUDGET));
    }

    #[derive(Clone, Copy, Default)]
    enum Mode {
        #[default]
        Exact,
        Ignore,
        WrongRange,
        ShortBody,
        Changed,
        NoStore,
    }

    #[derive(Debug, PartialEq)]
    struct Request {
        stream: String,
        range: String,
        validator: Option<String>,
    }

    #[derive(Default)]
    struct Upstream {
        mode: Mutex<Mode>,
        requests: Mutex<Vec<Request>>,
    }

    struct Fixture {
        cache: Cache,
        upstream: Arc<Upstream>,
        base: String,
        client: reqwest::Client,
        server: tokio::task::JoinHandle<io::Result<()>>,
        _dir: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let upstream = Arc::new(Upstream::default());
            let router = Router::new()
                .route("/{stream}", get(origin_response))
                .with_state(upstream.clone());
            let server = tokio::spawn(async move { axum::serve(listener, router).await });
            let cache =
                Cache::open_inner(dir.path().join("cache"), Origin::new(Some(addr)).unwrap())
                    .await
                    .unwrap();
            cache.configure(20, 0).await;
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap();
            Self {
                cache,
                upstream,
                base: format!("http://{addr}"),
                client,
                server,
                _dir: dir,
            }
        }

        async fn prepare(&self, id: &str, video: bool) -> (Value, Vec<Arc<Track>>) {
            let track = |name, format| json!({"url": format!("{}/{name}", self.base), "format": format, "size": DATA.len()});
            let media = self
                .cache
                .prepare(
                    id,
                    json!({
                        "audio": track("audio", "251"),
                        "video": video.then(|| track("video", "137")),
                    }),
                    None,
                )
                .await
                .unwrap();
            let tracks = self
                .cache
                .0
                .sessions
                .lock()
                .unwrap()
                .handles
                .values()
                .filter(|t| t.identity.item == id)
                .cloned()
                .collect();
            (media, tracks)
        }

        async fn expect_bytes(&self, stream: &Value, wanted: Span) {
            let response = self
                .client
                .get(stream["url"].as_str().unwrap())
                .header(header::RANGE, Range::exact(wanted).header())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            assert_eq!(
                response.bytes().await.unwrap().as_ref(),
                &DATA[wanted.start as usize..wanted.end as usize]
            );
        }

        fn requests(&self) -> Vec<Request> {
            std::mem::take(&mut *self.upstream.requests.lock().unwrap())
        }

        async fn complete(&self, tracks: Vec<Arc<Track>>, finished: bool) {
            // These tests isolate HTTP repair and cache validity; the
            // handoff policy is exercised through Cache::release.
            self.cache.0.repair_window.0.send_replace(None);
            self.cache
                .0
                .complete(tracks, finished, &CancellationToken::new())
                .await;
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn origin_response(
        Path(stream): Path<String>,
        State(upstream): State<Arc<Upstream>>,
        headers: HeaderMap,
    ) -> Response<Body> {
        let range = headers[header::RANGE].to_str().unwrap().to_owned();
        let wanted = Range::parse(&range)
            .unwrap()
            .resolve(DATA.len() as u64)
            .unwrap();
        upstream.requests.lock().unwrap().push(Request {
            stream,
            range,
            validator: headers
                .get(header::IF_RANGE)
                .map(|v| v.to_str().unwrap().to_owned()),
        });

        let mode = *upstream.mode.lock().unwrap();
        let tag = if matches!(mode, Mode::Changed) {
            "\"new\""
        } else {
            OLD
        };
        let mut response = Response::builder().header(header::ETAG, tag);
        let returned = if matches!(mode, Mode::Ignore | Mode::Changed) {
            Span::whole(DATA.len() as u64)
        } else {
            let start = wanted.start + u64::from(matches!(mode, Mode::WrongRange));
            response = response.status(StatusCode::PARTIAL_CONTENT).header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{}", wanted.end - 1, DATA.len()),
            );
            wanted
        };
        if matches!(mode, Mode::NoStore) {
            response = response.header(header::CACHE_CONTROL, "no-store");
        }
        let data = &DATA[returned.start as usize..returned.end as usize];
        if matches!(mode, Mode::ShortBody) {
            // Chunked HTTP framing is complete, but there are fewer bytes than promised.
            let body = Body::from_stream(futures_util::stream::once(async move {
                Ok::<_, io::Error>(Bytes::from_static(&data[..data.len() - 1]))
            }));
            return response.body(body).unwrap();
        }
        response
            .header(header::CONTENT_LENGTH, returned.len())
            .body(Body::from(data))
            .unwrap()
    }

    fn conditional(stream: &str, range: &str) -> Request {
        Request {
            stream: stream.into(),
            range: range.into(),
            validator: Some(OLD.into()),
        }
    }

    #[tokio::test]
    async fn eof_repairs_only_missing_ranges_audio_first_and_replays_offline() {
        let fixture = Fixture::new().await;
        let (media, mut tracks) = fixture.prepare("paired", true).await;
        for (stream, ranges) in [
            ("audio", [span(3, 40), span(54, 97)]),
            ("video", [span(2, 45), span(60, 98)]),
        ] {
            for wanted in ranges {
                fixture.expect_bytes(&media[stream], wanted).await;
            }
        }
        let _ = fixture.requests();
        tracks.sort_unstable_by_key(|t| t.identity.kind == Kind::Audio);
        let _other_writer = fixture.cache.0.writers.clone().try_acquire_owned().unwrap();
        fixture.complete(tracks.clone(), false).await;
        assert!(fixture.requests().is_empty());

        fixture.complete(tracks.clone(), true).await;
        assert_eq!(
            fixture.requests(),
            [
                conditional("audio", "bytes=0-2"),
                conditional("audio", "bytes=40-53"),
                conditional("audio", "bytes=97-99"),
                conditional("video", "bytes=0-1"),
                conditional("video", "bytes=45-59"),
                conditional("video", "bytes=98-99"),
            ]
        );
        fixture.complete(tracks, true).await;
        assert!(fixture.requests().is_empty());
        fixture.server.abort();
        let replay = fixture
            .cache
            .lookup("paired", Replay::Video, |_, _| Some(0), |_, _| false)
            .await
            .unwrap();
        for stream in ["audio", "video"] {
            fixture
                .expect_bytes(&replay[stream], Span::whole(DATA.len() as u64))
                .await;
        }
        assert!(fixture.requests().is_empty());
    }

    #[tokio::test]
    async fn repair_rejects_ignored_inexact_truncated_changed_and_no_store_responses() {
        let fixture = Fixture::new().await;
        for (id, mode, retired) in [
            ("ignore", Mode::Ignore, false),
            ("bad-range", Mode::WrongRange, false),
            ("short-body", Mode::ShortBody, false),
            ("changed", Mode::Changed, true),
            ("no-store", Mode::NoStore, true),
        ] {
            *fixture.upstream.mode.lock().unwrap() = Mode::Exact;
            let (media, tracks) = fixture.prepare(id, false).await;
            fixture.expect_bytes(&media["audio"], span(3, 100)).await;
            let _ = fixture.requests();
            *fixture.upstream.mode.lock().unwrap() = mode;
            fixture.complete(tracks.clone(), true).await;
            assert_eq!(fixture.requests(), [conditional("audio", "bytes=0-2")]);
            assert_eq!(
                fixture
                    .cache
                    .0
                    .snapshot(&tracks[0], false)
                    .await
                    .map(|s| s.ranges),
                (!retired).then(|| vec![span(3, 100)]),
                "{id}",
            );
            if retired {
                fixture.complete(tracks, true).await;
                assert!(fixture.requests().is_empty());
            }
        }
    }
}

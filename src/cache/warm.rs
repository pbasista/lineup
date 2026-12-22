//! A prediction holds at most two bounded prefixes. Its continuation probes
//! do not create a session, media file lease, or writer.
use super::{
    AUDIO_SEEK_PREFIX, Cache, CacheFault, End, Inner, Kind, MediaTrack, Part, Range, Reply,
    Revision, Snapshot, Source, Span, Store, Track, append_parts, origin::Upstream,
    origin_rejects_url, start_write, write_buffers,
};
use anyhow::{Result, bail, ensure};
use bytes::{Bytes, BytesMut};
use serde_json::Value;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};
use tokio_util::task::AbortOnDropHandle;

const VIDEO_PREFIX: u64 = 2 * 1024 * 1024;
// About a minute of typical Opus/AAC. Longer split videos can seek past the
// smaller startup prefix before playback begins, e.g. to skip a sponsor intro.
const SPLIT_AUDIO_PREFIX: u64 = 1024 * 1024;
const LONG_SPLIT_SECONDS: f64 = 120.0;
// One current item and one prediction. Charge retained Bytes clones too, not
// just the prediction that produced them.
pub(super) const PREFIX_BUDGET: usize = 2 * (VIDEO_PREFIX + SPLIT_AUDIO_PREFIX) as usize;
pub(super) const PREFIX_JOBS: usize = 4;
const WARM_TIMEOUT: Duration = Duration::from_secs(8);
const KNOWN_LEASE: Duration = Duration::from_secs(120);
const UNKNOWN_LEASE: Duration = Duration::from_secs(15);

// Only a rejected or stale signed track warrants another extraction.
// Local errors (e.g. failure to validate the media origin) must not retry.
#[derive(Debug)]
enum WarmRejection {
    Expiring,
    Rejected(u16),
    InvalidRange,
    ChangedSize,
}

impl std::fmt::Display for WarmRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expiring => f.write_str("media URL expires too soon"),
            Self::Rejected(status) => write!(f, "media URL rejected (HTTP {status})"),
            Self::InvalidRange => f.write_str("invalid media range response"),
            Self::ChangedSize => f.write_str("media size changed"),
        }
    }
}

impl std::error::Error for WarmRejection {}

pub(crate) fn retryable_warm_error(error: &anyhow::Error) -> bool {
    error.is::<WarmRejection>()
}

pub(crate) struct WarmStart {
    epoch: u64,
    until: Instant,
    tracks: [Option<(String, Source, Prefix)>; 2],
}

#[derive(Clone)]
pub(super) struct Prefix {
    pub revision: Revision,
    pub span: Span,
    pub bytes: Bytes,
}

struct WarmBytes {
    bytes: Bytes,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for WarmBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

pub(super) struct Staged {
    prefix: Prefix,
    snapshot: Option<Arc<Snapshot>>,
    saving: bool,
}

impl Staged {
    pub(super) fn new(prefix: Prefix, snapshot: Option<Snapshot>) -> Self {
        let mut staged = Self {
            prefix,
            snapshot: None,
            saving: false,
        };
        staged.update(snapshot);
        staged
    }

    fn update(&mut self, snapshot: Option<Snapshot>) {
        let Some(snapshot) = snapshot.filter(|s| s.revision.matches(&self.prefix.revision)) else {
            return;
        };
        let covered = &snapshot.ranges;
        let span = self.prefix.span;
        self.saving |= covered
            .iter()
            .any(|r| r.start <= span.start && r.end >= span.end);
        if covered.as_slice() == [Span::whole(snapshot.revision.total)] {
            // Complete entries need no duplicate in-memory copy. Existing
            // readers retain their own slice until its delivery.
            self.prefix.span = Span::whole(0);
            self.prefix.bytes = Bytes::new();
        }
        self.snapshot = Some(Arc::new(snapshot));
    }
}

impl WarmStart {
    pub(super) fn take(&mut self, input: &MediaTrack, enabled: bool, epoch: u64) -> Option<Prefix> {
        if self.epoch != epoch || Instant::now() >= self.until {
            return None;
        }
        let (_, _, prefix) = self
            .tracks
            .iter_mut()
            .find(|slot| {
                slot.as_ref().is_some_and(|(key, source, _)| {
                    *key == input.identity.key && *source == input.source
                })
            })?
            .take()?;
        (prefix.revision.fresh() && (enabled || prefix.span.start == 0)).then_some(prefix)
    }
}

struct Candidate {
    input: MediaTrack,
    span: Span,
    expected: Option<Revision>,
    cached: Vec<Span>,
}

impl Candidate {
    fn new(input: MediaTrack, cached: Option<Snapshot>, long_split: bool) -> Option<Self> {
        let size = cached.as_ref().map_or_else(
            || input.identity.track["size"].as_u64().unwrap_or_default(),
            |snapshot| snapshot.revision.total,
        );
        let limit = match input.identity.kind {
            Kind::Audio if long_split => SPLIT_AUDIO_PREFIX,
            Kind::Audio => AUDIO_SEEK_PREFIX,
            _ => VIDEO_PREFIX,
        };
        // Even a very short track must not turn a prediction into a download.
        let mut end = if size == 0 {
            limit
        } else {
            limit.min(size / 2)
        };
        if end == 0 {
            return None;
        }
        let mut start = 0;
        let (expected, cached) = if let Some(snapshot) = cached {
            if snapshot.ranges == [Span::whole(snapshot.revision.total)] {
                return None;
            }
            // Fill at most the first hole. When the disk prefix is already
            // large enough, the only request will be the continuation itself.
            let mut ranges = snapshot.ranges.iter();
            let mut next = ranges.next();
            if let Some(prefix) = next.filter(|s| s.start == 0) {
                start = prefix.end.min(end);
                next = ranges.next();
            }
            if let Some(next) = next {
                end = end.min(next.start);
            }
            (Some(snapshot.revision), snapshot.ranges)
        } else {
            (None, Vec::new())
        };
        Some(Self {
            input,
            span: Span { start, end },
            expected,
            cached,
        })
    }

    fn continuation(&self, total: u64) -> Option<Span> {
        // Bytes before span.end are either on disk or in the warmed span.
        // Skip any further adjoining disk coverage and stop at the next hole's end.
        let mut start = self.span.end;
        for cached in &self.cached {
            if cached.start > start {
                return Some(Span {
                    start,
                    end: cached.start,
                });
            }
            start = start.max(cached.end);
        }
        (start < total).then_some(Span { start, end: total })
    }
}

impl Cache {
    #[cfg(test)]
    pub(crate) async fn warm_start(&self, id: &str, media: &Value) -> Result<Option<WarmStart>> {
        self.warm_start_until(id, media, std::future::pending())
            .await
    }

    pub(crate) async fn warm_start_until(
        &self,
        id: &str,
        media: &Value,
        stop: impl Future<Output = ()>,
    ) -> Result<Option<WarmStart>> {
        let Ok(_one) = self.0.warming.try_acquire() else {
            return Ok(None);
        };
        let cache = &self.0;
        let until = Instant::now()
            + if crate::source::reusable_media(media, false) {
                KNOWN_LEASE
            } else {
                UNKNOWN_LEASE
            };
        let stop = async {
            tokio::select! {
                _ = stop => {},
                _ = cache.shutdown.cancelled() => {},
                _ = tokio::time::sleep(WARM_TIMEOUT) => {},
            }
        };
        tokio::pin!(stop);
        let lookup = async {
            let (tracks, reason) = self.media_tracks(id, media)?;
            if tracks.is_empty() || !reason.is_empty() {
                return Ok(None);
            }
            ensure!(
                crate::source::reusable_media(media, true),
                WarmRejection::Expiring
            );
            let long_split = tracks.len() == 2
                && media["item"]["duration"]
                    .as_f64()
                    .is_some_and(|duration| duration >= LONG_SPLIT_SECONDS);
            let result = cache.blocking(move |store| {
                // Speculation must not queue behind foreground disk or cache maintenance.
                let store = store.try_lock().ok()?;
                let mut inputs = tracks.into_iter();
                let candidates: [Option<Candidate>; 2] = std::array::from_fn(|_| {
                    let input = inputs.next()?;
                    let cached = store
                        .enabled()
                        .then(|| store.find(&input.identity.key))
                        .flatten();
                    Candidate::new(input, cached, long_split)
                });
                Some((store.epoch, candidates))
            });
            let Some(result) = result else {
                return Ok(None);
            };
            Ok::<_, anyhow::Error>(AbortOnDropHandle::new(result).await?)
        };
        let (epoch, [first, second]) = tokio::select! {
            biased;
            _ = &mut stop => return Ok(None),
            result = lookup => match result? {
                Some(candidates) => candidates,
                None => return Ok(None),
            },
        };
        // Keep each validated track even if Play arrives or the other times
        // out. Dropping these futures cancels incomplete HTTP requests in place.
        let first = cache.warm_track(first);
        let second = cache.warm_track(second);
        tokio::pin!(first, second);
        let (mut pending_first, mut pending_second) = (true, true);
        let mut tracks = [None, None];
        while pending_first || pending_second {
            tokio::select! {
                biased;
                // Don't lose a rejection already ready at handoff.
                result = &mut first, if pending_first => {
                    pending_first = false;
                    tracks[0] = result?;
                }
                result = &mut second, if pending_second => {
                    pending_second = false;
                    tracks[1] = result?;
                }
                _ = &mut stop => break,
            }
        }
        if cache.shutdown.is_cancelled() {
            return Ok(None);
        }
        ensure!(
            crate::source::reusable_media(media, true),
            WarmRejection::Expiring
        );
        for track in &mut tracks {
            if track
                .as_ref()
                .is_some_and(|(_, _, prefix)| !prefix.revision.fresh())
            {
                *track = None;
            }
        }
        Ok(tracks.iter().any(Option::is_some).then_some(WarmStart {
            epoch,
            until,
            tracks,
        }))
    }
}

impl Inner {
    async fn warm_track(
        &self,
        candidate: Option<Candidate>,
    ) -> Result<Option<(String, Source, Prefix)>> {
        let Some(candidate) = candidate else {
            return Ok(None);
        };
        if self.upstreams.available_permits() <= 2 {
            return Ok(None);
        }
        let Ok(_upstream) = self.upstreams.try_acquire() else {
            return Ok(None);
        };
        let span = candidate.span;
        let (bytes, mut revision) = if span.len() == 0 {
            (Bytes::new(), None)
        } else {
            let Some((bytes, revision)) = self.read_prefix(&candidate).await? else {
                return Ok(None);
            };
            (bytes, Some(revision))
        };
        let Some(expected) = revision.as_ref().or(candidate.expected.as_ref()) else {
            return Ok(None);
        };
        if let Some(gap) = candidate.continuation(expected.total) {
            // Match the first playback tail's nonzero, bounded GET and If-Range:
            // a HEAD, byte-zero GET, or shorter test range can succeed while
            // the actual continuation of the same signed URL is forbidden.
            let range = Range::exact(gap).bounded();
            let Some(media) = self
                .warm_range(&candidate, range, Some(expected), "continuation")
                .await?
            else {
                return Ok(None);
            };
            // Only inspect headers. Don't drain the transfer or start a writer.
            if revision.is_none() {
                revision = Some(media.revision);
            }
        }
        let Some(revision) = revision else {
            return Ok(None);
        };
        Ok(Some((
            candidate.input.identity.key,
            candidate.input.source,
            Prefix {
                revision,
                span,
                bytes,
            },
        )))
    }

    async fn warm_range(
        &self,
        candidate: &Candidate,
        range: Range,
        expected: Option<&Revision>,
        phase: &'static str,
    ) -> Result<Option<Upstream>> {
        let started = crate::startup::enabled().then(Instant::now);
        let reply = self
            .origin
            .fetch(&candidate.input.source, false, Some(range), expected)
            .await;
        let usable = matches!(&reply, Ok(Reply::Media(media))
            if media.partial && media.retain && media.revision.fresh()
                && media.revision.validator.is_some()
                && expected.is_none_or(|revision| media.revision.matches(revision)));
        if let Some(started) = started {
            let (status, result) = match &reply {
                Ok(Reply::Media(media)) => {
                    let result = if !media.partial {
                        "not_partial"
                    } else if !usable {
                        "unusable_revision"
                    } else {
                        "validated"
                    };
                    (if media.partial { 206 } else { 200 }, result)
                }
                Ok(Reply::Invalid) => (0, "invalid"),
                Ok(Reply::Unsatisfied(_)) => (416, "unsatisfied"),
                Ok(Reply::Error(status)) => (status.as_u16(), "origin_error"),
                Err(status) => (status.as_u16(), "transport_error"),
            };
            eprintln!(
                "lineup_profile warm_range track={} phase={phase} wanted={range:?} status={status} result={result} elapsed_ms={}",
                candidate.input.field,
                started.elapsed().as_millis(),
            );
        }
        let media = match reply {
            Ok(Reply::Media(media)) => media,
            Ok(Reply::Error(status)) if origin_rejects_url(status) => {
                bail!(WarmRejection::Rejected(status.as_u16()));
            }
            Ok(Reply::Invalid) => bail!(WarmRejection::InvalidRange),
            // Congestion, timeouts, an unavailable speculative range and
            // transport errors are not evidence of an invalid signed URL.
            Err(_) | Ok(Reply::Error(_) | Reply::Unsatisfied(_)) => return Ok(None),
        };
        if !usable {
            return Ok(None);
        }
        ensure!(
            candidate.input.identity.track["size"]
                .as_u64()
                .is_none_or(|size| size == 0 || media.revision.total == size),
            WarmRejection::ChangedSize
        );
        Ok(Some(media))
    }

    async fn read_prefix(&self, candidate: &Candidate) -> Result<Option<(Bytes, Revision)>> {
        let span = candidate.span;
        let size = span.len() as usize;
        let Ok(permit) = self
            .prefix_memory
            .clone()
            .try_acquire_many_owned(size as u32)
        else {
            return Ok(None);
        };
        let Some(mut media) = self
            .warm_range(
                candidate,
                Range::exact(span),
                candidate.expected.as_ref(),
                "prefix",
            )
            .await?
        else {
            return Ok(None);
        };
        // When the extractor omitted the size, enforce the expanded window's
        // half-track cap from Content-Range before reading.
        if media.span != span
            || span.len() == media.revision.total
            || (candidate.input.identity.kind == Kind::Audio
                && span.end > AUDIO_SEEK_PREFIX
                && span.end > media.revision.total / 2)
        {
            return Ok(None);
        }
        let mut bytes = BytesMut::with_capacity(size);
        loop {
            let Ok(chunk) = media.response.chunk().await else {
                return Ok(None);
            };
            let Some(chunk) = chunk else { break };
            if chunk.len() > size - bytes.len() {
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != size || !media.revision.fresh() {
            return Ok(None);
        }
        let bytes = Bytes::from_owner(WarmBytes {
            bytes: bytes.freeze(),
            _permit: permit,
        });
        Ok(Some((bytes, media.revision)))
    }

    pub(super) fn save_prefix(
        self: &Arc<Self>,
        track: &Arc<Track>,
        wanted: Span,
        revision: &Revision,
    ) -> bool {
        let mut staged = track.prefix.lock().unwrap();
        let Some(staged) = staged
            .as_mut()
            .filter(|s| s.prefix.revision.fresh() && revision.matches(&s.prefix.revision))
        else {
            return false;
        };
        if staged.saving
            || !track.persist
            || staged.prefix.bytes.is_empty()
            || staged.prefix.span.intersect(wanted).is_none()
        {
            return true;
        }
        let Ok(job_slot) = self.prefix_jobs.clone().try_acquire_owned() else {
            track.fail(CacheFault::WritersBusy);
            return true;
        };
        staged.saving = true;
        let prefix = staged.prefix.clone();
        let pending = track.pending_write();
        let cache = Arc::downgrade(self);
        let slots = self.prefix_writes.clone();
        let shutdown = self.shutdown.clone();
        // Foreground continuations must not lose a writer while an already
        // buffered prefix is flushing. Queue only the owned bounded bytes,
        // and run at most one such blocking write at a time.
        tokio::spawn(async move {
            let permit = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                permit = slots.acquire_owned() => permit.unwrap(),
            };
            let Some(cache) = cache.upgrade() else {
                return;
            };
            drop(cache.blocking(move |store| {
                let (_permit, _job_slot) = (permit, job_slot);
                let Prefix {
                    span,
                    revision,
                    bytes,
                } = prefix;
                let track = &pending.0;
                let result = start_write(&store, track, &revision).and_then(|file| {
                    if let Some(file) = file {
                        write_buffers(
                            &store,
                            track,
                            &file,
                            revision,
                            span,
                            std::iter::once((bytes, ())),
                            || End::Complete,
                            || true,
                        )?;
                    }
                    Ok(())
                });
                if result.is_err() {
                    track.fail(CacheFault::Disk);
                }
            }));
        });
        true
    }
}

impl Track {
    pub(super) fn prepared_prefix(&self) -> Option<(Prefix, Option<Arc<Snapshot>>)> {
        let mut staged = self.prefix.lock().unwrap();
        let state = staged.as_ref()?;
        if !state.prefix.revision.fresh() {
            staged.take();
            return None;
        }
        let snapshot = state
            .snapshot
            .as_ref()
            .filter(|s| s.revision.fresh())
            .cloned();
        Some((state.prefix.clone(), snapshot))
    }

    pub(super) fn publish_prefix(&self, store: &Store) {
        if let Some(staged) = self.prefix.lock().unwrap().as_mut() {
            staged.update(store.find(&self.identity.key));
        }
    }
}

impl Prefix {
    // A forced demuxer bypasses probing. Only offer a hint when the
    // validated response and the container signature independently agree.
    pub(super) fn container(&self, field: &str) -> Option<&'static str> {
        let mime = self.revision.mime.as_deref()?.split(';').next()?.trim();
        if self.bytes.get(4..8) == Some(b"ftyp") {
            match field {
                "video" if mime.eq_ignore_ascii_case("video/mp4") => Some("video/mp4"),
                "audio" if mime.eq_ignore_ascii_case("audio/mp4") => Some("audio/mp4"),
                _ => None,
            }
        } else if field == "audio"
            && mime.eq_ignore_ascii_case("audio/webm")
            && self.bytes.starts_with(b"\x1a\x45\xdf\xa3")
        {
            Some("audio/webm")
        } else {
            None
        }
    }

    // Prioritize memory over any overlapping bytes committed in the meantime.
    pub(super) fn plan(&self, wanted: Span, snapshot: Option<&Snapshot>) -> Vec<Part> {
        let ranges = snapshot.map_or(&[][..], |s| s.ranges.as_slice());
        let mut plan = Vec::new();
        if let Some(span) = self.span.intersect(wanted) {
            if wanted.start < span.start {
                append_parts(
                    &mut plan,
                    Span {
                        start: wanted.start,
                        end: span.start,
                    },
                    ranges,
                );
            }
            plan.push(Part::Prepared(span));
            if span.end < wanted.end {
                append_parts(
                    &mut plan,
                    Span {
                        start: span.end,
                        end: wanted.end,
                    },
                    ranges,
                );
            }
        } else {
            append_parts(&mut plan, wanted, ranges);
        }
        plan
    }
}

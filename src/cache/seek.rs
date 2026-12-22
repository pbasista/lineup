//! A DASH video can start far beyond the warmed header when an intro is skipped.
//! Use the index only as a read-ahead hint: mpv still performs the exact seek.
use super::{Cache, Kind, ORIGIN_CHUNK, PlaybackPermit, Range, Span};
use futures_util::StreamExt;
use http::StatusCode;
use std::time::Duration;

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

// Only direct, self-contained ISO BMFF segment indexes with a random-access
// point at the start. Don't guess offsets from average bitrate or follow URLs.
fn segment(mut data: &[u8], total: u64, seconds: f64) -> Option<Span> {
    let mut base = 0u64;
    for _ in 0..32 {
        let size = u32_at(data, 0)? as usize;
        if size < 8 {
            return None;
        }
        let (atom, rest) = data.split_at_checked(size)?;
        base = base.checked_add(size as u64)?;
        data = rest;
        if &atom[4..8] != b"sidx" {
            continue;
        }
        let scale = u32_at(atom, 16)?;
        if scale == 0 {
            return None;
        }
        let (mut pts, offset, count_at) = match atom[8] {
            0 => (
                u64::from(u32_at(atom, 20)?),
                u64::from(u32_at(atom, 24)?),
                30,
            ),
            1 => (
                u64::from_be_bytes(atom.get(20..28)?.try_into().ok()?),
                u64::from_be_bytes(atom.get(28..36)?.try_into().ok()?),
                38,
            ),
            _ => return None,
        };
        let target = seconds * f64::from(scale);
        let count = u16::from_be_bytes(atom.get(count_at..count_at + 2)?.try_into().ok()?);
        let entries = atom.get(count_at + 2..)?;
        if entries.len() != usize::from(count) * 12 {
            return None;
        }
        let mut start = base.checked_add(offset)?;
        for entry in entries.chunks_exact(12) {
            let len = u32_at(entry, 0)?;
            if len == 0 || len >> 31 != 0 {
                return None;
            }
            let end = start.checked_add(u64::from(len))?;
            if end > total {
                return None;
            }
            let next = pts.checked_add(u64::from(u32_at(entry, 4)?))?;
            if target >= pts as f64 && target < next as f64 {
                return (entry[8] & 0x80 != 0).then_some(Span { start, end });
            }
            start = end;
            pts = next;
        }
        return None;
    }
    None
}

impl Cache {
    pub(crate) fn prime_video_start(&self, id: &str, start: f64) {
        if start <= 0. {
            return;
        }
        let cache = self.0.clone();
        let track = {
            let sessions = cache.sessions.lock().unwrap();
            sessions
                .handles
                .values()
                .find(|t| t.persist && t.identity.kind == Kind::Video && t.identity.item == id)
                .cloned()
        };
        let Some(track) = track else {
            return;
        };
        let Some((prefix, snapshot)) = track.prepared_prefix() else {
            return;
        };
        if prefix.span.start != 0 || prefix.container("video") != Some("video/mp4") {
            return;
        }
        let Some(mut span) = segment(&prefix.bytes, prefix.revision.total, start) else {
            return;
        };
        span.start = span.start.max(prefix.span.end);
        span.end = span.end.min(span.start.saturating_add(ORIGIN_CHUNK));
        if span.start >= span.end
            || snapshot.is_some_and(|s| {
                s.ranges
                    .iter()
                    .any(|r| r.start <= span.start && r.end >= span.end)
            })
        {
            return;
        }
        let Ok(request) = cache.requests.clone().try_acquire_owned() else {
            return;
        };
        let permit = PlaybackPermit {
            _request: request,
            _pending: track.pending_write(),
        };
        // Reuse the normal bounded range writer, validator and flight sharing.
        // Never delay promotion, keep a discarded selection alive, or turn a
        // server ignoring Range into an unbounded speculative download.
        tokio::spawn(async move {
            let read = async {
                let Ok(response) = cache
                    .serve(track.clone(), Some(Range::exact(span)), false, permit, None)
                    .await
                else {
                    return;
                };
                if response.status() != StatusCode::PARTIAL_CONTENT {
                    return;
                }
                let mut stream = response.into_body().into_data_stream();
                let mut bytes = 0;
                while let Some(Ok(chunk)) = stream.next().await {
                    bytes += chunk.len() as u64;
                    if bytes > span.len() {
                        return;
                    }
                }
                if crate::startup::enabled() {
                    eprintln!(
                        "lineup_profile prefetch_seek start_s={start:.3} wanted={} read={bytes}",
                        span.len()
                    );
                }
            };
            tokio::select! {
                biased;
                _ = track.released.cancelled() => {},
                _ = cache.shutdown.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_secs(4)) => {},
                _ = read => {},
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_uses_the_indexed_random_access_point_not_average_bitrate() {
        let mut data = b"\x00\x00\x00\x08ftyp\x00\x00\x00\x38sidx".to_vec();
        for field in [
            0u32, 1, 1000, 1000, 7, 2, 200, 2000, 0x90000000, 50, 9000, 0x90000000,
        ] {
            data.extend(field.to_be_bytes());
        }
        assert_eq!(
            segment(&data, 321, 2.999),
            Some(Span {
                start: 71,
                end: 271
            })
        );
        assert_eq!(
            segment(&data, 321, 3.),
            Some(Span {
                start: 271,
                end: 321
            })
        );
        assert_eq!(segment(&data, 320, 3.), None);
        assert_eq!(segment(&data, 321, 12.), None);
        assert_eq!(segment(&data[..63], 321, 3.), None);
        data[52] |= 0x80;
        assert_eq!(segment(&data, 321, 3.), None);
    }
}

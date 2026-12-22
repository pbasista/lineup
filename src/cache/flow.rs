use super::{
    CHUNK, CacheFault, Kind, Span, Track, TrySendError, Writer, origin::Upstream, store::Revision,
};
use bytes::Bytes;
use futures_util::StreamExt;
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::Notify,
    time::{self, Duration, Instant},
};

use crate::startup::RangeTiming;

const WINDOW: usize = 8;

// On a Pi 3, Ethernet shares the USB bus and a cold read can saturate it
// while the decoder is catching up. Keep probes and the first packets fast;
// pace only the excess read-ahead, never cached data or a slow origin.
struct ReadAhead {
    next: u64,
    deadline: Instant,
    interval: Duration,
}

impl ReadAhead {
    fn new(track: &Track) -> Option<Self> {
        if !crate::hardware::pi3_host() {
            return None;
        }
        let (burst, chunks_per_second) = match track.identity.kind {
            Kind::Audio => (4, 12),
            _ if track.identity.track["fps"]
                .as_f64()
                .is_some_and(|fps| fps > 30.) =>
            {
                (8, 64)
            }
            _ => (8, 40),
        };
        Some(Self {
            next: burst * CHUNK as u64,
            deadline: Instant::now(),
            interval: Duration::from_secs(1) / chunks_per_second,
        })
    }

    fn delay_until(&mut self, received: u64, now: Instant) -> Option<Instant> {
        if received < self.next {
            return None;
        }
        // Slow disk or network delivery earns no debt and no catch-up burst.
        let chunks = (received - self.next) / CHUNK as u64 + 1;
        self.next += chunks * CHUNK as u64;
        self.deadline = (self.deadline + self.interval * chunks as u32).max(now);
        (self.deadline > now).then_some(self.deadline)
    }
}

pub(super) struct Flight {
    pub span: Span,
    pub revision: Revision,
    share_ahead: bool,
    flow: Mutex<Flow>,
    changed: Notify,
}

struct Flow {
    next: u64,
    readers: HashMap<u64, u64>,
    at: u64,
    queue: VecDeque<(u64, Bytes)>,
    done: Option<bool>,
}

pub(super) struct Subscription {
    flight: Arc<Flight>,
    id: u64,
    remaining: Span,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum End {
    Complete,
    Abandoned,
    Interrupted,
    Invalid,
}

pub(super) enum Read {
    Chunk(Bytes),
    Complete,
    Lagged,
}

pub(super) enum Join {
    Attached(Span, Subscription),
    StartsAt(u64),
    Miss,
}

impl Flow {
    fn has_room(&self) -> bool {
        self.queue.len() < WINDOW
            || self.queue.front().is_some_and(|(offset, bytes)| {
                let end = offset + bytes.len() as u64;
                self.readers.values().any(|&at| at >= end)
            })
    }
}

impl Flight {
    pub fn new(span: Span, revision: &Revision, share_ahead: bool) -> (Arc<Self>, Subscription) {
        let flight = Arc::new(Self {
            span,
            revision: revision.clone(),
            share_ahead,
            flow: Mutex::new(Flow {
                next: 1,
                readers: HashMap::from([(0, span.start)]),
                at: span.start,
                queue: VecDeque::new(),
                done: None,
            }),
            changed: Notify::new(),
        });
        let first = Subscription {
            flight: flight.clone(),
            id: 0,
            remaining: span,
        };
        (flight, first)
    }

    fn available_end(&self, at: u64) -> u64 {
        // The end is exclusive. A reopen at the same offset can still wait
        // for its first byte, even when ahead-of-cursor seeks cannot.
        let lookahead = if self.share_ahead {
            (CHUNK * 2) as u64
        } else {
            1
        };
        self.span.end.min(at.saturating_add(lookahead))
    }

    pub fn join(self: &Arc<Self>, wanted: Span) -> Join {
        let mut flow = self.flow.lock().unwrap();
        // Once the last reader drops, the producer may already be abandoning
        // the response. A successfully framed response can serve its buffered tail.
        if !self.revision.fresh()
            || flow.done == Some(false)
            || (flow.done.is_none() && flow.readers.is_empty())
        {
            return Join::Miss;
        }
        let start = flow.queue.front().map_or(flow.at, |chunk| chunk.0);
        let end = self.available_end(flow.at);
        if start >= end || wanted.start >= end {
            return Join::Miss;
        }
        if wanted.start < start {
            return if start < wanted.end {
                Join::StartsAt(start)
            } else {
                Join::Miss
            };
        }
        let span = Span {
            start: wanted.start,
            end: wanted.end.min(self.span.end),
        };
        let id = flow.next;
        flow.next += 1;
        flow.readers.insert(id, span.start);
        Join::Attached(
            span,
            Subscription {
                flight: self.clone(),
                id,
                remaining: span,
            },
        )
    }

    async fn writable(&self) -> bool {
        loop {
            let changed = self.changed.notified();
            {
                let flow = self.flow.lock().unwrap();
                if flow.readers.is_empty() {
                    return false;
                }
                if flow.has_room() {
                    return true;
                }
            }
            changed.await;
        }
    }

    async fn publish(
        &self,
        offset: u64,
        bytes: Bytes,
        writer: &mut Option<Writer>,
        track: &Track,
    ) -> bool {
        loop {
            let changed = self.changed.notified();
            {
                let mut flow = self.flow.lock().unwrap();
                if flow.readers.is_empty() {
                    return false;
                }
                if flow.has_room() {
                    // Evict only when there are replacement bytes. While the
                    // origin stalls or finishes framing, slower readers can
                    // still consume the entire buffered window.
                    if flow.queue.len() == WINDOW {
                        flow.queue.pop_front();
                    }
                    if let Some(sink) = writer.as_ref()
                        && let Err(error) = sink.push(&bytes)
                    {
                        if matches!(error, TrySendError::Full(())) {
                            track.fail(CacheFault::WriterOverflow);
                        }
                        // Stop retaining without blocking playback or losing the queued prefix.
                        writer.take().unwrap().finish(End::Abandoned);
                    }
                    flow.at = offset + bytes.len() as u64;
                    flow.queue.push_back((offset, bytes));
                    drop(flow);
                    self.changed.notify_waiters();
                    return true;
                }
            }
            changed.await;
        }
    }

    async fn no_readers(&self) {
        loop {
            let changed = self.changed.notified();
            if self.flow.lock().unwrap().readers.is_empty() {
                return;
            }
            changed.await;
        }
    }

    pub async fn drive(
        self: Arc<Self>,
        upstream: Upstream,
        mut writer: Option<Writer>,
        track: &Track,
        timing: Option<RangeTiming>,
    ) {
        let mut body = upstream.response.bytes_stream();
        let mut pace = ReadAhead::new(track);
        let mut prefix = timing.map(|timing| (timing, self.span.start + (2 * CHUNK) as u64));
        let mut at = self.span.start;
        let end = 'stream: loop {
            if at < self.span.end && !self.writable().await {
                break End::Abandoned;
            }
            if at < self.span.end
                && let Some(pace) = &mut pace
                && at - self.span.start >= pace.next
                && let Some(deadline) = pace.delay_until(at - self.span.start, Instant::now())
            {
                tokio::select! {
                    _ = time::sleep_until(deadline) => {},
                    _ = self.no_readers() => break End::Abandoned,
                }
            }
            let chunk = tokio::select! {
                chunk = body.next() => chunk,
                _ = self.no_readers() => break End::Abandoned,
            };
            let Some(chunk) = chunk else {
                break if at == self.span.end {
                    End::Complete
                } else {
                    End::Interrupted
                };
            };
            let Ok(mut chunk) = chunk else {
                break if at < self.span.end {
                    End::Interrupted
                } else {
                    End::Invalid
                };
            };
            if chunk.len() as u64 > self.span.end - at {
                break End::Invalid;
            }
            if at == self.span.start && !chunk.is_empty() {
                if let Some(transport) = track.transport() {
                    transport.first_byte();
                }
                if let Some(timing) = timing {
                    timing.log(
                        "origin_first_body",
                        format_args!("start={} bytes={}", self.span.start, chunk.len()),
                    );
                }
            }
            while !chunk.is_empty() {
                let bytes = chunk.split_to(chunk.len().min(CHUNK));
                let next = at + bytes.len() as u64;
                if !self.publish(at, bytes, &mut writer, track).await {
                    break 'stream End::Abandoned;
                }
                at = next;
                if let Some((timing, threshold)) = prefix
                    && at >= threshold
                {
                    prefix = None;
                    timing.log(
                        "origin_prefix",
                        format_args!("start={} through={at}", self.span.start),
                    );
                }
            }
        };
        if let Some(timing) = timing {
            timing.log(
                "origin_end",
                format_args!("start={} through={} outcome={end:?}", self.span.start, at),
            );
        }
        match end {
            End::Interrupted => track.fail(CacheFault::Interrupted),
            End::Invalid => track.fail(CacheFault::InvalidResponse),
            End::Complete | End::Abandoned => {}
        }
        if let Some(writer) = writer {
            writer.finish(end);
        }
        self.flow.lock().unwrap().done = Some(matches!(end, End::Complete));
        self.changed.notify_waiters();
    }
}

impl Subscription {
    pub async fn next(&mut self) -> io::Result<Read> {
        loop {
            let changed = self.flight.changed.notified();
            {
                let mut flow = self.flight.flow.lock().unwrap();
                let start = self.remaining.start;
                if start == self.remaining.end {
                    if self.remaining.end < self.flight.span.end || flow.done == Some(true) {
                        return Ok(Read::Complete);
                    }
                    if flow.done.is_some() {
                        return Err(io::Error::other("incomplete upstream response"));
                    }
                } else if start < flow.at {
                    let Some((offset, bytes)) = flow.queue.iter().find(|(offset, bytes)| {
                        *offset <= start && start < *offset + bytes.len() as u64
                    }) else {
                        if flow.done == Some(false) {
                            return Err(io::Error::other("incomplete upstream response"));
                        }
                        return Ok(Read::Lagged);
                    };
                    let begin = (start - *offset) as usize;
                    let end =
                        begin + self.remaining.len().min((bytes.len() - begin) as u64) as usize;
                    // Do not yield the final bytes of the upstream response before its framing is verified.
                    if start + ((end - begin) as u64) < self.flight.span.end
                        || flow.done == Some(true)
                    {
                        let bytes = bytes.slice(begin..end);
                        self.remaining.start += bytes.len() as u64;
                        flow.readers.insert(self.id, self.remaining.start);
                        drop(flow);
                        self.flight.changed.notify_waiters();
                        return Ok(Read::Chunk(bytes));
                    }
                    if flow.done == Some(false) {
                        return Err(io::Error::other("incomplete upstream response"));
                    }
                } else if flow.done.is_some() {
                    return Err(io::Error::other("incomplete upstream response"));
                }
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reserving_room_for_an_origin_read_keeps_unreplaced_bytes() {
        let revision = Revision {
            total: WINDOW as u64 + 1,
            validator: Some("\"test\"".into()),
            mime: None,
            expires: None,
            must_revalidate: false,
        };
        let span = Span::whole(revision.total);
        let (flight, mut fast) = Flight::new(span, &revision, true);
        let Join::Attached(_, mut slow) = flight.join(span) else {
            panic!("second reader could not join");
        };
        {
            let mut flow = flight.flow.lock().unwrap();
            flow.queue = (0..WINDOW as u64)
                .map(|at| (at, Bytes::from_static(b"x")))
                .collect();
            flow.at = WINDOW as u64;
        }
        assert!(matches!(fast.next().await.unwrap(), Read::Chunk(bytes) if bytes.as_ref() == b"x"));
        assert!(flight.writable().await);
        assert!(matches!(slow.next().await.unwrap(), Read::Chunk(bytes) if bytes.as_ref() == b"x"));
    }

    #[tokio::test]
    async fn expired_flight_rejects_reopens_without_interrupting_existing_readers() {
        let revision = Revision {
            total: 1,
            validator: Some("\"test\"".into()),
            mime: None,
            expires: Some(0),
            must_revalidate: false,
        };
        let span = Span::whole(revision.total);
        let (flight, mut first) = Flight::new(span, &revision, true);
        {
            let mut flow = flight.flow.lock().unwrap();
            flow.queue.push_back((0, Bytes::from_static(b"x")));
            flow.at = 1;
            flow.done = Some(true);
        }
        assert!(matches!(flight.join(span), Join::Miss));
        assert!(
            matches!(first.next().await.unwrap(), Read::Chunk(bytes) if bytes.as_ref() == b"x")
        );
    }

    #[test]
    fn short_reads_and_starved_origins_do_not_wait_for_read_ahead() {
        let start = Instant::now();
        let step = Duration::from_millis(25);
        let chunk = CHUNK as u64;
        let mut pace = ReadAhead {
            next: 8 * chunk,
            deadline: start,
            interval: step,
        };
        assert_eq!(pace.delay_until(7 * chunk, start), None);
        assert_eq!(pace.delay_until(9 * chunk, start), Some(start + 2 * step));
        let late = start + Duration::from_secs(2);
        assert_eq!(pace.delay_until(10 * chunk, late), None);
        assert_eq!(pace.delay_until(11 * chunk, late), Some(late + step));
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.flight.flow.lock().unwrap().readers.remove(&self.id);
        self.flight.changed.notify_waiters();
    }
}

use std::{collections::VecDeque, sync::Arc, time::Duration};

use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::source::{self, SponsorSegment};

// Owned by either the current selection or the single predicted successor.
// Moving the job on selection also moves an already completed response.
pub(super) struct Lookup {
    started: Instant,
    task: tokio::task::JoinHandle<Option<(String, Vec<SponsorSegment>)>>,
}

impl Lookup {
    pub fn spawn(id: &str) -> Self {
        let id = id.to_owned();
        Self {
            started: Instant::now(),
            task: tokio::spawn(async move {
                let items = tokio::time::timeout(Duration::from_secs(5), source::segments(&id))
                    .await
                    .ok()?
                    .ok()?;
                Some((id, items))
            }),
        }
    }

    pub fn fresh(&self) -> bool {
        self.started.elapsed() < RecentSegments::TTL
    }

    pub async fn finish(&mut self) -> Option<(String, Vec<SponsorSegment>)> {
        (&mut self.task).await.ok()?
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Skip {
    Seek(f64),
    End,
}

#[derive(Serialize)]
pub(super) struct SegmentMark {
    start: f64,
    end: f64,
    category: &'static str,
    skip: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub(super) struct SkipRange {
    start: f64,
    end: f64,
}

impl SkipRange {
    fn contains(self, position: f64) -> bool {
        self.start <= position && position < self.end
    }
}

type Segments = Arc<[SponsorSegment]>;

// A cached track can become audible before even a warm network lookup returns.
// Reuse only raw ranges; duration, enabled categories and undo are per play.
#[derive(Default)]
pub(super) struct RecentSegments(VecDeque<(String, Instant, Segments)>);

impl RecentSegments {
    const TTL: Duration = Duration::from_secs(15 * 60);

    pub fn get(&self, id: &str) -> Option<Segments> {
        self.0
            .iter()
            .rev()
            .find(|(key, at, _)| key == id && at.elapsed() < Self::TTL)
            .map(|(_, _, segments)| segments.clone())
    }

    pub fn remember(&mut self, id: String, items: Vec<SponsorSegment>) -> Segments {
        let segments: Segments = items.into();
        if self.0.len() == 32 {
            self.0.pop_front();
        }
        self.0.push_back((id, Instant::now(), segments.clone()));
        segments
    }

    /// Reuse a completed lookup, including a successful empty result. Never
    /// wait for the network or consume the real player's skip/undo state.
    pub fn predicted_start(
        &mut self,
        lookup: &mut Option<Lookup>,
        id: &str,
        duration: f64,
        categories: &Value,
    ) -> f64 {
        use futures_util::FutureExt;
        if let Some(job) = lookup.as_mut()
            && let Some(result) = job.finish().now_or_never()
        {
            *lookup = None;
            if let Some((key, items)) = result {
                self.remember(key, items);
            }
        }
        let Some(source) = self.get(id).filter(|items| !items.is_empty()) else {
            return 0.;
        };
        let mut skips = Skips {
            source,
            duration,
            ..Skips::default()
        };
        skips.configure(categories);
        skips.start_position(0.)
    }
}

#[derive(Default)]
pub(super) struct Skips {
    source: Segments,
    duration: f64,
    segments: Vec<SegmentMark>,
    ranges: Vec<SkipRange>,
    suppressed: Option<f64>,
    undo: Option<f64>,
}

impl Skips {
    pub fn segments(&self) -> &[SegmentMark] {
        &self.segments
    }

    pub fn ranges(&self) -> &[SkipRange] {
        &self.ranges
    }

    pub fn can_undo(&self) -> bool {
        self.undo.is_some()
    }

    pub fn replace(&mut self, segments: impl Into<Segments>, categories: &Value) {
        self.source = segments.into();
        self.configure(categories);
    }

    pub fn set_duration(&mut self, duration: f64, categories: &Value) {
        if self.duration != duration {
            self.duration = duration;
            self.configure(categories);
        }
    }

    pub fn configure(&mut self, categories: &Value) {
        let categories = categories.as_array().map_or(&[][..], Vec::as_slice);
        self.segments.clear();
        self.ranges.clear();
        // Source segments are sorted by start. Only enabled categories can join skip ranges.
        for segment in self.source.iter() {
            let Some((start, end)) = segment.bounds(self.duration) else {
                continue;
            };
            let category = segment.category;
            let skip = categories.iter().any(|c| c.as_str() == Some(category));
            self.segments.push(SegmentMark {
                start,
                end,
                category,
                skip,
            });
            if skip {
                if let Some(last) = self.ranges.last_mut().filter(|r| start <= r.end) {
                    last.end = last.end.max(end);
                } else {
                    self.ranges.push(SkipRange { start, end });
                }
            }
        }
    }

    pub fn playable_remaining(&self, position: f64, duration: f64) -> f64 {
        let remaining = (duration - position).max(0.);
        let suppressed = self
            .suppressed
            .and_then(|target| self.containing(target))
            .filter(|range| range.contains(position));
        let skipped = self
            .ranges
            .iter()
            .copied()
            .filter(|range| Some(*range) != suppressed)
            .map(|range| (range.end.min(duration) - range.start.max(position)).max(0.))
            .sum::<f64>();
        (remaining - skipped).max(0.)
    }

    fn containing(&self, position: f64) -> Option<SkipRange> {
        self.ranges.iter().copied().find(|r| r.contains(position))
    }

    pub fn manual_seek(&mut self, position: f64) {
        self.undo = None;
        self.suppressed = Some(position);
    }

    pub fn undo(&mut self) -> Option<f64> {
        let position = self.undo.take()?;
        self.suppressed = Some(position);
        Some(position)
    }

    fn terminal(&self, end: f64) -> bool {
        // There isn't enough playback left to settle a seek (including
        // small differences between the extractor and demuxer durations).
        self.duration - end <= 0.1
    }

    pub fn next_skip(&mut self, position: f64) -> Option<Skip> {
        let target = self.advance(position)?;
        Some(if self.terminal(target) {
            Skip::End
        } else {
            Skip::Seek(target)
        })
    }

    pub fn start_position(&mut self, position: f64) -> f64 {
        // Starting mpv at EOF can fail the load. Leave terminal ranges to
        // normal playback, which already handles advancing the queue.
        if self
            .containing(position)
            .is_none_or(|r| self.terminal(r.end))
        {
            return position;
        }
        if let Some(end) = self.advance(position) {
            // The first presented frame may round down inside the range.
            // Don't reopen both streams again to skip a fraction of a frame.
            self.suppressed = Some(position);
            end
        } else {
            position
        }
    }

    fn advance(&mut self, position: f64) -> Option<f64> {
        if let Some(target) = self.suppressed {
            if let Some(range) = self.containing(target) {
                if range.contains(position) {
                    return None;
                }
            } else if target - 0.35 <= position && position < target + 0.75 {
                // A manual seek can precede the segment response or land just inside its range.
                if self.containing(position).is_some() {
                    self.suppressed = Some(position);
                }
                return None;
            }
            self.suppressed = None;
        }
        let range = self.containing(position)?;
        self.undo = Some(position);
        Some(range.end)
    }
}

/// A demuxer may echo the target before either decoder has restarted.
/// Only an advancing, synchronized playback clock can settle the seek.
pub(super) struct PendingSeek {
    pub target: f64,
    sent: Instant,
    sample: Option<f64>,
    pub reopened: bool,
}

impl PendingSeek {
    pub fn new(target: f64) -> Self {
        Self {
            target,
            sent: Instant::now(),
            sample: None,
            reopened: false,
        }
    }

    pub fn resume(&mut self) {
        self.sent = Instant::now();
        self.sample = None;
    }

    pub fn advancing(&mut self, now: Instant, position: f64, synced: bool) -> bool {
        if !synced
            || position < self.target - 0.5
            || position > self.target + now.duration_since(self.sent).as_secs_f64() + 0.5
        {
            self.sample = None;
            return false;
        }
        let first = *self.sample.get_or_insert(position);
        position > first + 0.1
    }

    pub fn expired(&self, now: Instant) -> bool {
        // Give a fresh load time to establish both network streams.
        let limit = if self.reopened { 20 } else { 5 };
        now.duration_since(self.sent) >= Duration::from_secs(limit)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn seek_needs_real_progress_and_keeps_the_destination_through_pause_and_recovery() {
        let mut seek = PendingSeek::new(350.);
        let at = seek.sent;
        let later = at + Duration::from_secs(3);
        assert!(!seek.advancing(at, 366., true)); // outgoing reverse-seek position
        assert!(!seek.advancing(at, 350., true));
        assert!(!seek.advancing(later, 350., true)); // frozen playback
        assert!(!seek.advancing(later, 351., false)); // split audio still at the old position
        assert!(seek.expired(at + Duration::from_secs(6)));
        seek.reopened = true;
        seek.resume();
        let now = seek.sent;
        assert!(!seek.expired(now + Duration::from_secs(6)));
        assert!(seek.expired(now + Duration::from_secs(21)));
        assert!(!seek.advancing(now, 300., true)); // outgoing forward-seek position
        assert!(!seek.advancing(now, 350., true));
        assert!(seek.advancing(now + Duration::from_millis(250), 350.25, true));
    }

    fn segment(start: f64, end: f64, category: &'static str) -> SponsorSegment {
        SponsorSegment::new(start, end, category)
    }

    #[test]
    fn enabled_segments_merge_without_losing_types_and_undo_suppresses_reskip() {
        let mut skips = Skips::default();
        let enabled = json!(["sponsor", "intro"]);
        skips.set_duration(5., &enabled);
        skips.replace(
            vec![segment(0., 3., "intro"), segment(2., 5.5, "sponsor")],
            &enabled,
        );
        assert_eq!(
            serde_json::to_value(skips.segments()).unwrap(),
            json!([
                {"start": 0., "end": 3., "category": "intro", "skip": true},
                {"start": 2., "end": 5., "category": "sponsor", "skip": true},
            ])
        );
        assert_eq!(skips.ranges(), &[SkipRange { start: 0., end: 5. }]);
        assert_eq!(skips.advance(0.), Some(5.));
        assert_eq!(skips.undo(), Some(0.));
        assert_eq!(skips.advance(0.2), None);
        assert_eq!(skips.advance(5.), None);
        assert_eq!(skips.advance(2.5), Some(5.));
    }

    #[test]
    fn disabled_overlap_neither_bridges_enabled_ranges_nor_shortens_playable_time() {
        let mut skips = Skips::default();
        let disabled = json!([]);
        skips.set_duration(30., &disabled);
        skips.replace(
            vec![
                segment(0., 6., "sponsor"),
                segment(4., 11., "filler"),
                segment(10., 15., "outro"),
            ],
            &disabled,
        );
        assert_eq!(
            serde_json::to_value(skips.segments()).unwrap(),
            json!([
                {"start": 0., "end": 6., "category": "sponsor", "skip": false},
                {"start": 4., "end": 11., "category": "filler", "skip": false},
                {"start": 10., "end": 15., "category": "outro", "skip": false},
            ])
        );
        assert!(skips.ranges().is_empty());
        assert_eq!(skips.playable_remaining(0., 30.), 30.);
        assert_eq!(skips.advance(8.), None);

        skips.configure(&json!(["sponsor", "outro"]));
        assert_eq!(
            skips.ranges(),
            &[
                SkipRange { start: 0., end: 6. },
                SkipRange {
                    start: 10.,
                    end: 15.
                },
            ]
        );
        assert_eq!(skips.playable_remaining(0., 30.), 19.);
        assert_eq!(skips.advance(1.), Some(6.));
        assert_eq!(skips.advance(7.), None);
        assert_eq!(skips.advance(10.), Some(15.));

        skips.configure(&json!(["filler"]));
        assert_eq!(skips.advance(8.), Some(11.));
    }

    #[test]
    fn settings_change_keeps_undo_but_does_not_suppress_across_disabled_bridge() {
        let mut skips = Skips::default();
        let enabled = json!(["sponsor", "outro", "filler"]);
        skips.set_duration(20., &enabled);
        skips.replace(
            vec![
                segment(0., 6., "sponsor"),
                segment(4., 11., "filler"),
                segment(10., 15., "outro"),
            ],
            &enabled,
        );
        assert_eq!(skips.advance(1.), Some(15.));
        skips.configure(&json!(["sponsor", "outro"]));
        assert_eq!(skips.undo(), Some(1.));
        assert_eq!(skips.playable_remaining(1., 20.), 14.);
        assert_eq!(skips.advance(5.), None);
        assert_eq!(skips.advance(10.), Some(15.));
    }

    #[test]
    fn remaining_play_time_accounts_for_outro_and_suppressed_skip() {
        let mut skips = Skips::default();
        let enabled = json!(["sponsor", "outro"]);
        skips.set_duration(200., &enabled);
        skips.replace(
            vec![segment(70., 100., "sponsor"), segment(120., 201., "outro")],
            &enabled,
        );
        assert_eq!(skips.playable_remaining(40., 200.), 50.);
        assert_eq!(skips.playable_remaining(120., 200.), 0.);
        skips.manual_seek(125.);
        assert_eq!(skips.playable_remaining(125., 200.), 75.);
    }

    #[test]
    fn replay_uses_recent_ranges_but_not_old_category_settings_or_undo() {
        let mut recent = RecentSegments::default();
        let enabled = json!(["intro"]);
        let mut first = Skips::default();
        first.set_duration(90., &enabled);
        first.replace(
            recent.remember("song".into(), vec![segment(0., 8., "intro")]),
            &enabled,
        );
        assert_eq!(first.start_position(0.), 8.);
        assert!(recent.get("different").is_none());
        let mut replay = Skips::default();
        replay.replace(recent.get("song").unwrap(), &json!([]));
        replay.set_duration(90., &json!([]));
        assert_eq!(replay.start_position(0.), 0.);
        assert!(!replay.can_undo());
        replay.configure(&enabled);
        assert_eq!(replay.start_position(0.), 8.);
        recent.0.front_mut().unwrap().1 -= RecentSegments::TTL;
        assert!(recent.get("song").is_none());
    }

    #[test]
    fn predicted_start_uses_enabled_overlap_without_consuming_the_playback_skip() {
        let mut recent = RecentSegments::default();
        recent.remember(
            "song".into(),
            vec![segment(0., 4., "intro"), segment(3., 9., "sponsor")],
        );
        let both = json!(["intro", "sponsor"]);
        assert_eq!(recent.predicted_start(&mut None, "song", 90., &both), 9.);
        assert_eq!(
            recent.predicted_start(&mut None, "song", 90., &json!(["sponsor"])),
            0.
        );
        assert_eq!(recent.predicted_start(&mut None, "song", 9., &both), 0.);
        let mut playback = Skips::default();
        playback.set_duration(90., &both);
        playback.replace(recent.get("song").unwrap(), &both);
        assert_eq!(playback.start_position(0.), 9.);
        assert!(playback.can_undo());
    }

    #[test]
    fn opening_skip_survives_unknown_duration_and_a_rounded_first_frame() {
        let mut skips = Skips::default();
        let enabled = json!(["music_offtopic"]);
        skips.replace(vec![segment(0., 1.901, "music_offtopic")], &enabled);
        assert_eq!(skips.start_position(0.), 0.);
        skips.set_duration(224.601, &enabled);
        assert_eq!(skips.start_position(0.), 1.901);
        assert_eq!(skips.advance(1.875), None);
        assert_eq!(skips.advance(1.917), None);
        assert_eq!(skips.undo(), Some(0.));
        assert_eq!(skips.start_position(0.), 0.);
    }

    #[test]
    fn startup_respects_manual_seeks_disabled_segments_and_the_end_of_media() {
        let mut skips = Skips::default();
        let enabled = json!(["intro", "outro"]);
        skips.set_duration(30., &enabled);
        skips.replace(
            vec![segment(0., 6., "intro"), segment(22., 30., "outro")],
            &json!([]),
        );
        assert_eq!(skips.start_position(0.), 0.);
        skips.configure(&enabled);
        skips.manual_seek(2.);
        assert_eq!(skips.start_position(2.), 2.);
        assert_eq!(skips.start_position(25.), 25.);
        assert!(!skips.can_undo());
    }

    #[test]
    fn outro_advances_without_an_unsettleable_seek_but_respects_manual_position() {
        let mut skips = Skips::default();
        let enabled = json!(["outro", "sponsor"]);
        skips.set_duration(90.04, &enabled);
        skips.replace(
            vec![segment(60., 70., "sponsor"), segment(80., 90., "outro")],
            &enabled,
        );
        assert_eq!(skips.next_skip(60.2), Some(Skip::Seek(70.)));
        assert_eq!(skips.start_position(81.), 81.);
        assert_eq!(skips.next_skip(81.), Some(Skip::End));
        skips.manual_seek(84.);
        assert_eq!(skips.next_skip(84.1), None);
        assert_eq!(skips.next_skip(75.), None);
        skips.set_duration(90.5, &enabled);
        assert_eq!(skips.next_skip(80.), Some(Skip::Seek(90.)));
    }

    #[test]
    fn manual_seek_before_response_does_not_skip_the_destination() {
        let mut skips = Skips::default();
        let enabled = json!(["intro"]);
        skips.set_duration(40., &enabled);
        skips.manual_seek(19.);
        skips.replace(vec![segment(5., 25., "intro")], &enabled);
        assert_eq!(skips.advance(19.1), None);
        assert_eq!(skips.advance(21.), None);
        assert_eq!(skips.advance(25.), None);
        assert_eq!(skips.advance(19.), Some(25.));
    }
}

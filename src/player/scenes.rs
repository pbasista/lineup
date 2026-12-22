use std::{
    collections::{BTreeMap, btree_map::Entry},
    ops::Range,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::cache::Cache;

use super::preview::{Picture, Scene, excluded};

const WINDOW: usize = 3;
pub(super) const FIRST_SAMPLE: u64 = 8;
pub(super) const SAMPLE_INTERVAL: u64 = 60;

// Only the last window is visible at the capture point. Index it directly
// rather than fetching every preceding minute of a long video.
pub(super) fn capture_window(seconds: f64) -> Range<u64> {
    let end = (seconds as u64)
        .checked_sub(FIRST_SAMPLE)
        .map_or(0, |elapsed| 1 + elapsed / SAMPLE_INTERVAL);
    end.saturating_sub(WINDOW as u64)..end
}

// A sampled scene covers half the normal one-minute interval on either side.
const COVERED_MS: u64 = 30_000;
const FRAME_MS: usize = 250;
const FADE_MS: usize = 300;

fn milliseconds(seconds: f64) -> u64 {
    (seconds * 1000.0).round() as u64
}

fn seconds(milliseconds: u64) -> f64 {
    milliseconds as f64 / 1000.0
}

fn nearest(times: &[u64], position: u64) -> Option<usize> {
    let next = times.partition_point(|&ms| ms < position);
    match (next.checked_sub(1), times.get(next)) {
        (Some(prev), Some(&after)) if position - times[prev] <= after - position => Some(prev),
        (_, Some(_)) => Some(next),
        (prev, None) => prev,
    }
}

pub(super) struct Card<'a> {
    pub index: usize,
    pub time: f64,
    pub picture: Option<&'a Arc<Picture>>,
    pub animation_ms: Option<usize>,
}

struct Arrival {
    ms: u64,
    added: Instant,
    // The last frame lives in Track::pictures as the poster.
    frames: Vec<Arc<Picture>>,
}

impl Arrival {
    fn elapsed_ms(&self) -> usize {
        self.added.elapsed().as_millis() as usize
    }

    fn finished(&self) -> bool {
        self.elapsed_ms() >= FADE_MS.max((self.frames.len() + 1) * FRAME_MS)
    }
}

struct SampleInfo {
    ms: u64,
    source: &'static str,
    bytes: u64,
    elapsed: Duration,
}

enum Poster {
    Cached,
    Local(Arc<Vec<u8>>),
}

struct Cursor {
    position: u64,
    focus: Option<usize>,
}

struct Track {
    id: Arc<str>,
    index: Option<JoinHandle<Vec<u64>>>,
    entries: BTreeMap<u64, Poster>,
    // All seekable timestamps, in absolute index order. Skips hide an entry
    // without deleting it, so a change to the skip ranges is reversible.
    times: Vec<u64>,
    segments: Value,
    cursor: Option<Cursor>,
    visible: Range<usize>,
    anchor: Option<usize>,
    pictures: BTreeMap<u64, Option<Arc<Picture>>>,
    arrival: Option<Arrival>,
    sample: Option<SampleInfo>,
}

impl Track {
    fn new(id: &str, cache: &Cache) -> Self {
        let id: Arc<str> = id.into();
        let index = (&*id != "local").then(|| {
            let id = id.clone();
            let cache = cache.clone();
            tokio::spawn(async move { cache.scene_times(&id).await })
        });
        Self {
            id,
            index,
            entries: BTreeMap::new(),
            times: Vec::new(),
            segments: Value::Null,
            cursor: None,
            visible: 0..0,
            anchor: None,
            pictures: BTreeMap::new(),
            arrival: None,
            sample: None,
        }
    }

    fn enabled(&self) -> bool {
        self.cursor.is_some()
    }

    fn insert(&mut self, ms: u64, poster: Poster) -> bool {
        let Entry::Vacant(entry) = self.entries.entry(ms) else {
            return false;
        };
        entry.insert(poster);
        if !excluded(&self.segments, seconds(ms)) {
            let index = self.times.partition_point(|&time| time < ms);
            self.times.insert(index, ms);
        }
        true
    }

    fn merge_index(&mut self, times: Vec<u64>) {
        for ms in times {
            self.entries.entry(ms).or_insert(Poster::Cached);
        }
        self.filter_times();
    }

    fn filter_times(&mut self) {
        self.times.clear();
        self.times.extend(
            self.entries
                .keys()
                .copied()
                .filter(|&ms| !excluded(&self.segments, seconds(ms))),
        );
    }

    fn visible_times(&self) -> &[u64] {
        &self.times[self.visible.clone()]
    }

    fn select_window(&mut self) {
        self.anchor = self.cursor.as_ref().and_then(|cursor| {
            cursor
                .focus
                .filter(|&focus| focus < self.times.len())
                .or_else(|| nearest(&self.times, cursor.position))
        });
        self.visible = self.anchor.map_or(0..0, |anchor| {
            let count = self.times.len().min(WINDOW);
            let start = anchor
                .saturating_sub(WINDOW / 2)
                .min(self.times.len() - count);
            start..start + count
        });
        let visible = &self.times[self.visible.clone()];
        self.pictures
            .retain(|ms, _| visible.binary_search(ms).is_ok());
        if self.arrival.as_ref().is_some_and(|arrival| {
            arrival.finished() || visible.binary_search(&arrival.ms).is_err()
        }) {
            self.arrival = None;
        }
    }

    fn missing_picture(&self) -> Option<u64> {
        std::iter::once(self.times[self.anchor?])
            .chain(self.visible_times().iter().copied())
            .find(|ms| !self.pictures.contains_key(ms))
    }

    fn accept_picture(&mut self, ms: u64, picture: Option<Arc<Picture>>) {
        if self.visible_times().binary_search(&ms).is_ok() {
            // A missing file is not retried on every TV tick. Returning to the
            // window can retry, and a newly sampled poster takes precedence.
            self.pictures.entry(ms).or_insert(picture);
        }
    }
}

struct Restore {
    id: Arc<str>,
    ms: u64,
    job: JoinHandle<Option<Arc<Picture>>>,
}

struct Save {
    id: Arc<str>,
    ms: u64,
    job: JoinHandle<bool>,
}

pub(super) struct History {
    cache: Cache,
    runtime: PathBuf,
    track: Option<Track>,
    restore: Option<Restore>,
    saves: Vec<Save>,
}

impl History {
    pub fn new(cache: Cache, runtime: PathBuf) -> Self {
        Self {
            cache,
            runtime,
            track: None,
            restore: None,
            saves: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        if let Some(index) = self.track.take().and_then(|track| track.index) {
            index.abort();
        }
        // Saves are scoped to a cache ID, not an overlay session: let them
        // finish across track changes. The single restore is likewise drained
        // before starting another, but its picture is tied to its track.
    }

    pub fn stop_animation(&mut self) {
        if let Some(track) = &mut self.track {
            track.arrival = None;
        }
    }

    pub fn ready(&self) -> bool {
        self.track
            .as_ref()
            .is_some_and(|track| track.enabled() && track.index.is_none())
    }

    pub fn update(
        &mut self,
        id: Option<&str>,
        segments: &Value,
        position: f64,
        focus: Option<u64>,
    ) {
        if let Some(id) = id
            && self.track.as_ref().is_none_or(|track| &*track.id != id)
        {
            self.reset();
            self.track = Some(Track::new(id, &self.cache));
        }

        let track = &mut self.track;
        self.saves.retain_mut(|save| {
            let Some(result) = (&mut save.job).now_or_never() else {
                return true;
            };
            if result.unwrap_or(false)
                && let Some(track) = track.as_mut().filter(|track| track.id == save.id)
            {
                if Arc::ptr_eq(&track.id, &save.id) {
                    track.entries.insert(save.ms, Poster::Cached);
                } else {
                    // A replay could have loaded the index before this
                    // save finished. Don't replace its own live sample.
                    track.insert(save.ms, Poster::Cached);
                }
            }
            false
        });
        if let Some(track) = &mut self.track {
            track.cursor = id.map(|_| Cursor {
                position: milliseconds(position),
                focus: focus.and_then(|index| usize::try_from(index).ok()),
            });
            let skips_changed = track.enabled() && track.segments != *segments;
            if skips_changed {
                track.segments.clone_from(segments);
            }
            let times = track.index.as_mut().and_then(|job| job.now_or_never());
            if times.is_some() {
                track.index = None;
            }
            if let Some(Ok(times)) = times {
                track.merge_index(times);
            } else if skips_changed {
                track.filter_times();
            }
            track.select_window();
        }

        if let Some(result) = self
            .restore
            .as_mut()
            .and_then(|read| (&mut read.job).now_or_never())
        {
            let read = self.restore.take().expect("restore finished");
            self.accept_picture(&read.id, read.ms, result.ok().flatten());
        }
        self.restore_window();
    }

    fn accept_picture(&mut self, id: &Arc<str>, ms: u64, picture: Option<Arc<Picture>>) {
        if let Some(track) = self
            .track
            .as_mut()
            .filter(|track| Arc::ptr_eq(&track.id, id))
        {
            track.accept_picture(ms, picture);
        }
    }

    fn restore_window(&mut self) {
        if self.restore.is_some() {
            return;
        }
        let Some(track) = &self.track else { return };
        let Some(ms) = track.missing_picture() else {
            return;
        };
        let local = match &track.entries[&ms] {
            Poster::Cached => None,
            Poster::Local(bytes) => Some(bytes.clone()),
        };
        let cache = self.cache.clone();
        let id = track.id.clone();
        let runtime = self.runtime.clone();
        let job = tokio::spawn(async move {
            let cached = if local.is_some() {
                None
            } else {
                Some(cache.scene_jpeg(&id, ms).await?)
            };
            tokio::task::spawn_blocking(move || {
                Picture::from_jpeg(local.as_deref().or(cached.as_ref())?, &runtime)
            })
            .await
            .ok()?
        });
        self.restore = Some(Restore {
            id: track.id.clone(),
            ms,
            job,
        });
    }

    pub fn insert(&mut self, mut scene: Scene) -> bool {
        let Some(track) = self.track.as_mut().filter(|track| track.enabled()) else {
            return false;
        };
        let ms = milliseconds(scene.time);
        if excluded(&track.segments, seconds(ms)) || track.entries.contains_key(&ms) {
            return false;
        }
        // Hold compressed data while the save is pending and for any sample
        // not admitted to the cache, including local tracks.
        let jpeg = Arc::new(scene.poster_jpeg);
        if &*track.id != "local" {
            let cache = self.cache.clone();
            let id = track.id.clone();
            let jpeg = jpeg.clone();
            let job = tokio::spawn(async move { cache.save_scene(&id, ms, jpeg).await });
            self.saves.push(Save {
                id: track.id.clone(),
                ms,
                job,
            });
        }
        track.insert(ms, Poster::Local(jpeg));
        track.sample = Some(SampleInfo {
            ms,
            source: scene.source,
            bytes: scene.bytes,
            elapsed: scene.elapsed,
        });
        track.select_window();
        if track.visible_times().binary_search(&ms).is_ok() {
            track.pictures.insert(ms, scene.frames.pop());
            track.arrival = Some(Arrival {
                ms,
                added: Instant::now(),
                frames: scene.frames,
            });
        }
        true
    }

    fn times(&self) -> &[u64] {
        self.track
            .as_ref()
            .filter(|track| track.enabled())
            .map_or(&[], |track| track.times.as_slice())
    }

    pub fn len(&self) -> usize {
        self.times().len()
    }

    pub fn window_end(&self) -> usize {
        self.track.as_ref().map_or(0, |track| track.visible.end)
    }

    pub fn positions(&self) -> Vec<f64> {
        self.times().iter().copied().map(seconds).collect()
    }

    pub fn covered(&self, position: f64) -> bool {
        let times = self.times();
        let position = milliseconds(position);
        nearest(times, position).is_some_and(|index| times[index].abs_diff(position) <= COVERED_MS)
    }

    pub fn preview_label(&self) -> Option<String> {
        let track = self
            .track
            .as_ref()
            .filter(|track| track.enabled() && !track.times.is_empty())?;
        let sample = track
            .sample
            .as_ref()
            .filter(|sample| track.times.binary_search(&sample.ms).is_ok());
        Some(sample.map_or_else(
            || "Cached scene".into(),
            |sample| {
                format!(
                    "{} · {} KiB · {} ms",
                    sample.source,
                    sample.bytes.div_ceil(1024),
                    sample.elapsed.as_millis()
                )
            },
        ))
    }

    pub fn window(&self, animate: bool) -> impl ExactSizeIterator<Item = Card<'_>> {
        let track = self.track.as_ref();
        let range = track.map_or(0..0, |track| track.visible.clone());
        let arrival = track
            .and_then(|track| track.arrival.as_ref())
            .filter(|_| animate);
        let elapsed = arrival.map(Arrival::elapsed_ms);
        range.map(move |index| {
            let track = track.expect("nonempty window belongs to a track");
            let ms = track.times[index];
            let animation_ms = elapsed.filter(|_| arrival.is_some_and(|arrival| arrival.ms == ms));
            let picture = arrival
                .zip(animation_ms)
                .and_then(|(arrival, millis)| arrival.frames.get(millis / FRAME_MS))
                .or_else(|| track.pictures.get(&ms).and_then(Option::as_ref));
            Card {
                index,
                time: seconds(ms),
                picture,
                animation_ms,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use image::{ExtendedColorType, Rgb, RgbImage, codecs::jpeg::JpegEncoder};
    use serde_json::json;

    use super::*;

    #[test]
    fn capture_samples_only_elapsed_minutes_in_the_visible_window() {
        let timestamps = |position| {
            capture_window(position)
                .map(|index| FIRST_SAMPLE + index * SAMPLE_INTERVAL)
                .collect::<Vec<_>>()
        };
        assert!(timestamps(7.99).is_empty());
        assert_eq!(timestamps(8.), [8]);
        assert_eq!(timestamps(67.99), [8]);
        assert_eq!(timestamps(83.), [8, 68]);
        assert_eq!(timestamps(3608.), [3488, 3548, 3608]);
    }

    fn scene(runtime: &Path, time: f64) -> Scene {
        let image = RgbImage::from_pixel(8, 4, Rgb([100, 150, 200]));
        let mut poster_jpeg = Vec::new();
        JpegEncoder::new(&mut poster_jpeg)
            .encode(image.as_raw(), 8, 4, ExtendedColorType::Rgb8)
            .unwrap();
        Scene {
            time,
            frames: vec![Picture::from_jpeg(&poster_jpeg, runtime).unwrap()],
            poster_jpeg,
            source: "Storyboard",
            bytes: 0,
            elapsed: Duration::ZERO,
        }
    }

    fn window(history: &History) -> Vec<(usize, f64)> {
        history
            .window(false)
            .map(|card| (card.index, card.time))
            .collect()
    }

    #[tokio::test]
    async fn seek_and_focus_move_the_window_without_losing_other_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        let mut history = History::new(cache, dir.path().into());

        let all = [60.0, 120.0, 180.0, 240.0, 300.0];
        history.update(Some("local"), &Value::Null, 300.0, None);
        for time in [60.0, 240.0, 300.0, 180.0, 120.0] {
            assert!(history.insert(scene(dir.path(), time)));
        }
        assert_eq!(history.positions(), all);
        assert_eq!(window(&history), [(2, 180.0), (3, 240.0), (4, 300.0)]);

        history.stop_animation();
        history.update(Some("local"), &Value::Null, 65.0, None);
        assert_eq!(window(&history), [(0, 60.0), (1, 120.0), (2, 180.0)]);
        assert_eq!(history.window_end(), 3);
        // The early raw poster was evicted by the window, but can be
        // restored from its compressed sample with persistence disabled.
        let Restore { id, ms, job } = history.restore.take().unwrap();
        history.accept_picture(&id, ms, job.await.unwrap());
        assert_eq!(
            history.window(false).next().unwrap().picture.unwrap().width,
            8
        );

        history.update(Some("local"), &Value::Null, 65.0, Some(4));
        assert_eq!(window(&history), [(2, 180.0), (3, 240.0), (4, 300.0)]);
        assert_eq!(history.window_end(), 5);
        assert!(history.covered(291.0));
        assert!(!history.covered(346.0));

        let skips = json!([{"start": 175.0, "end": 190.0}]);
        history.update(Some("local"), &skips, 180.0, None);
        assert_eq!(history.positions(), [60.0, 120.0, 240.0, 300.0]);
        assert!(!history.covered(180.0));
        assert!(!history.insert(scene(dir.path(), 181.0)));
        history.update(None, &Value::Null, 0.0, None);
        assert!(history.positions().is_empty());
        history.update(Some("local"), &Value::Null, 65.0, None);
        assert_eq!(history.positions(), all);

        history.update(Some("local"), &Value::Null, 360.0, None);
        let mut clip = scene(dir.path(), 360.0);
        let first = scene(dir.path(), 360.0).frames.pop().unwrap();
        let animation_path = first.path.to_path_buf();
        let poster_path = clip.frames[0].path.to_path_buf();
        clip.frames.insert(0, first);
        assert!(history.insert(clip));
        history
            .track
            .as_mut()
            .unwrap()
            .arrival
            .as_mut()
            .unwrap()
            .added = Instant::now() - Duration::from_secs(2);
        history.update(Some("local"), &Value::Null, 360.0, None);
        let latest = history.window(true).last().unwrap();
        assert_eq!(latest.picture.unwrap().path.to_path_buf(), poster_path);
        assert_eq!(latest.animation_ms, None);
        assert!(!animation_path.exists());
    }

    #[tokio::test]
    async fn saved_posters_are_available_on_replay_and_not_on_another_track() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        cache.configure(0, 1).await;
        let mut history = History::new(cache, dir.path().into());

        let id = "abc_DEF-123";
        history.update(Some(id), &Value::Null, 90.0, None);
        assert!(history.insert(scene(dir.path(), 90.0)));
        let Save { job, .. } = history.saves.pop().unwrap();
        assert!(job.await.unwrap());

        history.reset();
        history.update(Some(id), &Value::Null, 0.0, None);
        let track = history.track.as_mut().unwrap();
        let times = track.index.take().unwrap().await.unwrap();
        track.merge_index(times);
        history.update(Some(id), &Value::Null, 0.0, None);
        assert_eq!(history.positions(), [90.0]);
        assert!(history.covered(75.0));

        let Restore {
            id: replay,
            ms,
            job,
        } = history.restore.take().unwrap();
        let restored = job.await.unwrap();
        history.accept_picture(&replay, ms, restored.clone());
        assert_eq!(
            history.window(false).next().unwrap().picture.unwrap().width,
            8
        );

        history.update(Some("local"), &Value::Null, 330.0, None);
        for time in [180.0, 240.0, 330.0, 90.0] {
            assert!(history.insert(scene(dir.path(), time)));
        }
        history.update(Some("local"), &Value::Null, 90.0, None);
        assert!(history.window(false).next().unwrap().picture.is_none());
        history.accept_picture(&replay, ms, restored);
        assert!(history.window(false).next().unwrap().picture.is_none());
    }
}

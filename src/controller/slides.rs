use std::{ops::Range, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use rand::seq::SliceRandom;
use serde_json::{Value, json};
use tokio::{
    task::JoinHandle,
    time::{self, Instant},
};

use crate::{
    immich::Photos,
    library::text,
    player::photos::{self, Frame},
};

use super::{Controller, power::Wake, remote::Focus};

const PREVIEW_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_TIMEOUT: Duration = Duration::from_secs(12);
const FRAME_BYTES: usize = 12 * 1024 * 1024;
const CLIP_DEADLINE: Duration = Duration::from_secs(20);
const NO_IMAGE: &str = "An Immich picture is unavailable. Check your connection or offline copies.";
const NO_VIDEO: &str =
    "An Immich clip could not play. Check your connection or use an H.264 playback copy.";

#[derive(Default)]
pub(super) struct Slides {
    show: Option<Show>,
    error: Option<&'static str>,
    pub(super) wake: Option<Wake>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Videos {
    Skip,
    Poster,
    Play,
    Silent,
}

impl Videos {
    fn plays(self) -> bool {
        matches!(self, Self::Play | Self::Silent)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Loading,
    Still,
    Poster,
    Clip { ready: bool },
    ClipEnded { failed: bool, interrupted: bool },
}

impl Stage {
    fn attached(&self) -> bool {
        matches!(self, Self::Clip { .. } | Self::ClipEnded { .. })
    }
}

#[derive(Default)]
enum Timer {
    #[default]
    Off,
    Held(Duration),
    Running(Instant),
}

impl Timer {
    fn arm(&mut self, now: Instant, remaining: Duration, held: bool) {
        *self = if held {
            Self::Held(remaining)
        } else {
            Self::Running(now + remaining)
        };
    }

    fn suspend(&mut self, now: Instant, held: bool) {
        match *self {
            Self::Running(deadline) if held => {
                *self = Self::Held(deadline.saturating_duration_since(now))
            }
            Self::Held(remaining) if !held => *self = Self::Running(now + remaining),
            _ => {}
        }
    }

    fn due(&self, now: Instant) -> bool {
        matches!(*self, Self::Running(deadline) if now >= deadline)
    }
}

pub(super) struct Loaded {
    first: usize,
    images: Vec<Bytes>,
}

struct Fetch {
    index: usize,
    task: JoinHandle<Loaded>,
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Show {
    name: String,
    layout: String,
    transition: String,
    music: Option<String>,
    videos: Videos,
    epoch: u64,
    assets: Vec<Value>,
    slides: Vec<Range<usize>>,
    interval: Duration,
    repeat: bool,
    shuffle: bool,
    index: usize,
    item: usize,
    paused: bool,
    stage: Stage,
    has_poster: bool,
    clip_deadline: Timer,
    timer: Timer,
    fetch: Option<Fetch>,
    missed: usize,
}

fn groups(assets: &[Value], limit: usize) -> Vec<Range<usize>> {
    let mut slides = Vec::new();
    let mut start = 0;
    while start < assets.len() {
        let mut end = start + 1;
        if assets[start]["type"] == "image" {
            while end < assets.len() && end - start < limit && assets[end]["type"] == "image" {
                end += 1;
            }
        }
        slides.push(start..end);
        start = end;
    }
    slides
}

impl Show {
    fn new(command: &Value, epoch: u64) -> Result<Self> {
        let show = &command["show"];
        let layout = text(show, "layout");
        let videos = match text(show, "videos") {
            "poster" => Videos::Poster,
            "play" => Videos::Play,
            "silent" => Videos::Silent,
            _ => Videos::Skip,
        };
        let assets = command["assets"]
            .as_array()
            .context("No Immich pictures were selected")?
            .iter()
            .filter(|asset| {
                asset["type"] == "image" || (videos != Videos::Skip && asset["type"] == "video")
            })
            .cloned()
            .collect::<Vec<_>>();
        ensure!(
            !assets.is_empty(),
            "There are no playable pictures or clips in this presentation"
        );
        let mut slides = groups(
            &assets,
            match layout {
                "pair" => 2,
                "mosaic" => 4,
                _ => 1,
            },
        );
        let shuffle = show["shuffle"] == true;
        if shuffle {
            slides.shuffle(&mut rand::rng());
        }
        let item = slides[0].start;
        let seconds = show["interval"].as_u64().unwrap_or(12);
        Ok(Self {
            name: text(show, "name").to_owned(),
            layout: if layout.is_empty() { "auto" } else { layout }.to_owned(),
            transition: if show["transition"] == "fade" {
                "fade"
            } else {
                "cut"
            }
            .to_owned(),
            music: show["music"]
                .as_str()
                .filter(|key| !key.is_empty())
                .map(str::to_owned),
            videos,
            epoch,
            assets,
            slides,
            interval: Duration::from_secs(if seconds == 0 {
                0
            } else {
                seconds.clamp(3, 600)
            }),
            repeat: show["repeat"].as_bool().unwrap_or(true),
            shuffle,
            index: 0,
            item,
            paused: false,
            stage: Stage::Loading,
            has_poster: false,
            clip_deadline: Timer::Off,
            timer: Timer::Off,
            fetch: None,
            missed: 0,
        })
    }

    fn next(&self) -> Option<usize> {
        if self.index + 1 < self.slides.len() {
            Some(self.index + 1)
        } else {
            self.repeat.then_some(0)
        }
    }

    // Manual browsing wraps independently of the automatic slideshow timer.
    fn browse(&self, forward: bool) -> usize {
        if forward {
            (self.index + 1) % self.slides.len()
        } else {
            self.index.checked_sub(1).unwrap_or(self.slides.len() - 1)
        }
    }

    fn select(&mut self, index: usize) {
        if self
            .fetch
            .as_ref()
            .is_some_and(|fetch| fetch.index != index)
        {
            self.fetch = None;
        }
        self.index = index;
        self.item = self.slides[index].start;
        self.stage = Stage::Loading;
        self.has_poster = false;
        self.timer = Timer::Off;
        self.clip_deadline = Timer::Off;
    }

    fn plays_clip(&self) -> bool {
        self.videos.plays() && self.assets[self.item]["type"] == "video"
    }

    fn prefetch(&mut self, photos: &Photos, index: usize) {
        if self.fetch.is_some() {
            return;
        }
        // One next slide at a time: selected IDs and bounded compressed previews,
        // never another collection of decoded 1080p surfaces on the Pi.
        let range = self.slides[index].clone();
        let ids = self.assets[range.clone()]
            .iter()
            .map(|asset| {
                (
                    text(asset, "album").to_owned(),
                    text(asset, "id").to_owned(),
                )
            })
            .collect::<Vec<_>>();
        let photos = photos.clone();
        self.fetch = Some(Fetch {
            index,
            task: tokio::spawn(async move {
                let mut loaded = Loaded {
                    first: range.start,
                    images: Vec::with_capacity(ids.len()),
                };
                let deadline = Instant::now() + FRAME_TIMEOUT;
                let max_bytes = FRAME_BYTES / ids.len();
                for (offset, (album, id)) in ids.iter().enumerate() {
                    if Instant::now() >= deadline {
                        break;
                    }
                    if let Some(image) = preview(&photos, album, id, deadline, max_bytes).await {
                        if loaded.images.is_empty() {
                            loaded.first = range.start + offset;
                        }
                        loaded.images.push(image);
                    }
                }
                loaded
            }),
        });
    }

    fn arm_timer(&mut self, now: Instant) {
        self.timer = Timer::Off;
        if !self.interval.is_zero() && (self.slides.len() > 1 || !self.repeat || self.plays_clip())
        {
            self.timer.arm(now, self.interval, self.paused);
        }
    }
}

async fn preview(
    service: &Photos,
    album: &str,
    id: &str,
    deadline: Instant,
    max_bytes: usize,
) -> Option<Bytes> {
    for preview in [true, false] {
        let until = deadline.min(Instant::now() + PREVIEW_TIMEOUT);
        if let Ok(Ok(bytes)) = time::timeout_at(until, service.image(album, id, preview)).await
            && bytes.len() <= max_bytes
            && photos::usable(&bytes)
        {
            return Some(bytes);
        }
    }
    None
}

fn caption(asset: &Value) -> &str {
    let date = text(asset, "date");
    if let Some(day) = date.get(..10)
        && day.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        day
    } else {
        text(asset, "title")
    }
}

impl Slides {
    // Wake the controller on completion instead of adding a 250 ms tick to
    // every remote press. A prefetched slide waits until the timer selects it.
    pub(super) async fn loaded(&mut self) -> Option<Loaded> {
        if self.wake.is_none()
            && let Some(show) = &mut self.show
            && show.stage == Stage::Loading
            && let Some(fetch) = &mut show.fetch
        {
            return (&mut fetch.task).await.ok();
        }
        std::future::pending().await
    }

    pub(super) fn active(&self) -> bool {
        self.show.is_some()
    }

    pub(super) fn blocks_idle_standby(&self) -> bool {
        self.show.as_ref().is_some_and(|show| {
            !show.paused
                || matches!(
                    show.stage,
                    Stage::Loading | Stage::Clip { ready: false } | Stage::ClipEnded { .. }
                )
        })
    }

    pub(super) fn view(&self) -> Value {
        let Some(show) = &self.show else {
            return json!({"active":false,"paused":false,"index":0,"count":0,"error":self.error});
        };
        let asset = &show.assets[show.item];
        json!({
            "active":true,"paused":show.paused,"standby":self.wake.is_some(),
            "loading":matches!(show.stage, Stage::Loading | Stage::Clip { ready:false }),
            "video":show.stage == (Stage::Clip { ready:true }),
            "index":show.index,"count":show.slides.len(),"title":asset["title"],"name":show.name,
            "album":asset["album"],"id":asset["id"],"date":asset["date"],"layout":show.layout,
            "transition":show.transition,"interval":show.interval.as_secs(),"music":show.music,
            "repeat":show.repeat,"shuffle":show.shuffle,"error":self.error
        })
    }
}

impl Controller {
    pub(super) async fn start_slides(&mut self, command: &Value) -> Result<()> {
        let epoch = self.options.photos.epoch();
        ensure!(
            command["epoch"].as_u64() == Some(epoch),
            "Immich access changed; reopen the presentation"
        );
        let show = Show::new(command, epoch)?;
        if let Some(key) = &show.music {
            ensure!(
                !key.is_empty()
                    && self
                        .lib
                        .items_view(key)
                        .is_ok_and(|items| !items.is_empty()),
                "The associated music playlist is missing or empty"
            );
        }
        let standby = self.slides.wake.or(self.wake);
        self.stop_slides().await?;
        self.cancel_benchmark().await?;
        let parallel = show.videos == Videos::Silent
            && show.assets.iter().any(|asset| asset["type"] == "video");
        if let Err(error) = self
            .play_photo_music(show.music.as_deref().unwrap_or_default(), parallel)
            .await
        {
            self.end_photo_music().await?;
            return Err(error);
        }
        if self.options.photos.epoch() != epoch {
            self.end_photo_music().await?;
            bail!("Immich access changed; reopen the presentation");
        }
        self.focus = Focus::default();
        self.slides.show = Some(show);
        if let Some(wake) = standby {
            self.tv_sleep(wake).await?;
        } else if let Some(show) = &mut self.slides.show {
            show.prefetch(&self.options.photos, 0);
        }
        Ok(())
    }

    pub(super) async fn stop_slides(&mut self) -> Result<()> {
        self.slides.error = None;
        let Some(show) = self.slides.show.take() else {
            return Ok(());
        };
        let clip = show.stage.attached();
        drop(show);
        self.set_slide_wake(None);
        self.focus = Focus::default();
        let image = self.send_photo(None).await;
        let stopped = if clip {
            self.end_photo_video().await
        } else {
            Ok(())
        };
        let music = self.end_photo_music().await;
        image.and(stopped).and(music)
    }

    pub(super) async fn slides_command(&mut self, command: &Value) -> Result<()> {
        let action = text(command, "action");
        if action == "stop" {
            return self.stop_slides().await;
        }
        let show = self
            .slides
            .show
            .as_mut()
            .context("There is no active photo presentation")?;
        match action {
            "pause" | "resume" | "toggle" => {
                let paused = action == "pause" || (action == "toggle" && !show.paused);
                if show.paused != paused {
                    show.paused = paused;
                    self.update_slide_pause().await?;
                }
            }
            "next" | "previous" | "jump" => {
                let index = match action {
                    "next" | "previous" => show.browse(action == "next"),
                    _ => command["index"]
                        .as_u64()
                        .and_then(|i| usize::try_from(i).ok())
                        .filter(|&i| i < show.slides.len())
                        .context("Invalid photo position")?,
                };
                if index != show.index || (show.stage == Stage::Still && show.plays_clip()) {
                    show.missed = 0;
                    self.select_slide(index).await?;
                }
            }
            _ => bail!("Unknown photo control"),
        }
        Ok(())
    }

    pub(super) async fn update_slide_pause(&mut self) -> Result<()> {
        if let Some(show) = &mut self.slides.show {
            let held = show.paused || self.slides.wake.is_some();
            let now = Instant::now();
            show.timer.suspend(now, held);
            show.clip_deadline.suspend(now, held);
            if matches!(show.stage, Stage::Clip { .. }) {
                self.pause_photo_video(held).await?;
            }
        }
        Ok(())
    }

    async fn select_slide(&mut self, index: usize) -> Result<()> {
        let Some(show) = &mut self.slides.show else {
            return Ok(());
        };
        let clip = show.stage.attached();
        show.select(index);
        if self.slides.wake.is_none() {
            show.prefetch(&self.options.photos, index);
        }
        self.slides.error = None;
        if clip {
            self.end_photo_video().await?;
        }
        Ok(())
    }

    pub(super) fn slide_video_ready(&mut self) {
        if let Some(show) = &mut self.slides.show
            && let Stage::Clip { ready } = &mut show.stage
        {
            *ready = true;
            show.clip_deadline = Timer::Off;
        }
    }

    pub(super) fn slide_video_finished(&mut self) {
        self.complete_slide_video(false);
    }

    pub(super) fn slide_video_failed(&mut self) {
        self.complete_slide_video(true);
    }

    fn complete_slide_video(&mut self, failed: bool) {
        if let Some(show) = &mut self.slides.show
            && matches!(show.stage, Stage::Clip { .. })
        {
            show.stage = Stage::ClipEnded {
                failed,
                interrupted: failed && self.slides.wake.is_some(),
            };
        }
    }

    pub(super) async fn show_loaded(&mut self, loaded: Option<Loaded>) -> Result<()> {
        let show = self.slides.show.as_mut().expect("slide load in progress");
        show.fetch = None;
        let now = Instant::now();
        if show.epoch != self.options.photos.epoch() {
            return self.stop_slides().await;
        }
        let clip = show.plays_clip();
        let loaded = loaded.filter(|frame| !frame.images.is_empty());
        if !clip && loaded.is_none() {
            let reason = if show.assets[show.item]["type"] == "video" {
                NO_VIDEO
            } else {
                NO_IMAGE
            };
            return self.unavailable_slide(reason).await;
        }
        let frame = loaded.map(|loaded| {
            show.item = loaded.first;
            Frame {
                images: loaded.images,
                layout: show.layout.clone(),
                transition: show.transition.clone(),
                caption: caption(&show.assets[show.item]).to_owned(),
            }
        });
        show.has_poster = frame.is_some();
        show.stage = if clip { Stage::Poster } else { Stage::Still };
        if show.has_poster {
            self.slides.error = None;
            show.missed = 0;
        }
        if !clip {
            show.arm_timer(now);
        }
        if let Some(index) = show.next().filter(|&index| index != show.index) {
            show.prefetch(&self.options.photos, index);
        }
        self.send_photo(frame).await
    }

    pub(super) async fn tick_slides(&mut self) -> Result<bool> {
        let Some(show) = &mut self.slides.show else {
            return Ok(false);
        };
        if show.epoch != self.options.photos.epoch() {
            self.stop_slides().await?;
            return Ok(true);
        }
        if self.slides.wake.is_some() {
            return Ok(false);
        }
        let now = Instant::now();
        match show.stage {
            Stage::Loading => show.prefetch(&self.options.photos, show.index),
            Stage::Poster if !show.paused => {
                let asset = show.assets[show.item].clone();
                let silent = show.videos == Videos::Silent;
                show.stage = Stage::Clip { ready: false };
                show.clip_deadline.arm(now, CLIP_DEADLINE, false);
                if self.play_photo_video(&asset, silent).await.is_err() {
                    self.slide_video_failed();
                }
                return Ok(true);
            }
            Stage::Clip { ready: false } if show.clip_deadline.due(now) => {
                self.slide_video_failed();
                return Ok(true);
            }
            Stage::ClipEnded {
                failed,
                interrupted,
            } => {
                let poster = show.has_poster;
                show.stage = if interrupted {
                    Stage::Poster
                } else {
                    Stage::Still
                };
                self.end_photo_video().await?;
                if failed && !interrupted && !poster {
                    self.unavailable_slide(NO_VIDEO).await?;
                } else if !interrupted && let Some(show) = &mut self.slides.show {
                    if failed {
                        self.slides.error = Some(NO_VIDEO);
                        show.arm_timer(now);
                    } else {
                        show.missed = 0;
                        if !show.interval.is_zero() {
                            show.timer.arm(now, Duration::ZERO, show.paused);
                        }
                    }
                }
                return Ok(true);
            }
            Stage::Still if show.timer.due(now) => {
                if let Some(index) = show.next() {
                    self.select_slide(index).await?;
                } else {
                    self.stop_slides().await?;
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    async fn unavailable_slide(&mut self, reason: &'static str) -> Result<()> {
        let show = self.slides.show.as_mut().unwrap();
        show.missed += 1;
        let next = if show.missed >= show.slides.len() {
            None
        } else {
            show.next()
        };
        if let Some(index) = next {
            self.select_slide(index).await?;
        } else {
            self.stop_slides().await?;
        }
        self.slides.error = Some(reason);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assets() -> Value {
        json!([
            {"type":"image","id":"a"}, {"type":"image","id":"b"},
            {"type":"video","id":"v"},
            {"type":"image","id":"c"}, {"type":"image","id":"d"}, {"type":"image","id":"e"}
        ])
    }

    #[test]
    fn paired_photos_preserve_order_and_mixed_clips_stand_alone() {
        let mut show = Show::new(
            &json!({"show":{"layout":"pair","videos":"play","repeat":false},"assets":assets()}),
            1,
        )
        .unwrap();
        assert_eq!(show.slides, [0..2, 2..3, 3..5, 5..6]);
        assert_eq!(show.browse(false), 3);
        show.select(show.next().unwrap());
        assert!(show.plays_clip());
        assert_eq!(show.assets[show.item]["id"], "v");
        show.select(3);
        assert_eq!(show.browse(true), 0);
        assert_eq!(show.next(), None, "the timer still stops without repeat");
    }

    #[test]
    fn skip_filters_videos_before_grouping_and_repeat_wraps() {
        let mut show = Show::new(
            &json!({"show":{"layout":"mosaic","videos":"skip"},"assets":assets()}),
            1,
        )
        .unwrap();
        assert_eq!(show.slides, [0..4, 4..5]);
        assert_eq!(show.assets[2]["id"], "c");
        show.select(show.browse(false));
        assert_eq!(show.assets[show.item]["id"], "e");
        assert_eq!(show.next(), Some(0));
    }

    #[test]
    fn shuffle_retains_every_slide_including_silent_clips_in_music_layout() {
        let show = Show::new(
            &json!({"show":{"layout":"music","videos":"silent","shuffle":true},"assets":assets()}),
            1,
        )
        .unwrap();
        let mut visits = show
            .slides
            .iter()
            .map(|slide| slide.start)
            .collect::<Vec<_>>();
        visits.sort_unstable();
        assert_eq!(visits, [0, 1, 2, 3, 4, 5]);
        assert!(show.videos == Videos::Silent);
    }

    #[test]
    fn only_a_settled_paused_presentation_allows_idle_standby() {
        let show = Show::new(&json!({"show":{"interval":0},"assets":assets()}), 1).unwrap();
        let mut slides = Slides {
            show: Some(show),
            ..Slides::default()
        };
        slides.show.as_mut().unwrap().stage = Stage::Still;
        assert!(slides.blocks_idle_standby(), "manual presentations stay on");
        slides.show.as_mut().unwrap().paused = true;
        assert!(!slides.blocks_idle_standby());
        slides.show.as_mut().unwrap().stage = Stage::Loading;
        assert!(
            slides.blocks_idle_standby(),
            "a selected slide is still loading"
        );
    }

    #[test]
    fn manual_mode_never_arms_and_suspension_preserves_remaining_time() {
        let mut show = Show::new(&json!({"show":{"interval":0},"assets":assets()}), 1).unwrap();
        let now = Instant::now();
        show.arm_timer(now);
        assert!(!show.timer.due(now + Duration::from_secs(86_400)));
        show.interval = Duration::from_secs(12);
        show.arm_timer(now);
        show.timer.suspend(now + Duration::from_secs(7), true);
        show.timer.suspend(now + Duration::from_secs(30), true);
        assert!(!show.timer.due(now + Duration::from_secs(60)));
        show.timer.suspend(now + Duration::from_secs(60), false);
        assert!(!show.timer.due(now + Duration::from_secs(64)));
        assert!(show.timer.due(now + Duration::from_secs(65)));
    }
}

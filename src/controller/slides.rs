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
const NO_ASSETS: &str = "There are no playable pictures or clips in this presentation";
const NO_PHOTOS: &str = "This presentation has no photos to show when skipping videos";
const MAX_IMAGES: usize = 4;

#[derive(Default)]
pub(super) struct Slides {
    show: Option<Show>,
    error: Option<&'static str>,
    generation: u64,
    pub(super) wake: Option<Wake>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Videos {
    Skip,
    Poster,
    Play,
    Silent,
}

impl Videos {
    fn parse(value: &Value) -> Result<Self> {
        match value.as_str() {
            Some("skip") => Ok(Self::Skip),
            Some("poster") => Ok(Self::Poster),
            Some("play") => Ok(Self::Play),
            Some("silent") => Ok(Self::Silent),
            _ => bail!("Invalid video playback mode"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Poster => "poster",
            Self::Play => "play",
            Self::Silent => "silent",
        }
    }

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
    displayed: [usize; MAX_IMAGES],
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
    id: Option<String>,
    album: Option<String>,
    layout: String,
    transition: String,
    music: Option<String>,
    videos: Videos,
    epoch: u64,
    assets: Vec<Value>,
    slides: Vec<Range<usize>>,
    grouping: Grouping,
    clicked_video: Option<usize>,
    has_videos: bool,
    has_photos: bool,
    interval: Duration,
    repeat: bool,
    shuffle: bool,
    resuming: bool,
    index: usize,
    item: usize,
    paused: bool,
    stage: Stage,
    has_poster: bool,
    clip_position: f64,
    clip_deadline: Timer,
    timer: Timer,
    fetch: Option<Fetch>,
    missed: usize,
}

struct Grouping {
    limit: usize,
    target: Option<usize>,
    explicit: bool,
    shuffled_starts: Vec<usize>,
}

fn visible(asset: &Value, index: usize, videos: Videos, clicked_video: Option<usize>) -> bool {
    videos != Videos::Skip || asset["type"] == "image" || clicked_video == Some(index)
}

impl Grouping {
    fn ranges(
        &self,
        assets: &[Value],
        videos: Videos,
        clicked_video: Option<usize>,
        anchor: Option<Range<usize>>,
    ) -> Vec<Range<usize>> {
        let mut slides = Vec::new();
        let mut group: Option<Range<usize>> = None;
        let mut count = 0;
        let mut starts = self.shuffled_starts.iter().copied().peekable();
        for (index, asset) in assets.iter().enumerate() {
            let shuffled_start = starts.next_if_eq(&index).is_some();
            if (shuffled_start
                || self.target == Some(index)
                || anchor
                    .as_ref()
                    .is_some_and(|range| index == range.start || index == range.end))
                && let Some(range) = group.take()
            {
                slides.push(range);
                count = 0;
            }
            if !visible(asset, index, videos, clicked_video) {
                continue;
            }
            // Clicked assets stand alone; a resumed asset starts its group.
            if asset["type"] == "video" || (self.explicit && self.target == Some(index)) {
                if let Some(range) = group.take() {
                    slides.push(range);
                }
                slides.push(index..index + 1);
                count = 0;
                continue;
            }
            group.get_or_insert(index..index + 1).end = index + 1;
            count += 1;
            if count == self.limit {
                slides.push(group.take().unwrap());
                count = 0;
            }
        }
        slides.extend(group);
        slides
    }

    fn shuffle(&mut self, assets: &mut Vec<Value>, slides: &[Range<usize>]) -> Option<usize> {
        // Shuffle groups once, moving skipped videos along with their
        // neighbors so a policy change never reshuffles the retained assets.
        let mut blocks = slides
            .iter()
            .enumerate()
            .map(|(index, slide)| {
                let start = if index == 0 { 0 } else { slide.start };
                let end = slides
                    .get(index + 1)
                    .map_or(assets.len(), |next| next.start);
                start..end
            })
            .collect::<Vec<_>>();
        blocks.shuffle(&mut rand::rng());
        if let Some(target) = self.target {
            let at = blocks
                .iter()
                .position(|block| block.contains(&target))
                .unwrap();
            blocks.swap(0, at);
        }
        let mut shuffled = Vec::with_capacity(assets.len());
        let mut target = None;
        for block in blocks {
            self.shuffled_starts.push(shuffled.len());
            if let Some(index) = self.target.filter(|index| block.contains(index)) {
                target = Some(shuffled.len() + (index - block.start));
            }
            shuffled.extend(assets[block].iter_mut().map(std::mem::take));
        }
        *assets = shuffled;
        self.target = target;
        target
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PolicyChange {
    Unchanged,
    Keep,
    Select(usize),
}

impl Show {
    fn new(command: &Value, epoch: u64, resume: Option<&str>) -> Result<Self> {
        let show = &command["show"];
        let layout = text(show, "layout");
        let explicit = command["start_id"].as_str();
        let videos = if show["videos"].is_null() {
            Videos::Skip
        } else {
            Videos::parse(&show["videos"])?
        };
        let mut assets = command["assets"]
            .as_array()
            .context("No Immich pictures were selected")?
            .iter()
            .filter(|asset| matches!(asset["type"].as_str(), Some("image" | "video")))
            .cloned()
            .collect::<Vec<_>>();
        ensure!(!assets.is_empty(), NO_ASSETS);
        let has_videos = assets.iter().any(|asset| asset["type"] == "video");
        let has_photos = assets.iter().any(|asset| asset["type"] == "image");
        let find = |id| {
            assets
                .iter()
                .position(|asset| asset["id"].as_str() == Some(id))
        };
        let clicked = explicit.and_then(find);
        ensure!(
            explicit.is_none() || clicked.is_some(),
            "The selected album asset is unavailable"
        );
        let mut clicked_video =
            clicked.filter(|&index| videos == Videos::Skip && assets[index]["type"] == "video");
        ensure!(
            videos != Videos::Skip || has_photos || clicked_video.is_some(),
            NO_PHOTOS
        );
        let mut target = clicked.or_else(|| {
            resume
                .and_then(find)
                .filter(|&index| visible(&assets[index], index, videos, None))
        });
        let mut grouping = Grouping {
            limit: match layout {
                "pair" => 2,
                "mosaic" => MAX_IMAGES,
                _ => 1,
            },
            target,
            explicit: explicit.is_some(),
            shuffled_starts: Vec::new(),
        };
        let mut slides = grouping.ranges(&assets, videos, clicked_video, None);
        let shuffle = show["shuffle"] == true;
        if shuffle {
            target = grouping.shuffle(&mut assets, &slides);
            if clicked_video.is_some() {
                clicked_video = target;
            }
            slides = grouping.ranges(&assets, videos, clicked_video, None);
        }
        let index = target.map_or(0, |item| {
            slides.iter().position(|slide| slide.start == item).unwrap()
        });
        let item = slides[index].start;
        let seconds = show["interval"].as_u64().unwrap_or(12);
        Ok(Self {
            name: text(show, "name").to_owned(),
            id: show["id"].as_str().map(str::to_owned),
            album: command["album"].as_str().map(str::to_owned),
            layout: if layout.is_empty() { "pan" } else { layout }.to_owned(),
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
            grouping,
            clicked_video,
            has_videos,
            has_photos,
            interval: Duration::from_secs(if seconds == 0 {
                0
            } else {
                seconds.clamp(3, 600)
            }),
            repeat: show["repeat"].as_bool().unwrap_or(true),
            shuffle,
            resuming: explicit.is_none() && target.is_some(),
            index,
            item,
            paused: false,
            stage: Stage::Loading,
            has_poster: false,
            clip_position: 0.,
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

    fn next_video(&self) -> Result<usize> {
        ensure!(self.videos.plays(), NO_ASSETS);
        (1..=self.slides.len())
            .map(|step| (self.index + step) % self.slides.len())
            .find(|&index| self.assets[self.slides[index].start]["type"] == "video")
            .context(NO_ASSETS)
    }

    fn change_videos(&mut self, videos: Videos) -> Result<PolicyChange> {
        if self.videos == videos {
            return Ok(PolicyChange::Unchanged);
        }
        ensure!(videos != Videos::Skip || self.has_photos, NO_PHOTOS);
        let regroup = self.has_videos && (self.videos == Videos::Skip || videos == Videos::Skip);
        self.videos = videos;
        self.clicked_video = None;
        if regroup {
            let keep = visible(&self.assets[self.item], self.item, videos, None);
            // Do not grow the group already on screen to include photos that
            // would then be missed by Next. Break at the outgoing clip when
            // dropping it so the following photo starts an eligible group.
            self.slides = self.grouping.ranges(
                &self.assets,
                videos,
                None,
                Some(if keep {
                    self.slides[self.index].clone()
                } else {
                    self.item..self.item
                }),
            );
            self.fetch = None;
            self.missed = 0;
            if !keep {
                // This was an explicit user action, so wrap independently
                // of the timed slideshow's repeat setting.
                let index = self.slides.partition_point(|slide| slide.start < self.item);
                return Ok(PolicyChange::Select(index % self.slides.len()));
            }
            self.index = self.slides.partition_point(|slide| slide.end <= self.item);
        }
        Ok(PolicyChange::Keep)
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
        self.clip_position = 0.;
        self.timer = Timer::Off;
        self.clip_deadline = Timer::Off;
    }

    fn plays_clip(&self) -> bool {
        self.videos.plays() && self.assets[self.item]["type"] == "video"
    }

    fn audible_clip_at(&self, index: usize) -> bool {
        self.videos == Videos::Play && self.assets[self.slides[index].start]["type"] == "video"
    }

    fn next_audible_clip(&self) -> Option<usize> {
        if self.paused || self.interval.is_zero() {
            return None;
        }
        self.next().filter(|&index| self.audible_clip_at(index))
    }

    fn prefetch(&mut self, photos: &Photos, index: usize) {
        if self.fetch.is_some() {
            return;
        }
        // One next slide at a time: selected IDs and bounded compressed previews,
        // never another collection of decoded 1080p surfaces on the Pi.
        let ids = self.slides[index]
            .clone()
            .filter_map(|index| {
                let asset = &self.assets[index];
                visible(asset, index, self.videos, self.clicked_video).then(|| {
                    (
                        index,
                        text(asset, "album").to_owned(),
                        text(asset, "id").to_owned(),
                        asset["type"] == "image",
                    )
                })
            })
            .collect::<Vec<_>>();
        let photos = photos.clone();
        self.fetch = Some(Fetch {
            index,
            task: tokio::spawn(async move {
                let mut loaded = Loaded {
                    displayed: [0; MAX_IMAGES],
                    images: Vec::with_capacity(ids.len()),
                };
                let deadline = Instant::now() + FRAME_TIMEOUT;
                let max_bytes = FRAME_BYTES / ids.len();
                for (index, album, id, prefer_preview) in ids {
                    if Instant::now() >= deadline {
                        break;
                    }
                    if let Some(image) =
                        preview(&photos, &album, &id, prefer_preview, deadline, max_bytes).await
                    {
                        loaded.displayed[loaded.images.len()] = index;
                        loaded.images.push(image);
                    }
                }
                loaded
            }),
        });
    }

    fn timed(&self) -> bool {
        !self.interval.is_zero() && (self.slides.len() > 1 || !self.repeat || self.plays_clip())
    }

    fn arm_timer(&mut self, now: Instant, standby: bool) {
        self.timer = Timer::Off;
        if self.timed() {
            self.timer.arm(now, self.interval, self.paused || standby);
        }
    }
}

async fn preview(
    service: &Photos,
    album: &str,
    id: &str,
    prefer_preview: bool,
    deadline: Instant,
    max_bytes: usize,
) -> Option<Bytes> {
    for preview in [prefer_preview, !prefer_preview] {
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
    pub(super) fn clip_asset(&self) -> &Value {
        let show = self.show.as_ref().expect("clip selected");
        &show.assets[show.item]
    }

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
            "videos":show.videos.label(),"has_videos":show.has_videos,
            "show_id":show.id,"show_album":show.album,"show_generation":self.generation,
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
        let resume = (command["restart"] != true && command["start_id"].is_null())
            .then(|| command["album"].as_str())
            .flatten()
            .and_then(|album| self.options.photos.resume_id(epoch, album));
        let show = Show::new(command, epoch, resume.as_deref())?;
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
        self.stop_slides().await?;
        self.cancel_benchmark().await?;
        if let Err(error) = self
            .play_photo_music(show.music.as_deref().unwrap_or_default(), show.has_videos)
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
        self.slides.generation = self.slides.generation.wrapping_add(1);
        self.slides.show = Some(show);
        self.wake_tv_for_play();
        if let Some(show) = &mut self.slides.show {
            show.prefetch(&self.options.photos, show.index);
        }
        Ok(())
    }

    pub(super) async fn stop_slides(&mut self) -> Result<()> {
        self.slides.error = None;
        let Some(show) = self.slides.show.take() else {
            return Ok(());
        };
        drop(show);
        self.set_slide_wake(None);
        self.focus = Focus::default();
        let image = self.send_photo(None).await;
        let stopped = self.end_photo_video(false).await;
        let music = self.end_photo_music().await;
        let resume = self.options.photos.flush_resume().await;
        image.and(stopped).and(music).and(resume)
    }

    pub(super) async fn slides_command(&mut self, command: &Value) -> Result<()> {
        let action = text(command, "action");
        if action == "stop" {
            return self.stop_slides().await;
        }
        if action == "videos" {
            return self
                .set_slide_videos(Videos::parse(&command["videos"])?)
                .await;
        }
        let standby = self.slides.wake.is_some();
        let show = self
            .slides
            .show
            .as_mut()
            .context("There is no active photo presentation")?;
        match action {
            "stop_music" => return self.stop_photo_music().await,
            "pause" | "resume" | "toggle" => {
                let paused = action == "pause" || (action == "toggle" && !show.paused && !standby);
                let changed = show.paused != paused;
                show.paused = paused;
                if !paused {
                    self.wake_tv_for_play();
                    if standby {
                        self.set_slide_wake(None);
                    }
                    if let Some(show) = &mut self.slides.show
                        && show.stage == Stage::Loading
                    {
                        show.prefetch(&self.options.photos, show.index);
                    }
                }
                if changed || (!paused && standby) {
                    self.update_slide_pause().await?;
                }
            }
            "next" | "previous" | "jump" | "next_video" => {
                let index = match action {
                    "next" | "previous" => show.browse(action == "next"),
                    "next_video" => show.next_video()?,
                    _ => command["index"]
                        .as_u64()
                        .and_then(|i| usize::try_from(i).ok())
                        .filter(|&i| i < show.slides.len())
                        .context("Invalid photo position")?,
                };
                if index != show.index
                    || action == "next_video"
                    || (show.stage == Stage::Still && show.plays_clip())
                {
                    show.missed = 0;
                    show.resuming = false;
                    self.select_slide(index).await?;
                }
            }
            _ => bail!("Unknown photo control"),
        }
        Ok(())
    }

    async fn set_slide_videos(&mut self, videos: Videos) -> Result<()> {
        let standby = self.slides.wake.is_some();
        let show = self
            .slides
            .show
            .as_mut()
            .context("There is no active photo presentation")?;
        ensure!(
            show.epoch == self.options.photos.epoch(),
            "Immich access changed; reopen the presentation"
        );
        match show.change_videos(videos)? {
            PolicyChange::Unchanged => return Ok(()),
            PolicyChange::Select(index) => {
                show.resuming = false;
                return self.select_slide(index).await;
            }
            PolicyChange::Keep => (),
        }

        let now = Instant::now();
        let attached = show.stage.attached();
        if show.assets[show.item]["type"] == "image" {
            // The currently rendered photo stays visible and keeps its clock.
            if show.stage == Stage::Still {
                if !show.timed() {
                    show.timer = Timer::Off;
                } else if matches!(show.timer, Timer::Off) {
                    show.arm_timer(now, standby);
                }
            }
        } else if show.stage != Stage::Loading {
            if matches!(show.stage, Stage::Clip { .. })
                && let Some(position) = self.soundtrack.clip_position()
            {
                show.clip_position = position;
            }
            show.clip_deadline = Timer::Off;
            show.timer = Timer::Off;
            show.stage = if videos.plays() {
                Stage::Poster
            } else if show.has_poster {
                show.arm_timer(now, standby);
                Stage::Still
            } else {
                show.fetch = None;
                Stage::Loading
            };
            self.slides.error = None;
        }
        if attached || videos != Videos::Play {
            self.end_photo_video(true).await?;
        }

        if !standby && let Some(show) = &mut self.slides.show {
            match show.stage {
                Stage::Loading => show.prefetch(&self.options.photos, show.index),
                Stage::Poster => self.start_slide_clip(now).await,
                _ => {
                    if let Some(index) = show.next().filter(|&index| index != show.index) {
                        show.prefetch(&self.options.photos, index);
                    }
                }
            }
        }
        Ok(())
    }

    async fn start_slide_clip(&mut self, now: Instant) {
        let show = self.slides.show.as_mut().expect("clip selected");
        let silent = show.videos == Videos::Silent;
        let paused = show.paused;
        let position = show.clip_position;
        show.stage = Stage::Clip { ready: false };
        show.clip_deadline.arm(now, CLIP_DEADLINE, false);
        if self
            .play_photo_video(silent, paused, position)
            .await
            .is_err()
        {
            self.slide_video_failed();
        }
    }

    pub(super) fn remember_slide_clip_position(&mut self) {
        if let Some(show) = &mut self.slides.show
            && let Some(position) = self.soundtrack.clip_position()
        {
            show.clip_position = position;
        }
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
        let audible = show.audible_clip_at(index);
        if clip && audible {
            self.chain_photo_video().await?;
        } else if !audible {
            self.end_photo_video(true).await?;
        }
        Ok(())
    }

    pub(super) fn slide_video_ready(&mut self) {
        if let Some(show) = &mut self.slides.show
            && let Stage::Clip { ready } = &mut show.stage
        {
            *ready = true;
            show.resuming = false;
            show.clip_deadline = Timer::Off;
            self.options
                .photos
                .record_displayed(show.epoch, &show.assets[show.item]);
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
            if !failed {
                show.clip_position = 0.;
            }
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
        let displayed = loaded
            .as_ref()
            .map(|loaded| (loaded.displayed, loaded.images.len()));
        let frame = loaded.map(|loaded| {
            show.item = loaded.displayed[0];
            Frame {
                images: loaded.images,
                layout: show.layout.clone(),
                transition: show.transition.clone(),
                caption: caption(&show.assets[show.item]).to_owned(),
                interval: (!show.interval.is_zero()).then_some(show.interval),
            }
        });
        show.has_poster = frame.is_some();
        show.stage = if clip { Stage::Poster } else { Stage::Still };
        if show.has_poster {
            self.slides.error = None;
            show.missed = 0;
        }
        if !clip {
            show.arm_timer(now, false);
        }
        if let Some(index) = show.next().filter(|&index| index != show.index) {
            show.prefetch(&self.options.photos, index);
        }
        self.send_photo(frame).await?;
        if let Some((indices, count)) = displayed
            && let Some(show) = &mut self.slides.show
        {
            show.resuming = false;
            for &index in &indices[..count] {
                self.options
                    .photos
                    .record_displayed(show.epoch, &show.assets[index]);
            }
        }
        Ok(())
    }

    pub(super) async fn tick_slides(&mut self) -> Result<bool> {
        self.options.photos.checkpoint_resume().await?;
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
            Stage::Poster => {
                self.start_slide_clip(now).await;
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
                if !failed
                    && !interrupted
                    && let Some(index) = show.next_audible_clip()
                {
                    show.missed = 0;
                    self.select_slide(index).await?;
                    return Ok(true);
                }
                let poster = show.has_poster;
                show.stage = if interrupted {
                    Stage::Poster
                } else {
                    Stage::Still
                };
                self.end_photo_video(true).await?;
                if failed && !interrupted && !poster {
                    self.unavailable_slide(NO_VIDEO).await?;
                } else if !interrupted && let Some(show) = &mut self.slides.show {
                    if failed {
                        self.slides.error = Some(NO_VIDEO);
                        show.arm_timer(now, false);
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
        } else if std::mem::take(&mut show.resuming) && show.index != 0 {
            // The old ID can still be in the offline inventory but not cached.
            Some(0)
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
    fn soundtrack_only_stays_parked_for_immediate_audible_auto_advance() {
        let payload = json!({
            "show":{"videos":"play","interval":5,"repeat":false},
            "assets":[
                {"type":"video","id":"v1"},
                {"type":"video","id":"v2"},
                {"type":"image","id":"a"}
            ]
        });
        let mut show = Show::new(&payload, 1, None).unwrap();
        assert_eq!(show.next_audible_clip(), Some(1));

        show.paused = true;
        assert_eq!(show.next_audible_clip(), None);
        show.paused = false;
        show.interval = Duration::ZERO;
        assert_eq!(show.next_audible_clip(), None);
        show.interval = Duration::from_secs(5);

        show.videos = Videos::Silent;
        assert_eq!(show.next_audible_clip(), None);
        show.videos = Videos::Play;
        show.select(1);
        assert_eq!(show.next_audible_clip(), None);
    }

    #[test]
    fn paired_photos_preserve_order_and_mixed_clips_stand_alone() {
        let mut show = Show::new(
            &json!({"show":{"layout":"pair","videos":"play","repeat":false},"assets":assets()}),
            1,
            None,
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
            None,
        )
        .unwrap();
        assert_eq!(show.slides, [0..5, 5..6]);
        assert_eq!(show.assets[2]["id"], "v");
        show.select(show.browse(false));
        assert_eq!(show.assets[show.item]["id"], "e");
        assert_eq!(show.next(), Some(0));
    }

    #[test]
    fn shuffle_retains_every_slide_including_silent_clips_in_music_layout() {
        let show = Show::new(
            &json!({"show":{"layout":"music","videos":"silent","shuffle":true},"assets":assets()}),
            1,
            None,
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
    fn clicked_asset_is_immediate_without_discarding_its_album_neighbors() {
        let show = Show::new(
            &json!({"show":{"layout":"mosaic"},"assets":assets(),"start_id":"c"}),
            1,
            Some("a"),
        )
        .unwrap();
        assert_eq!(show.assets[show.item]["id"], "c");
        assert_eq!(show.slides[show.index], 3..4);
        assert_eq!(
            show.assets[show.slides[show.browse(false)].start]["id"],
            "a"
        );
        assert_eq!(show.assets[show.slides[show.browse(true)].start]["id"], "d");
    }

    #[test]
    fn bookmarked_asset_is_found_by_identity_even_after_sorting_and_shuffle() {
        let sorted = json!([
            {"type":"image","id":"e"}, {"type":"image","id":"c"}, {"type":"image","id":"a"}
        ]);
        let command = json!({"show":{"shuffle":true},"assets":sorted});
        let resumed = Show::new(&command, 1, Some("c")).unwrap();
        assert_eq!(resumed.assets[resumed.item]["id"], "c");
        assert!(
            resumed.next().is_some(),
            "resuming shuffle starts at the front of the pass"
        );

        let command = json!({"show":{},"assets":sorted});
        let dropped = Show::new(&command, 1, Some("deleted")).unwrap();
        assert_eq!(dropped.assets[dropped.item]["id"], "e");
    }

    #[test]
    fn explicitly_selected_skipped_video_has_a_poster_without_enabling_other_clips() {
        let mut items = assets();
        items
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"video","id":"other"}));
        let show = Show::new(&json!({"show":{},"assets":items,"start_id":"v"}), 1, None).unwrap();
        assert_eq!(show.assets[show.item]["id"], "v");
        assert!(!show.plays_clip());
        assert_eq!(show.assets[show.slides[show.browse(true)].start]["id"], "c");
        assert_eq!(
            show.assets[show.slides[show.browse(false)].start]["id"],
            "b"
        );
        assert_eq!(show.assets[show.slides.last().unwrap().start]["id"], "e");
    }

    fn visited_photos(show: &Show) -> Vec<&str> {
        show.slides
            .iter()
            .flat_map(|slide| show.assets[slide.clone()].iter())
            .filter(|asset| asset["type"] == "image")
            .map(|asset| text(asset, "id"))
            .collect()
    }

    #[test]
    fn enabling_skipped_videos_keeps_current_asset_and_shuffled_photo_order() {
        let mut show = Show::new(
            &json!({
                "show":{"layout":"mosaic","videos":"skip","shuffle":true,"id":"saved"},
                "assets":assets(),"album":"trips"
            }),
            1,
            Some("c"),
        )
        .unwrap();
        show.paused = true;
        let photo_order = visited_photos(&show)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut slides = Slides {
            show: Some(show),
            wake: Some(Wake::Power),
            ..Slides::default()
        };
        let skipped = slides.view();
        assert_eq!(skipped["videos"], "skip");
        assert_eq!(skipped["has_videos"], true);
        {
            let show = slides.show.as_mut().unwrap();
            assert_eq!(
                show.change_videos(Videos::Play).unwrap(),
                PolicyChange::Keep
            );
            assert!(
                visited_photos(show)
                    .into_iter()
                    .eq(photo_order.iter().map(String::as_str))
            );
            let video = show.next_video().unwrap();
            assert_eq!(show.assets[show.slides[video].start]["id"], "v");
        }
        let playing = slides.view();
        assert_eq!(playing["id"], "c");
        assert_eq!(playing["show_id"], "saved");
        assert_eq!(playing["show_album"], "trips");
        assert_eq!(playing["videos"], "play");
        assert_eq!(
            playing["video"], false,
            "policy does not mean a clip is playing"
        );
        assert_eq!(playing["paused"], true);
        assert_eq!(playing["standby"], true);
    }

    #[test]
    fn skipping_the_current_video_selects_the_immediately_following_photo() {
        let mut show = Show::new(
            &json!({"show":{"layout":"mosaic","videos":"play","repeat":false},"assets":assets()}),
            1,
            None,
        )
        .unwrap();
        show.select(show.next_video().unwrap());
        let PolicyChange::Select(index) = show.change_videos(Videos::Skip).unwrap() else {
            panic!("skipping a video should select another slide");
        };
        show.select(index);
        assert_eq!(show.assets[show.item]["id"], "c");
        assert_eq!(show.browse(true), 0);
        assert_eq!(show.next(), None);
    }

    #[test]
    fn skipping_videos_does_not_absorb_unseen_photos_into_the_displayed_group() {
        let mut show = Show::new(
            &json!({"show":{"layout":"mosaic","videos":"play"},"assets":assets()}),
            1,
            None,
        )
        .unwrap();
        assert_eq!(
            show.change_videos(Videos::Skip).unwrap(),
            PolicyChange::Keep
        );
        show.select(show.next().unwrap());
        assert_eq!(show.assets[show.item]["id"], "c");
        assert_eq!(show.assets[show.slides[show.index].end - 1]["id"], "e");
    }

    #[test]
    fn skipping_a_video_only_show_leaves_the_clip_selected() {
        let mut show = Show::new(
            &json!({"show":{"videos":"silent"},"assets":[{"id":"v","type":"video"}]}),
            1,
            None,
        )
        .unwrap();
        assert_eq!(
            show.change_videos(Videos::Skip).unwrap_err().to_string(),
            NO_PHOTOS
        );
        assert_eq!(show.videos, Videos::Silent);
        assert_eq!(
            show.next_video().unwrap(),
            show.index,
            "a sole clip can be replayed"
        );
        assert!(Videos::parse(&json!("muted")).is_err());
    }

    #[test]
    fn next_video_wraps_without_timed_repeat_and_rejects_still_policies() {
        let mut show = Show::new(
            &json!({
                "show":{"videos":"play","repeat":false},
                "assets":[
                    {"id":"a","type":"image"},{"id":"v","type":"video"},
                    {"id":"b","type":"image"},{"id":"w","type":"video"}
                ]
            }),
            1,
            None,
        )
        .unwrap();
        assert_eq!(show.next_video().unwrap(), 1);
        show.select(1);
        assert_eq!(show.next_video().unwrap(), 3);
        show.select(3);
        assert_eq!(show.next(), None);
        assert_eq!(show.next_video().unwrap(), 1);
        show.change_videos(Videos::Poster).unwrap();
        assert!(show.next_video().is_err());
    }

    #[test]
    fn only_a_settled_paused_presentation_allows_idle_standby() {
        let show = Show::new(&json!({"show":{"interval":0},"assets":assets()}), 1, None).unwrap();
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
        let mut show =
            Show::new(&json!({"show":{"interval":0},"assets":assets()}), 1, None).unwrap();
        let now = Instant::now();
        show.arm_timer(now, false);
        assert!(!show.timer.due(now + Duration::from_secs(86_400)));
        show.interval = Duration::from_secs(12);
        show.arm_timer(now, false);
        show.timer.suspend(now + Duration::from_secs(7), true);
        show.timer.suspend(now + Duration::from_secs(30), true);
        assert!(!show.timer.due(now + Duration::from_secs(60)));
        show.timer.suspend(now + Duration::from_secs(60), false);
        assert!(!show.timer.due(now + Duration::from_secs(64)));
        assert!(show.timer.due(now + Duration::from_secs(65)));
    }
}

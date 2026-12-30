pub(crate) mod cache;
mod stage;

use std::{
    collections::HashSet,
    future::pending,
    ops::Range,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};

use crate::immich::{self, Error};
use stage::Frame;

const READINESS: Duration = Duration::from_secs(20);
const VERIFY: Duration = Duration::from_secs(15);
const RESUME: Duration = Duration::from_secs(5);
const NO_IMAGE: &str = "An Immich picture is unavailable. Check your connection or offline copies.";
const NO_VIDEO: &str =
    "An Immich clip could not play. Check your connection or use an H.264 playback copy.";
const NO_ASSETS: &str = "There are no playable pictures or clips in this presentation";
const NO_PHOTOS: &str = "This presentation has no photos to show when skipping videos";
const REVOKED: &str = "Immich access changed; reopen the presentation";

/// Imported files carry references only. Resolve any Immich clips while
/// handling the HTTP request, without blocking playback or trusting metadata
/// or authorization presented by the file itself.
pub(crate) async fn prepare_playlist_import(
    command: &mut Value,
    photos: &immich::Photos,
) -> Result<()> {
    if command["op"] != "import" {
        return Ok(());
    }
    command.as_object_mut().unwrap().remove("_immich_import");
    let Some(text) = command["text"].as_str() else {
        return Ok(());
    };
    let text = text.trim_start_matches('\u{feff}').trim();
    if !text.starts_with('{') {
        return Ok(());
    }
    let doc: Value = serde_json::from_str(text).context("Invalid playlist document")?;
    ensure!(doc["version"] == 1, "Unsupported playlist version");
    let epoch = photos.epoch();
    let scope = photos.scope();
    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    for playlist in doc["playlists"].as_array().context("Missing playlists")? {
        for item in playlist["items"].as_array().context("Missing items")? {
            let (album, id) = (self::text(item, "album"), self::text(item, "id"));
            if item["provider"] == "immich"
                && immich::api::valid_id(album)
                && immich::api::valid_id(id)
                && photos.permits(&scope, album)
                && seen.insert((album, id))
            {
                ensure!(refs.len() < crate::library_model::LIMIT, "Import too large");
                refs.push(json!({"album":album,"id":id}));
            }
        }
    }
    if !refs.is_empty() {
        let mut assets = timeout(Duration::from_secs(8), photos.resolve_available(&refs))
            .await
            .context("Timed out checking Immich playlist videos")??;
        ensure!(
            epoch == photos.epoch(),
            "Immich settings changed. Try importing again."
        );
        assets.retain(|asset| asset["type"] == "video");
        command["_immich_import"] = json!({"epoch":epoch,"scope":scope,"assets":assets});
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Videos {
    Skip,
    Poster,
    Play,
    Silent,
}

impl Videos {
    fn parse(value: &Value) -> Result<Self> {
        Ok(match value.as_str() {
            Some("skip") => Self::Skip,
            Some("poster") => Self::Poster,
            Some("play") => Self::Play,
            Some("silent") => Self::Silent,
            _ => bail!("Invalid video playback mode"),
        })
    }

    fn name(self) -> &'static str {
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
enum Phase {
    Loading,
    ImagePending,
    Still,
    ClipPending,
    Clip,
}

#[derive(Default)]
enum Timer {
    #[default]
    Off,
    Running(Instant),
    Held(Duration),
}

impl Timer {
    fn arm(&mut self, delay: Duration, held: bool) {
        *self = if held {
            Self::Held(delay)
        } else {
            Self::Running(Instant::now() + delay)
        };
    }

    fn hold(&mut self, held: bool) {
        match *self {
            Self::Running(deadline) if held => {
                *self = Self::Held(deadline.saturating_duration_since(Instant::now()))
            }
            Self::Held(delay) if !held => self.arm(delay, false),
            _ => (),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match *self {
            Self::Running(deadline) => Some(deadline),
            _ => None,
        }
    }
}

struct Task<T>(JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn done<T>(task: Option<&mut Task<T>>) -> Option<T> {
    match task {
        Some(task) => (&mut task.0).await.ok(),
        None => pending().await,
    }
}

async fn deadline(when: Option<Instant>) {
    match when {
        Some(when) => sleep_until(when).await,
        None => pending().await,
    }
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
}

struct Grouping {
    limit: usize,
    target: Option<usize>,
    explicit: bool,
    shuffled_starts: Vec<usize>,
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
            let video = asset["type"] == "video";
            if (starts.next_if_eq(&index).is_some()
                || self.target == Some(index)
                || anchor
                    .as_ref()
                    .is_some_and(|range| index == range.start || index == range.end))
                && let Some(range) = group.take()
            {
                slides.push(range);
                count = 0;
            }
            if video && videos == Videos::Skip && clicked_video != Some(index) {
                continue;
            }
            if video || (self.explicit && self.target == Some(index)) {
                slides.extend(group.take());
                slides.push(index..index + 1);
                count = 0;
                continue;
            }
            group.get_or_insert(index..index + 1).end = index + 1;
            count += 1;
            if count == self.limit {
                slides.extend(group.take());
                count = 0;
            }
        }
        slides.extend(group);
        slides
    }

    fn shuffle(&mut self, assets: &mut Vec<Value>, slides: &[Range<usize>]) {
        // Keep skipped videos with neighboring groups for later policy changes.
        let mut blocks = slides
            .iter()
            .enumerate()
            .map(|(i, slide)| {
                let start = if i == 0 { 0 } else { slide.start };
                let end = slides.get(i + 1).map_or(assets.len(), |next| next.start);
                start..end
            })
            .collect::<Vec<_>>();
        for i in (1..blocks.len()).rev() {
            blocks.swap(i, rand::random_range(0..=i));
        }
        if let Some(target) = self.target {
            let index = blocks
                .iter()
                .position(|block| block.contains(&target))
                .unwrap();
            blocks.swap(0, index);
        }
        let mut shuffled = Vec::with_capacity(assets.len());
        let mut target = None;
        for block in blocks {
            self.shuffled_starts.push(shuffled.len());
            if let Some(item) = self.target.filter(|item| block.contains(item)) {
                target = Some(shuffled.len() + item - block.start);
            }
            shuffled.extend(assets[block].iter_mut().map(std::mem::take));
        }
        *assets = shuffled;
        self.target = target;
    }
}

struct Clip {
    url: String,
    permit: immich::AssetPermit,
}

struct Show {
    options: Value,
    viewport: Option<&'static str>,
    album: Option<String>,
    epoch: u64,
    assets: Vec<Value>,
    slides: Vec<Range<usize>>,
    group: Grouping,
    videos: Videos,
    clicked_video: Option<usize>,
    has_videos: bool,
    has_images: bool,
    interval: Duration,
    index: usize,
    item: usize,
    paused: bool,
    phase: Phase,
    resuming: bool,
    missed: usize,
    frame: Option<Frame>,
    next: Option<(usize, Frame)>,
    fetch: Option<(usize, Task<Frame>)>,
    clip: Option<Clip>,
    clip_fetch: Option<Task<Option<Clip>>>,
    hold_music: bool,
    position: f64,
    timer: Timer,
    verify_at: Option<Instant>,
    verify: Option<Task<bool>>,
}

impl Show {
    fn new(mut command: Value, backend: &immich::Photos) -> Result<Self> {
        let epoch = backend.epoch();
        ensure!(command["epoch"].as_u64() == Some(epoch), REVOKED);
        let album = command["album"].as_str().map(str::to_owned);
        let resume = if command["restart"] != true && command["start_id"].is_null() {
            album
                .as_deref()
                .and_then(|album| backend.resume_id(epoch, album))
        } else {
            None
        };
        let explicit = command["start_id"].as_str().map(str::to_owned);
        let options = command["show"].take();
        let videos = Videos::parse(&options["videos"])?;
        let Value::Array(mut assets) = command["assets"].take() else {
            bail!(NO_ASSETS)
        };
        assets.retain(|asset| matches!(asset["type"].as_str(), Some("image" | "video")));
        ensure!(!assets.is_empty(), NO_ASSETS);
        let has_videos = assets.iter().any(|asset| asset["type"] == "video");
        let has_images = assets.iter().any(|asset| asset["type"] == "image");
        let find = |id| {
            assets
                .iter()
                .position(|asset| asset["id"].as_str() == Some(id))
        };
        let clicked = explicit.as_deref().and_then(find);
        ensure!(
            explicit.is_none() || clicked.is_some(),
            "The selected album asset is unavailable"
        );
        let mut clicked_video =
            clicked.filter(|&index| videos == Videos::Skip && assets[index]["type"] == "video");
        ensure!(
            videos != Videos::Skip || has_images || clicked_video.is_some(),
            NO_PHOTOS
        );
        let target = clicked.or_else(|| {
            resume
                .as_deref()
                .and_then(find)
                .filter(|&index| videos != Videos::Skip || assets[index]["type"] == "image")
        });
        let mut group = Grouping {
            limit: match text(&options, "layout") {
                "pair" => 2,
                "mosaic" => 4,
                _ => 1,
            },
            target,
            explicit: explicit.is_some(),
            shuffled_starts: Vec::new(),
        };
        let mut slides = group.ranges(&assets, videos, clicked_video, None);
        if options["shuffle"] == true {
            group.shuffle(&mut assets, &slides);
            clicked_video = clicked_video.and(group.target);
            slides = group.ranges(&assets, videos, clicked_video, None);
        }
        let index = group.target.map_or(0, |item| {
            slides.iter().position(|slide| slide.start == item).unwrap()
        });
        let item = slides[index].start;
        let interval = Duration::from_secs(options["interval"].as_u64().unwrap_or(12));
        Ok(Self {
            options,
            viewport: None,
            album,
            epoch,
            assets,
            slides,
            group,
            videos,
            clicked_video,
            has_videos,
            has_images,
            interval,
            index,
            item,
            paused: false,
            phase: Phase::Loading,
            resuming: explicit.is_none() && target.is_some(),
            missed: 0,
            frame: None,
            next: None,
            fetch: None,
            clip: None,
            clip_fetch: None,
            hold_music: false,
            position: 0.,
            timer: Timer::Off,
            verify_at: None,
            verify: None,
        })
    }

    fn next_index(&self) -> Option<usize> {
        if self.index + 1 < self.slides.len() {
            Some(self.index + 1)
        } else if self.options["repeat"] == true {
            Some(0)
        } else {
            None
        }
    }

    fn clip_slide(&self) -> bool {
        self.videos.plays() && self.assets[self.item]["type"] == "video"
    }

    fn layout(&self) -> &str {
        match self.viewport {
            Some(layout) => layout,
            None => text(&self.options, "layout"),
        }
    }

    fn revoked(&self, backend: &immich::Photos) -> bool {
        self.epoch != backend.epoch()
            || self.frame.as_ref().is_some_and(Frame::revoked)
            || self.clip.as_ref().is_some_and(|clip| clip.permit.revoked())
    }

    fn timed(&self) -> bool {
        !self.interval.is_zero()
            && (self.slides.len() > 1 || self.options["repeat"] != true || self.clip_slide())
    }

    fn shown(&self) -> impl Iterator<Item = usize> + '_ {
        let paths = self.frame.iter().flat_map(Frame::indices);
        let clip = self
            .frame
            .as_ref()
            .is_none_or(Frame::is_empty)
            .then_some(self.item);
        paths.chain(clip)
    }

    fn begin(&mut self, backend: &immich::Photos, dir: &Path) {
        self.phase = Phase::Loading;
        self.timer = Timer::Off;
        self.clip = None;
        self.clip_fetch = None;
        self.hold_music = false;
        self.verify_at = None;
        self.verify = None;
        if self.frame.is_none() {
            self.fetch_frame(backend, dir, self.index);
        }
        if self.clip_slide() {
            let asset = self.assets[self.item].clone();
            let backend = backend.clone();
            let epoch = self.epoch;
            self.clip_fetch = Some(Task(tokio::spawn(async move {
                timeout(READINESS, async {
                    let permit = backend.asset_permit(epoch, &asset).await?;
                    let url = backend
                        .video(text(&asset, "album"), text(&asset, "id"))
                        .await?;
                    Ok::<_, anyhow::Error>(Clip { url, permit })
                })
                .await
                .ok()?
                .ok()
            })));
        }
    }

    fn fetch_frame(&mut self, backend: &immich::Photos, dir: &Path, index: usize) {
        if self
            .fetch
            .as_ref()
            .is_some_and(|(pending, _)| *pending == index)
        {
            return;
        }
        let assets = self.slides[index]
            .clone()
            .filter(|&i| {
                self.videos != Videos::Skip
                    || self.assets[i]["type"] == "image"
                    || self.clicked_video == Some(i)
            })
            .map(|i| (i, self.assets[i].clone()))
            .collect();
        self.fetch = Some((
            index,
            Task(tokio::spawn(stage::load(
                backend.clone(),
                dir.to_owned(),
                self.epoch,
                assets,
            ))),
        ));
    }

    fn verify(&mut self, backend: &immich::Photos) {
        let assets = self
            .shown()
            .map(|i| self.assets[i].clone())
            .collect::<Vec<_>>();
        let epoch = self.epoch;
        let backend = backend.clone();
        self.verify = Some(Task(tokio::spawn(async move {
            for asset in assets {
                if let Err(error) = backend.asset_permit(epoch, &asset).await
                    && matches!(
                        error.downcast_ref::<Error>(),
                        Some(Error::Denied | Error::Missing | Error::Changed | Error::Setup)
                    )
                {
                    return false;
                }
            }
            true
        })));
    }
}

pub(crate) struct Event(EventKind);

enum EventKind {
    Backend,
    Frame(Option<Frame>),
    Clip(Option<Clip>),
    Timer,
    Verify,
    Checked(bool),
    Checkpoint,
}

pub(crate) struct Photos {
    backend: immich::Photos,
    updates: watch::Receiver<()>,
    dir: PathBuf,
    show: Option<Show>,
    token: u64,
    generation: u64,
    error: Option<&'static str>,
    checkpoint_at: Option<Instant>,
    reduced_motion: bool,
}

impl Photos {
    pub(crate) async fn open(data: &Path) -> Result<Self> {
        let backend = immich::Photos::with_parallelism(2, 8);
        let (cache, dir) = tokio::try_join!(
            cache::Cache::open(data.join("photo-cache")),
            stage::open(data)
        )?;
        backend.open(data, cache).await?;
        let updates = backend.updates();
        Ok(Self {
            backend,
            updates,
            dir,
            show: None,
            token: 0,
            generation: 0,
            error: None,
            checkpoint_at: None,
            reduced_motion: false,
        })
    }

    pub(crate) fn backend(&self) -> &immich::Photos {
        &self.backend
    }
    pub(crate) fn active(&self) -> bool {
        self.show.is_some()
    }
    pub(crate) fn paused(&self) -> bool {
        self.show.as_ref().is_some_and(|show| show.paused)
    }
    pub(crate) fn soundtrack(&self) -> Option<&str> {
        self.show.as_ref()?.options["music"].as_str()
    }
    pub(crate) fn audible_clip(&self) -> bool {
        self.show.as_ref().is_some_and(|show| {
            show.videos == Videos::Play
                && (show.hold_music || matches!(show.phase, Phase::ClipPending | Phase::Clip))
        })
    }

    pub(crate) fn set_reduced_motion(&mut self, enabled: bool) -> Option<Value> {
        if self.reduced_motion == enabled {
            return None;
        }
        self.reduced_motion = enabled;
        self.active().then(|| self.plan(false))
    }

    pub(crate) fn view(&self) -> Value {
        let Some(show) = &self.show else {
            return json!({"active":false,"paused":false,"index":0,"count":0,"error":self.error});
        };
        let asset = &show.assets[show.item];
        json!({
            "active":true,"paused":show.paused,"standby":false,
            "loading":matches!(show.phase, Phase::Loading | Phase::ImagePending | Phase::ClipPending),
            "video":show.phase == Phase::Clip,
            "index":show.index,"count":show.slides.len(),"title":asset["title"],"date":asset["date"],
            "album":asset["album"],"id":asset["id"],"name":show.options["name"],
            "layout":show.layout(),"base_layout":show.options["layout"],"videos":show.videos.name(),"has_videos":show.has_videos,
            "show_id":show.options["id"],"show_album":show.album,"show_generation":self.generation,
            "transition":show.options["transition"],"interval":show.interval.as_secs(),"music":show.options["music"],
            "repeat":show.options["repeat"],"shuffle":show.options["shuffle"],"error":self.error
        })
    }

    fn plan(&self, loading: bool) -> Value {
        let Some(show) = &self.show else {
            return json!({"op":"photo","active":false,"token":self.token});
        };
        let asset = &show.assets[show.item];
        let caption = text(asset, "date")
            .get(..10)
            .filter(|date| {
                date.bytes().enumerate().all(|(i, b)| {
                    if i == 4 || i == 7 {
                        b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                })
            })
            .unwrap_or_else(|| text(asset, "title"));
        let loading = loading || show.phase == Phase::Loading;
        let paths = if loading {
            Vec::new()
        } else {
            show.frame.iter().flat_map(Frame::paths).collect::<Vec<_>>()
        };
        let video = show.clip.as_ref().filter(|_| !loading)
            .map(|clip| json!({"url":clip.url,"muted":show.videos == Videos::Silent,"position":show.position}));
        let mut plan = json!({"op":"photo","active":true,"token":self.token,
            "layout":show.layout(),"base_layout":show.options["layout"],"transition":show.options["transition"],"paused":show.paused,
            "loading":loading,"paths":paths,"video":video,
            "interval":show.interval.as_secs(),"caption":caption,"reduced_motion":self.reduced_motion});
        if let Some((_, frame)) = &show.next
            && !frame.is_empty()
            && !frame.revoked()
        {
            plan["next"] = json!({"paths":frame.paths().collect::<Vec<_>>()});
        }
        plan
    }

    pub(crate) async fn event(&mut self) -> Event {
        let checkpoint = self.checkpoint_at;
        let show = self.show.as_mut();
        let result = if let Some(show) = show {
            tokio::select! {
                _ = self.updates.changed() => EventKind::Backend,
                frame = done(show.fetch.as_mut().map(|(_, task)| task)) => EventKind::Frame(frame),
                clip = done(show.clip_fetch.as_mut()) => EventKind::Clip(clip.flatten()),
                _ = deadline(show.timer.deadline()) => EventKind::Timer,
                _ = deadline(show.verify_at) => EventKind::Verify,
                ok = done(show.verify.as_mut()) => EventKind::Checked(ok.unwrap_or(true)),
                _ = deadline(checkpoint) => EventKind::Checkpoint,
            }
        } else {
            tokio::select! {
                _ = self.updates.changed() => EventKind::Backend,
                _ = deadline(checkpoint) => EventKind::Checkpoint,
            }
        };
        Event(result)
    }

    pub(crate) fn apply(&mut self, Event(event): Event) -> Option<Value> {
        if self
            .show
            .as_ref()
            .is_some_and(|show| show.revoked(&self.backend))
        {
            return self.revoked();
        }
        match event {
            EventKind::Backend => {
                let show = self.show.as_mut()?;
                if !show.next.as_ref().is_some_and(|(_, frame)| frame.revoked()) {
                    return None;
                }
                show.next = None;
                if let Some(index) = show.next_index().filter(|&index| index != show.index) {
                    show.fetch_frame(&self.backend, &self.dir, index);
                }
                Some(self.plan(false))
            }
            EventKind::Checkpoint => {
                self.checkpoint_at = None;
                let backend = self.backend.clone();
                tokio::spawn(async move {
                    let _ = backend.checkpoint_resume().await;
                });
                None
            }
            EventKind::Frame(frame) => {
                let show = self.show.as_mut()?;
                let (index, _) = show.fetch.take()?;
                if index == show.index && show.phase == Phase::Loading {
                    show.frame = Some(frame.unwrap_or_default());
                    self.present()
                } else {
                    show.next = frame.map(|frame| (index, frame));
                    Some(self.plan(false))
                }
            }
            EventKind::Clip(url) => {
                let show = self.show.as_mut()?;
                show.clip_fetch = None;
                show.clip = url;
                self.present()
            }
            EventKind::Timer => {
                let show = self.show.as_ref()?;
                match show.phase {
                    Phase::ImagePending => self.unavailable(NO_IMAGE),
                    Phase::ClipPending => self.finish_clip(true),
                    Phase::Still => {
                        if let Some(index) = show.next_index() {
                            Some(self.select(index))
                        } else {
                            self.stop()
                        }
                    }
                    _ => None,
                }
            }
            EventKind::Verify => {
                let show = self.show.as_mut()?;
                show.verify_at = None;
                show.verify(&self.backend);
                None
            }
            EventKind::Checked(ok) => {
                if !ok {
                    return self.revoked();
                }
                let show = self.show.as_mut()?;
                show.verify = None;
                show.verify_at = Some(Instant::now() + VERIFY);
                None
            }
        }
    }

    pub(crate) fn handle(&mut self, command: Value) -> Option<Result<Option<Value>>> {
        let op = text(&command, "op");
        if !matches!(op, "photo_start" | "photo" | "photo_event") {
            return None;
        }
        Some(match op {
            "photo_start" => self.start(command).map(Some),
            "photo" => self.control(&command),
            _ => Ok(self.native(&command)),
        })
    }

    fn start(&mut self, command: Value) -> Result<Value> {
        let mut show = Show::new(command, &self.backend)?;
        show.begin(&self.backend, &self.dir);
        self.error = None;
        self.generation += 1;
        self.token += 1;
        self.show = Some(show);
        Ok(self.plan(true))
    }

    pub(crate) fn stop(&mut self) -> Option<Value> {
        self.error = None;
        self.show.take()?;
        self.token += 1;
        self.checkpoint_at = None;
        let backend = self.backend.clone();
        tokio::spawn(async move {
            let _ = backend.flush_resume().await;
        });
        Some(self.plan(false))
    }

    pub(crate) async fn flush(&self) -> Result<()> {
        self.backend.flush_resume().await
    }

    fn revoked(&mut self) -> Option<Value> {
        let plan = self.stop();
        self.error = Some(REVOKED);
        plan
    }

    fn select(&mut self, index: usize) -> Value {
        let show = self.show.as_mut().unwrap();
        show.frame = show
            .next
            .take()
            .and_then(|(next, frame)| (next == index && !frame.revoked()).then_some(frame));
        if show
            .fetch
            .as_ref()
            .is_some_and(|(pending, _)| *pending != index)
        {
            show.fetch = None;
        }
        show.index = index;
        show.item = show.slides[index].start;
        show.position = 0.;
        show.begin(&self.backend, &self.dir);
        self.token += 1;
        self.present().unwrap_or_else(|| self.plan(true))
    }

    fn present(&mut self) -> Option<Value> {
        let show = self.show.as_mut()?;
        if show.revoked(&self.backend) {
            return self.revoked();
        }
        if show.phase != Phase::Loading || show.frame.is_none() || show.clip_fetch.is_some() {
            return None;
        }
        let frame = show.frame.as_ref().unwrap();
        if let Some(item) = frame.indices().next() {
            show.item = item;
        }
        show.hold_music = false;
        if show.clip.is_some() {
            show.phase = Phase::ClipPending;
        } else if !frame.is_empty() {
            show.phase = Phase::ImagePending;
            self.error = show.clip_slide().then_some(NO_VIDEO);
        } else {
            let reason = if show.assets[show.item]["type"] == "video" {
                NO_VIDEO
            } else {
                NO_IMAGE
            };
            return self.unavailable(reason);
        }
        show.timer.arm(READINESS, show.paused);
        if let Some(next) = show.next_index().filter(|&index| index != show.index)
            && show.next.as_ref().is_none_or(|(index, _)| *index != next)
        {
            show.fetch_frame(&self.backend, &self.dir, next);
        }
        Some(self.plan(false))
    }

    fn displayed(&mut self) {
        let show = self.show.as_mut().unwrap();
        show.missed = 0;
        show.resuming = false;
        show.verify_at = Some(Instant::now() + VERIFY);
        for index in show.shown() {
            self.backend
                .record_displayed(show.epoch, &show.assets[index]);
        }
        self.checkpoint_at
            .get_or_insert_with(|| Instant::now() + RESUME);
    }

    fn native(&mut self, command: &Value) -> Option<Value> {
        if command["token"].as_u64() != Some(self.token) {
            return None;
        }
        let show = self.show.as_mut()?;
        if show.revoked(&self.backend) {
            return self.revoked();
        }
        if matches!(show.phase, Phase::ClipPending | Phase::Clip)
            && let Some(position) = command["position"]
                .as_f64()
                .filter(|&position| position >= 0. && position.is_finite())
        {
            show.position = position;
        }
        match (show.phase, text(command, "event")) {
            (Phase::ImagePending, "displayed") => {
                show.phase = Phase::Still;
                show.timer = Timer::Off;
                if show.timed() {
                    show.timer.arm(show.interval, show.paused);
                }
                self.displayed();
                None
            }
            (Phase::ClipPending, "ready") => {
                show.phase = Phase::Clip;
                show.timer = Timer::Off;
                self.error = None;
                self.displayed();
                None
            }
            (Phase::ClipPending | Phase::Clip, "ended") => self.finish_clip(false),
            (Phase::ClipPending | Phase::Clip, "failed") => self.finish_clip(true),
            (Phase::ImagePending, "failed") => self.unavailable(NO_IMAGE),
            _ => None,
        }
    }

    fn finish_clip(&mut self, failed: bool) -> Option<Value> {
        let show = self.show.as_mut().unwrap();
        if !failed
            && show.videos == Videos::Play
            && !show.paused
            && !show.interval.is_zero()
            && let Some(next) = show
                .next_index()
                .filter(|&i| show.assets[show.slides[i].start]["type"] == "video")
        {
            // Do not briefly resume the soundtrack between consecutive clips
            // while the player and proxy set up the next rendition.
            show.missed = 0;
            let plan = self.select(next);
            if let Some(show) = &mut self.show {
                show.hold_music = true;
            }
            return Some(plan);
        }
        if failed && show.frame.as_ref().is_none_or(Frame::is_empty) {
            return self.unavailable(NO_VIDEO);
        }
        if show.verify_at.is_none() && show.verify.is_none() {
            show.verify_at = Some(Instant::now() + VERIFY);
        }
        show.clip = None;
        show.phase = Phase::Still;
        show.timer = Timer::Off;
        if !failed {
            show.position = 0.;
        }
        self.error = failed.then_some(NO_VIDEO);
        if !show.interval.is_zero() {
            show.timer.arm(
                if failed {
                    show.interval
                } else {
                    Duration::ZERO
                },
                show.paused,
            );
        }
        Some(self.plan(false))
    }

    fn unavailable(&mut self, reason: &'static str) -> Option<Value> {
        let show = self.show.as_mut().unwrap();
        show.missed += 1;
        let next = if show.missed >= show.slides.len() {
            None
        } else if std::mem::take(&mut show.resuming) && show.index != 0 {
            Some(0)
        } else {
            show.next_index()
        };
        let plan = if let Some(index) = next {
            Some(self.select(index))
        } else {
            self.stop()
        };
        self.error = Some(reason);
        plan
    }

    fn control(&mut self, command: &Value) -> Result<Option<Value>> {
        let action = text(command, "action");
        if action == "stop" {
            return Ok(self.stop());
        }
        let show = self
            .show
            .as_mut()
            .context("There is no active photo presentation")?;
        if show.revoked(&self.backend) {
            return Ok(self.revoked());
        }
        match action {
            "pause" | "resume" | "toggle" => {
                let paused = action == "pause" || (action == "toggle" && !show.paused);
                if show.paused == paused {
                    return Ok(None);
                }
                show.paused = paused;
                show.timer.hold(paused);
                Ok(Some(self.plan(false)))
            }
            "stop_music" => {
                show.options["music"] = Value::Null;
                Ok(None)
            }
            "layout" => {
                let layout = match text(command, "layout") {
                    "fit" => "fit",
                    "fill" => "fill",
                    _ => bail!("Invalid photo layout"),
                };
                if show.layout() == layout {
                    return Ok(None);
                }
                show.viewport = Some(layout);
                Ok(Some(self.plan(false)))
            }
            "videos" => self.set_videos(Videos::parse(&command["videos"])?),
            "next" | "previous" | "jump" | "next_video" => {
                let count = show.slides.len();
                let index = match action {
                    "next" => (show.index + 1) % count,
                    "previous" => show.index.checked_sub(1).unwrap_or(count - 1),
                    "next_video" => {
                        ensure!(show.videos.plays(), NO_ASSETS);
                        (1..=count)
                            .map(|step| (show.index + step) % count)
                            .find(|&index| show.assets[show.slides[index].start]["type"] == "video")
                            .context(NO_ASSETS)?
                    }
                    _ => command["index"]
                        .as_u64()
                        .and_then(|i| usize::try_from(i).ok())
                        .filter(|&i| i < count)
                        .context("Invalid photo position")?,
                };
                if index == show.index
                    && action != "next_video"
                    && !(show.phase == Phase::Still && show.clip_slide())
                {
                    return Ok(None);
                }
                show.missed = 0;
                show.resuming = false;
                Ok(Some(self.select(index)))
            }
            _ => bail!("Unknown photo control"),
        }
    }

    fn set_videos(&mut self, videos: Videos) -> Result<Option<Value>> {
        let show = self.show.as_mut().unwrap();
        if show.videos == videos {
            return Ok(None);
        }
        ensure!(videos != Videos::Skip || show.has_images, NO_PHOTOS);
        let regroup = show.has_videos && (show.videos == Videos::Skip || videos == Videos::Skip);
        show.videos = videos;
        show.clicked_video = None;
        let is_video = show.assets[show.item]["type"] == "video";
        if regroup {
            show.next = None;
            show.fetch = None;
            show.missed = 0;
            let keep = !is_video || videos != Videos::Skip;
            let anchor = if keep {
                show.slides[show.index].clone()
            } else {
                show.item..show.item
            };
            show.slides = show.group.ranges(&show.assets, videos, None, Some(anchor));
            if !keep {
                let index = show.slides.partition_point(|slide| slide.start < show.item)
                    % show.slides.len();
                show.resuming = false;
                return Ok(Some(self.select(index)));
            }
            show.index = show.slides.partition_point(|slide| slide.end <= show.item);
        }
        if is_video || show.phase == Phase::Loading {
            show.begin(&self.backend, &self.dir);
            self.token += 1;
            self.error = None;
            return Ok(self.present().or_else(|| Some(self.plan(false))));
        }
        if show.phase == Phase::Still {
            if !show.timed() {
                show.timer = Timer::Off;
            } else if matches!(show.timer, Timer::Off) {
                show.timer.arm(show.interval, show.paused);
            }
        }
        if let Some(index) = show.next_index().filter(|&index| index != show.index)
            && show.next.as_ref().is_none_or(|(next, _)| *next != index)
        {
            show.fetch_frame(&self.backend, &self.dir, index);
        }
        Ok(Some(self.plan(false)))
    }
}

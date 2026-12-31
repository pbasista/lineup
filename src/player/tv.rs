mod hud;
mod playback;
#[path = "qr.rs"]
mod qr;
mod quality;

use std::{
    borrow::Cow,
    collections::VecDeque,
    ffi::OsString,
    fmt::{self, Write as _},
    io::{self, Write as _},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ab_glyph::{Font, FontRef, ScaleFont, point};
use serde_json::{Value, json};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::{
    controller::{CHANNEL_DELAY_MS, channel_clock_ms},
    i18n::{Language, mark},
    library,
    osd::{self, Color, Control, Palette, Theme, panel},
};

use super::{
    Active, Mpv,
    photos::{self, Layout, PanMode, PanPosition, PanRate},
    preview::{self, Picture, Scene, Sheet},
    scenes::{FIRST_SAMPLE, History, SAMPLE_INTERVAL, capture_window},
};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const MARGIN: u32 = 54;
const CONTENT: u32 = WIDTH - 2 * MARGIN;
const PANEL_RADIUS: u32 = 16;
const PANEL_X: u32 = panel::linux(panel::INSET);
const PANEL_WIDTH: u32 = WIDTH - 2 * PANEL_X;
const PANEL_HEIGHT: u32 = panel::linux(panel::ROW_TOP + panel::ROW + panel::FOOT);
const PANEL_BOTTOM: u32 = HEIGHT - panel::linux(panel::BOTTOM);
const PANEL_Y: u32 = PANEL_BOTTOM - PANEL_HEIGHT;
const PANEL_LEFT: u32 = PANEL_X + panel::linux(panel::PADDING);
const PANEL_RIGHT: u32 = WIDTH - PANEL_LEFT;
const PANEL_RADIUS_PLAYER: u32 = panel::linux(panel::RADIUS);
const PANEL_TITLE_OFFSET: u32 = 8;
const PANEL_META_Y: u32 = PANEL_Y + 45;
const PANEL_STREAM_Y: u32 = PANEL_Y + 72;
const PANEL_CLOCK: Rect = Rect(PANEL_RIGHT - 230, PANEL_META_Y - 2, 230, 29);
const CONTROL_Y: u32 = HEIGHT - panel::linux(panel::BOTTOM + panel::FOOT + panel::ROW / 2.0);
const VIDEO_PANEL_Y: u32 =
    PANEL_BOTTOM - panel::linux(panel::VIDEO_ROW_TOP + panel::ROW + panel::VIDEO_FOOT);
const VIDEO_CONTROL_Y: u32 =
    HEIGHT - panel::linux(panel::BOTTOM + panel::VIDEO_FOOT + panel::ROW / 2.0);
const VIDEO_BASELINE: u32 = VIDEO_PANEL_Y + panel::linux(panel::VIDEO_BASELINE);
const VIDEO_CLOCK_WIDTH: u32 = panel::linux(panel::VIDEO_CLOCK_WIDTH);
const VIDEO_ACTION_WIDTH: u32 = panel::linux(panel::VIDEO_ACTION_WIDTH);
const VIDEO_TEXT_SIZE: u32 = panel::linux(16.0);
const VIDEO_DETAIL_SIZE: u32 = panel::linux(13.0);
const VIDEO_GAP: u32 = panel::linux(8.0);
const CONTROL_DIAMETER: u32 = panel::linux(panel::DIAMETER);
const CONTROL_RING: u8 = 3;
const IDLE_PANEL_Y: u32 = 559;
const STILL_ACTION: Rect = Rect(434, 551, 404, 36);
const VIDEO_CAPTION_Y: u32 = VIDEO_PANEL_Y - 20;
const CLIP_NAVIGATION: &str = mark("↑↓  ·  OK Play  ·  → Playlists");
const PHONE_SETUP: &str = mark("For phone access, see “Install on Linux” in the README.");
const PROGRESS_HEIGHT: u32 = 6;
const BODY_LAYER: usize = 0;
const TRANSPORT_LAYER: usize = 1;
const PROGRESS_LAYER: usize = 2;
const MARKS_LAYER: usize = 3;
const GALLERY: Rect = Rect(40, 95, 480, 390);
const AUDIO_DETAIL: Rect = Rect(555, GALLERY.1, 685, GALLERY.3);
const NO_IMAGE: Option<Bitmap> = None;
const PHOTO_META_Y: u32 = 610;
const PHOTO_DRAWER_Y: u32 = 553;
const PHOTO_TRACK_Y: u32 = 638;
const PHOTO_AMBIENT_X: u32 = 840;
const STILL_DRAWER_Y: u32 = 500;
const STILL_BADGE_LAYER: usize = 5;
const STILL_BADGE_HEIGHT: u32 = 41;
const CHANNEL_LAYER: usize = 4;
const PLAYLIST_LAYER: usize = CHANNEL_LAYER + 1;
const PLAYLIST_ROWS: usize = 6;
const PLAYLIST_WIDTH: u32 = osd::panel::linux(690.0);
const PLAYLIST_TOP: u32 = osd::panel::linux(64.0);
const PLAYLIST_ROW: u32 = osd::panel::linux(osd::panel::ROW);
const PLAYLIST_ROW_STEP: u32 = osd::panel::linux(osd::panel::ROW + 4.0);
const PLAYLIST_FOOT: u32 = 58;
const CHANNEL_VIDEO: Rect = Rect(828, 92, 398, 134);
const CHANNEL_AUDIO: Rect = Rect(AUDIO_DETAIL.0, 183, AUDIO_DETAIL.2, 134);
const CHANNEL_IDLE: Rect = Rect(752, 67, 474, 134);
const CHANNEL_STILL: Rect = Rect(848, 516, 378, 134);
const CHANNEL_PHOTO: Rect = Rect(752, 566, 474, 134);
const CHANNEL_STEP_MS: u64 = 100;
const CHANNEL_STEPS: usize = CHANNEL_DELAY_MS.div_ceil(CHANNEL_STEP_MS) as usize;

impl Theme {
    fn from_settings(settings: &Value) -> Self {
        if settings["tv_theme"] == "light" {
            Self::Light
        } else {
            Self::Dark
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Display {
    pixels: (u32, u32),
    aspect: Option<f64>,
}

impl Display {
    pub(super) fn new(pixels: (u32, u32), aspect: Option<f64>) -> Self {
        Self { pixels, aspect }
    }
}

impl From<(u32, u32)> for Display {
    fn from(pixels: (u32, u32)) -> Self {
        Self::new(pixels, None)
    }
}

/// Fit the design canvas inside the display without stretching circles, text,
/// or QR modules on a screen that is not 16:9.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Canvas(u32, u32);

impl Default for Canvas {
    fn default() -> Self {
        Self(WIDTH, HEIGHT)
    }
}

impl Canvas {
    fn for_display(display: Display) -> Self {
        // DRM may render into a native video framebuffer and stretch it for
        // scanout. Lay out ASS in the physical aspect, not that raster's aspect.
        let aspect = display
            .aspect
            .filter(|&value| value > 0.0 && value.is_finite())
            .unwrap_or_else(|| f64::from(display.pixels.0) / f64::from(display.pixels.1));
        let width = (aspect * f64::from(HEIGHT)).round() as u32;
        if width >= WIDTH {
            Self(width, HEIGHT)
        } else {
            Self(WIDTH, (f64::from(WIDTH) / aspect).round() as u32)
        }
    }

    fn position(self, x: u32, y: u32) -> (u32, u32) {
        (x + (self.0 - WIDTH) / 2, y + (self.1 - HEIGHT) / 2)
    }
}

#[derive(Clone, Copy)]
struct Timeline {
    theme: Theme,
    duration: f64,
    alpha: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Progress {
    theme: Theme,
    alpha: u8,
    filled: u32,
}

impl Timeline {
    fn for_view(theme: Theme, video: Video, audio: bool, duration: f64, fade: u8) -> Option<Self> {
        let alpha = if audio {
            0
        } else if matches!(video, Video::Ready) && fade < 255 {
            fade
        } else {
            return None;
        };
        (duration.is_finite() && duration > 0.0).then_some(Self {
            theme,
            duration,
            alpha,
        })
    }

    fn x_at(self, position: f64, width: u32) -> u32 {
        (osd::progress_fraction(position, self.duration) * f64::from(width)) as u32
    }

    fn progress(self, position: f64, canvas: Canvas) -> Progress {
        Progress {
            theme: self.theme,
            alpha: self.alpha,
            filled: self.x_at(position, canvas.0),
        }
    }

    fn segment_span(self, segment: &Value, width: u32) -> Option<(u32, u32)> {
        let start = super::seconds(&segment["start"]);
        let end = super::seconds(&segment["end"]);
        if end <= start || start >= self.duration {
            return None;
        }
        // Keep even subpixel segments visible at 480p, including at the right edge.
        let left = self.x_at(start, width).min(width - 4);
        let right = self.x_at(end, width).max(left + 4);
        Some((left, right))
    }

    fn marks(self, segments: &[Value], width: u32) -> Vec<Mark> {
        let mut edges = Vec::new();
        for segment in segments {
            let Some((left, right)) = self.segment_span(segment, width) else {
                continue;
            };
            let ink = self
                .theme
                .segment_ink(segment["category"].as_str(), segment["skip"] == true);
            edges.push((left, true, ink));
            edges.push((right, false, ink));
        }
        edges.sort_unstable();

        let mut marks = Vec::new();
        let mut active = Vec::<(SegmentInk, usize)>::new();
        let mut left = 0;
        for (right, entering, ink) in edges {
            if left < right {
                // Share the height only where distinct colors overlap. Duplicate
                // ranges for the same category do not take additional rows.
                let lanes = (active.len() as u32).min(PROGRESS_HEIGHT);
                for (i, &(ink, _)) in (0..lanes).zip(&active) {
                    let top = i * PROGRESS_HEIGHT / lanes;
                    let bottom = (i + 1) * PROGRESS_HEIGHT / lanes;
                    marks.push(Mark {
                        area: Rect(left, top, right - left, bottom - top),
                        ink,
                    });
                }
            }
            left = right;
            match active.binary_search_by_key(&ink, |&(ink, _)| ink) {
                Ok(i) if entering => active[i].1 += 1,
                Ok(i) if active[i].1 == 1 => {
                    active.remove(i);
                }
                Ok(i) => active[i].1 -= 1,
                Err(i) => active.insert(i, (ink, 1)),
            }
        }
        marks
    }
}

impl Theme {
    fn segment_ink(self, category: Option<&str>, skip: bool) -> SegmentInk {
        let color = self.marker(category.unwrap_or_default());
        let played = if skip {
            color
        } else {
            osd::blend(color, self.palette().marker_mute)
        };
        SegmentInk {
            played,
            // Desaturate toward gray, rather than losing dark colors against black.
            future: osd::blend(played, [80; 3]),
        }
    }
}

impl Progress {
    fn draw(self, canvas: Canvas) -> Ass {
        let mut ass = Ass::new(canvas);
        self.append(&mut ass);
        ass
    }

    fn append(self, ass: &mut Ass) {
        let p = self.theme.palette();
        let canvas = ass.1;
        // Use the display edges, not the inset canvas for text and controls.
        if self.filled > 0 {
            ass.rect_at(
                Rect(0, 0, self.filled, PROGRESS_HEIGHT),
                p.accent,
                self.alpha,
            );
        }
        if self.filled < canvas.0 {
            ass.rect_at(
                Rect(self.filled, 0, canvas.0 - self.filled, PROGRESS_HEIGHT),
                [0; 3],
                self.alpha,
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SegmentInk {
    played: Color,
    future: Color,
}

#[derive(PartialEq, Eq)]
struct Mark {
    area: Rect,
    ink: SegmentInk,
}

impl Mark {
    fn right(&self) -> u32 {
        self.area.0 + self.area.2
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MarkView {
    canvas: Canvas,
    alpha: u8,
    filled: u32,
}

impl MarkView {
    fn draw(self, spans: &[Mark]) -> Ass {
        let mut ass = Ass::new(self.canvas);
        self.append(&mut ass, spans);
        ass
    }

    fn append(self, ass: &mut Ass, spans: &[Mark]) {
        for mark in spans {
            let Rect(left, y, w, h) = mark.area;
            let right = left + w;
            let split = self.filled.clamp(left, right);
            if split > left {
                ass.rect_at(Rect(left, y, split - left, h), mark.ink.played, self.alpha);
            }
            if split < right {
                ass.rect_at(
                    Rect(split, y, right - split, h),
                    mark.ink.future,
                    self.alpha,
                );
            }
        }
    }
}

#[derive(Default)]
struct Marks {
    layout: Option<(Theme, f64, u32)>,
    segments: Value,
    spans: Vec<Mark>,
    shown: Option<MarkView>,
}

impl Marks {
    fn update_layout(&mut self, timeline: Timeline, segments: &Value, width: u32) -> bool {
        let layout = (timeline.theme, timeline.duration, width);
        let changed_segments = &self.segments != segments;
        if self.layout == Some(layout) && !changed_segments {
            return false;
        }
        let rows = segments.as_array().map_or(&[][..], Vec::as_slice);
        let spans = timeline.marks(rows, width);
        self.layout = Some(layout);
        if changed_segments {
            self.segments.clone_from(segments);
        }
        if self.spans == spans {
            return false;
        }
        self.spans = spans;
        self.shown = None;
        true
    }

    fn view(&self, progress: Progress, canvas: Canvas) -> Option<MarkView> {
        self.spans.first()?;
        let filled = progress.filled;
        let passed = self.spans.partition_point(|mark| mark.right() <= filled);
        let filled = if self
            .spans
            .get(passed)
            .is_some_and(|mark| mark.area.0 < filled)
        {
            filled
        } else {
            // Moving within a gap does not change any category pixels.
            passed.checked_sub(1).map_or(0, |i| self.spans[i].right())
        };
        Some(MarkView {
            canvas,
            alpha: progress.alpha,
            filled,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Rect(u32, u32, u32, u32);

impl Rect {
    fn inset(self, pad: u32) -> Self {
        let Self(x, y, w, h) = self;
        Self(x + pad, y + pad, w - 2 * pad, h - 2 * pad)
    }

    fn pixels(self, canvas: Canvas, dims: (u32, u32)) -> Self {
        let Self(x, y, w, h) = self;
        let (x, y) = canvas.position(x, y);
        let (left, top) = (x * dims.0 / canvas.0, y * dims.1 / canvas.1);
        Self(
            left,
            top,
            (x + w) * dims.0 / canvas.0 - left,
            (y + h) * dims.1 / canvas.1 - top,
        )
    }

    fn fit(self, (w, h): (u32, u32)) -> Self {
        let Self(x, y, dw, dh) = self;
        let fw = dw.min(dh * w / h);
        let fh = dh.min(dw * h / w);
        Self(x + (dw - fw) / 2, y + (dh - fh) / 2, fw, fh)
    }
}

type BitmapSource<'a> = (&'a Path, (u32, u32), Rect);

#[derive(PartialEq, Eq)]
struct Bitmap {
    path: PathBuf,
    w: u32,
    h: u32,
    pixels: Rect,
    stride: u32,
    offset: u32,
}

impl Bitmap {
    fn picture_change(
        shown: Option<&Self>,
        image: Option<&Picture>,
        rect: Rect,
        view: &View<'_>,
    ) -> Option<Option<Self>> {
        Self::change(
            shown,
            image.map(|image| {
                let size = (image.width, image.height);
                (
                    &*image.path,
                    size,
                    rect.pixels(view.canvas, view.dims).fit(size),
                )
            }),
        )
    }
    fn change(shown: Option<&Self>, desired: Option<BitmapSource<'_>>) -> Option<Option<Self>> {
        Self::crop_change(
            shown,
            desired.map(|(path, (w, h), pixels)| ((path, (w, h), pixels), w * 4, 0)),
        )
    }

    fn crop_change(
        shown: Option<&Self>,
        desired: Option<(BitmapSource<'_>, u32, u32)>,
    ) -> Option<Option<Self>> {
        match (shown, desired) {
            (Some(image), Some(((path, (w, h), pixels), stride, offset)))
                if image.path == path
                    && (image.w, image.h) == (w, h)
                    && image.pixels == pixels
                    && image.stride == stride
                    && image.offset == offset =>
            {
                None
            }
            (_, Some(((path, (w, h), pixels), stride, offset))) => Some(Some(Self {
                path: path.into(),
                w,
                h,
                pixels,
                stride,
                offset,
            })),
            (Some(_), None) => Some(None),
            (None, None) => None,
        }
    }

    async fn submit(&self, id: usize, offset: u32, mpv: &mut Mpv) -> io::Result<()> {
        let Rect(x, y, dw, dh) = self.pixels;
        mpv.send(json!({"name":"overlay-add","id":id,"x":x,"y":y,"file":self.path,
            "offset":offset,"fmt":"bgra","w":self.w,"h":self.h,"stride":self.stride,"dw":dw,"dh":dh})).await?;
        Ok(())
    }
}

type ArtJob = JoinHandle<Option<Arc<Picture>>>;
type SceneJob = (
    CancellationToken,
    JoinHandle<(Option<Scene>, Option<Sheet>)>,
);

#[derive(Clone, Copy)]
pub(super) enum Video {
    None,
    Loading { hint: bool },
    Ready,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct StreamInfo {
    pub(super) resolution: String,
    pub(super) frame_rate: String,
    pub(super) dynamic_range: &'static str,
    pub(super) audio: String,
    pub(super) subtitles: String,
}

pub(super) struct Playback {
    pub status: &'static str,
    pub video: Video,
    pub gpu: bool,
    pub duration: f64,
    pub volume: f64,
    pub sample: bool,
    pub settled: bool,
}

#[derive(PartialEq, Eq)]
struct AudioSample {
    theme: Theme,
    time: Option<PlaybackTime>,
    progress: Option<Progress>,
    marks: Option<MarkView>,
}

struct CachedAudioSample {
    sample: AudioSample,
    position: f64,
}

#[derive(Default)]
struct StartTitle {
    // Reloads (e.g. an audio switch or a decoder retry) can change the
    // generation without changing the queue entry. Remember it across gaps.
    key: String,
    visible: Option<(Instant, ToastLayout)>,
    prepared: Option<ToastLayout>,
    submitted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ToastLayout {
    canvas: Canvas,
    theme: Theme,
    lang: Language,
}

enum TitleUpdate<'a> {
    Hidden,
    Unchanged,
    Draw(&'a Value),
}

impl StartTitle {
    fn update<'a>(
        &mut self,
        now: Instant,
        playing: Option<&'a Value>,
        layout: Option<ToastLayout>,
    ) -> TitleUpdate<'a> {
        let previous = self.visible.take();
        let Some(item) = playing else {
            return TitleUpdate::Hidden;
        };
        let key = text(item, "key");
        let new_clip = self.key != key;
        if new_clip {
            key.clone_into(&mut self.key);
        }
        // Audio and the interactive HUD already identify the clip. Never
        // queue up a second announcement to appear when they close.
        let Some(layout) = layout else {
            return TitleUpdate::Hidden;
        };
        let until = if new_clip {
            if text(item, "title").trim().is_empty() {
                return TitleUpdate::Hidden;
            }
            now + Duration::from_secs(3)
        } else if let Some((until, _)) = previous.filter(|(until, _)| now < *until) {
            until
        } else {
            return TitleUpdate::Hidden;
        };
        self.visible = Some((until, layout));
        if !new_clip && previous == self.visible {
            TitleUpdate::Unchanged
        } else {
            TitleUpdate::Draw(item)
        }
    }
}

enum Drawer<'a> {
    Closed,
    Playlists(PlaylistWindow<'a>),
    Quality(quality::Picker),
    Channel(ChannelPreview<'a>),
}

impl Drawer<'_> {
    fn closed(&self) -> bool {
        matches!(self, Self::Closed)
    }

    fn modal(&self) -> bool {
        matches!(self, Self::Playlists(_) | Self::Quality(_))
    }
}

enum DrawerLayout {
    Video,
    Audio,
    Idle,
    Still,
}

struct View<'a> {
    state: &'a Value,
    tv: &'a Value,
    settings: &'a Value,
    queue: &'a [Value],
    dims: (u32, u32),
    canvas: Canvas,
    theme: Theme,
    lang: Language,
    presenting: bool,
    drawer: Drawer<'a>,
}

impl<'a> View<'a> {
    fn new(state: &'a Value, queue: &'a [Value], display: Display) -> Self {
        let tv = &state["tv"];
        let settings = &state["settings"];
        let theme = Theme::from_settings(settings);
        let lang = Language::from_settings(settings);
        let canvas = Canvas::for_display(display);
        let show = &state["presentation"];
        let presenting = show["active"] == true;
        let picker = if presenting {
            None
        } else {
            PlaylistWindow::new(tv)
        };
        let drawer = if let Some(window) = picker {
            Drawer::Playlists(window)
        } else if let Some(picker) = (!presenting)
            .then(|| quality::Picker::new(tv, canvas, theme))
            .flatten()
        {
            Drawer::Quality(picker)
        } else if presenting && show["standby"] == true {
            Drawer::Closed
        } else {
            ChannelPreview::new(tv, queue, lang).map_or(Drawer::Closed, Drawer::Channel)
        };
        Self {
            state,
            tv,
            settings,
            queue,
            dims: display.pixels,
            canvas,
            theme,
            lang,
            presenting,
            drawer,
        }
    }

    // Queue entries have unique keys. Recheck the previously visible slot
    // before searching: playback ticks and metadata edits rarely move it.
    fn queue_index(&self, key: &Value, hint: Option<usize>) -> Option<usize> {
        if key.is_null() {
            return None;
        }
        hint.filter(|&i| self.queue.get(i).is_some_and(|item| item["key"] == *key))
            .or_else(|| self.queue.iter().position(|item| item["key"] == *key))
    }
}

// Separate from the normal request IDs: a successful movement acknowledgment
// is not a playback event and should never trigger another pass over the TV.
const PHOTO_MOVE_REPLY: i64 = -1;

struct NativeViewport {
    path: PathBuf,
    pending_load: Option<u64>,
    pending_pan: Option<u64>,
    pan_mode: Option<PanMode>,
    origin: (u32, u32),
}

#[derive(Default)]
struct NativePhoto {
    unavailable: bool,
    pan_supported: Option<bool>,
    viewport: Option<NativeViewport>,
}

impl NativePhoto {
    async fn show(
        &mut self,
        surface: &photos::Surface,
        position: PanPosition,
        mpv: &mut Mpv,
    ) -> io::Result<Option<Duration>> {
        if let Some(viewport) = &mut self.viewport
            && viewport.path.as_path() == &*surface.path
        {
            if viewport.pending_load.is_some() {
                return Ok(None);
            }
            if self.pan_supported == Some(false) {
                let (x, y) = surface.drm_origin(position);
                if viewport.origin != (x, y) {
                    mpv.write_ipc(&json!({
                        "command":["drm-photo-move", x, y],
                        "request_id":PHOTO_MOVE_REPLY,
                    }))
                    .await?;
                    viewport.origin = (x, y);
                }
                return Ok(surface.pan_cadence(position, PanRate::Drm));
            }
            if viewport.pan_mode != Some(position.mode) {
                let [elapsed, interval, reverse, held] = surface.drm_pan_args(position);
                viewport.pending_pan = Some(
                    mpv.send(json!(["drm-photo-pan", elapsed, interval, reverse, held]))
                        .await?,
                );
                viewport.pan_mode = Some(position.mode);
            }
        } else {
            let (aw, ah) = surface.drm_atlas().expect("DRM photo surface");
            let (x, y) = surface.drm_origin(position);
            let (w, h) = surface.size;
            let pending_load = mpv
                .send(json!([
                    "drm-photo-load",
                    &*surface.path,
                    aw,
                    ah,
                    w,
                    h,
                    x,
                    y
                ]))
                .await?;
            self.viewport = Some(NativeViewport {
                path: surface.path.to_path_buf(),
                pending_load: Some(pending_load),
                pending_pan: None,
                pan_mode: None,
                origin: (x, y),
            });
        }
        // Native motion is clocked by scanout, not by the IPC/update timer.
        Ok(None)
    }

    async fn clear(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        if self.viewport.is_some() {
            mpv.send(json!(["drm-photo-clear"])).await?;
            self.viewport = None;
        }
        Ok(())
    }

    fn reply(&mut self, message: &Value) -> Option<bool> {
        let success = message["error"] == "success";
        if message["request_id"] == PHOTO_MOVE_REPLY {
            if !success
                && self
                    .viewport
                    .as_ref()
                    .is_some_and(|v| v.pending_load.is_none())
            {
                // A VO can be rebuilt in the middle of an audio transition.
                self.viewport = None;
                return Some(true);
            }
            return Some(false);
        }
        let viewport = self.viewport.as_mut()?;
        let request = Some(message["request_id"].as_u64()?);
        if viewport.pending_load == request {
            viewport.pending_load = None;
            self.unavailable = !success;
            return Some(true);
        }
        if viewport.pending_pan == request {
            viewport.pending_pan = None;
            if message["error"] == "error running command" {
                // The atlas can be lost with an asynchronous VO rebuild.
                self.viewport = None;
            } else {
                // The previous patch can load an atlas but cannot pan it.
                self.pan_supported = Some(success);
            }
            return Some(!success);
        }
        None
    }
}

enum Picker {
    Playlists(PlaylistPicker<String>),
    Quality(quality::Picker),
}

pub(super) struct Tv {
    runtime: PathBuf,
    exe: OsString,
    client: LazyLock<Option<reqwest::Client>>,
    art: Option<Arc<Picture>>,
    art_url: String,
    art_job: Option<ArtJob>,
    art_cache: VecDeque<(String, Arc<Picture>)>,
    scene_job: Option<SceneJob>,
    capture_samples: Option<std::ops::Range<u64>>,
    scenes: History,
    sheet: Option<Sheet>,
    last_position: Option<f64>,
    played_until_sample: f64,
    time_floor: Option<f64>,
    last_activity: Instant,
    activity: Option<(Value, Value, Value, bool)>,
    last_visible: Option<Instant>,
    caption_pos: u32,
    lang: Language,
    qr: ConnectionQr,
    ass: [Ass; PLAYLIST_LAYER + 1],
    failed_ass: [bool; PLAYLIST_LAYER + 1],
    playback_body: Option<playback::Body>,
    playback_transport: Option<playback::Transport>,
    current_index: Option<usize>,
    playing_index: Option<usize>,
    audio_sample: Option<CachedAudioSample>,
    start_title: StartTitle,
    video_hud: Option<CachedVideoHud>,
    channel_preview: Option<CachedChannelPreview>,
    picker: Option<Picker>,
    pub(super) reading_display: Arc<AtomicBool>,
    progress: Option<Progress>,
    marks: Marks,
    images: [Option<Bitmap>; 6],
    shades: [Option<tempfile::TempPath>; 4],
    preview: &'static str,
    attached: bool,
    presenting: bool,
    photos: photos::Layer,
    native_photo: NativePhoto,
    photo_motion: Option<(Instant, PanRate)>,
    still: Still,
    photo_hud: Option<PhotoHud<String>>,
    still_hud: Option<hud::StillHud<String>>,
    photo_track: Option<(String, Instant)>,
}

impl Tv {
    pub fn new(runtime: PathBuf, exe: OsString, cache: crate::cache::Cache) -> Self {
        Self {
            scenes: History::new(cache, runtime.clone()),
            runtime,
            exe,
            // A video-only TV session has no artwork or scene requests.
            client: LazyLock::new(preview::client),
            art: None,
            art_url: String::new(),
            art_job: None,
            art_cache: VecDeque::new(),
            scene_job: None,
            capture_samples: std::env::var_os("LINEUP_CAPTURE_SCENES")
                .filter(|value| value == "1")
                .map(|_| 0..0),
            sheet: None,
            last_position: None,
            played_until_sample: FIRST_SAMPLE as f64,
            time_floor: None,
            last_activity: Instant::now(),
            activity: None,
            last_visible: None,
            caption_pos: 100,
            lang: Language::default(),
            qr: Default::default(),
            ass: Default::default(),
            failed_ass: Default::default(),
            playback_body: None,
            playback_transport: None,
            current_index: None,
            playing_index: None,
            audio_sample: None,
            start_title: StartTitle::default(),
            video_hud: None,
            channel_preview: None,
            picker: None,
            reading_display: Arc::default(),
            progress: None,
            marks: Marks::default(),
            images: [NO_IMAGE; 6],
            shades: Default::default(),
            preview: "Off",
            attached: false,
            presenting: false,
            photos: Default::default(),
            native_photo: Default::default(),
            photo_motion: None,
            still: Still::default(),
            photo_hud: None,
            still_hud: None,
            photo_track: None,
        }
    }

    pub(crate) fn photo(&mut self, frame: Option<photos::Frame>) {
        self.photo_motion = None;
        self.photos.set(frame);
    }

    pub(super) fn photo_update_at(&self) -> Option<Instant> {
        self.photo_motion.map(|(at, _)| at)
    }

    pub(super) async fn stop_photo_updates(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        self.photo_motion = None;
        self.native_photo.clear(mpv).await
    }

    pub(super) async fn photo_vo_lost(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        self.native_photo.unavailable = false;
        self.stop_photo_updates(mpv).await
    }

    pub(super) fn photo_reply(&mut self, message: &Value) -> Option<bool> {
        self.native_photo.reply(message)
    }

    pub(super) fn set_photo_hold(&mut self, show: &Value) {
        let held = show["active"] != true || show["paused"] == true || show["standby"] == true;
        self.photos.set_pan_held(Instant::now(), held);
        if held {
            self.photo_motion = None;
        }
    }

    async fn pan_photo(
        &mut self,
        now: Instant,
        held: bool,
        reduced: bool,
        rate: PanRate,
        mpv: &mut Mpv,
    ) -> io::Result<Option<Duration>> {
        if matches!(rate, PanRate::Drm) {
            let visible = self.native_photo.viewport.as_ref().is_some_and(|viewport| {
                viewport.pending_load.is_none()
                    && self
                        .photos
                        .front
                        .as_ref()
                        .is_some_and(|surface| viewport.path.as_path() == &*surface.path)
            });
            let Some(position) = self.photos.pan_position(now, held, reduced, visible) else {
                return Ok(None);
            };
            let surface = self.photos.front.as_ref().expect("visible photo");
            self.native_photo.show(surface, position, mpv).await
        } else {
            Ok(self.photos.pan(now, held, reduced, rate))
        }
    }

    pub(super) async fn animate_photo(&mut self, now: Instant, mpv: &mut Mpv) -> io::Result<()> {
        let (_, rate) = self.photo_motion.take().expect("photo update scheduled");
        self.photo_motion = self
            .pan_photo(now, false, false, rate, mpv)
            .await?
            .map(|d| (now + d, rate));
        if !matches!(rate, PanRate::Drm)
            && let Some(surface) = self.photos.front.as_ref()
            && let Some(image) = self.images[0].as_mut()
            && image.offset != surface.offset
        {
            image.submit(0, surface.offset, mpv).await?;
            image.offset = surface.offset;
        }
        Ok(())
    }

    pub(super) fn set_still(&mut self, frame: Option<photos::Frame>) {
        if let Some(frame) = frame {
            self.still.staged = Some(frame);
        } else {
            self.still.clear();
        }
    }

    pub fn preview_label(&self) -> String {
        if self.presenting {
            return "Photo presentation".into();
        }
        self.scenes
            .preview_label()
            .unwrap_or_else(|| self.preview.to_owned())
    }

    pub fn scene_positions(&self) -> Vec<f64> {
        if self.presenting {
            Vec::new()
        } else {
            self.scenes.positions()
        }
    }

    pub fn scene_window_end(&self) -> usize {
        if self.presenting {
            0
        } else {
            self.scenes.window_end()
        }
    }

    pub fn interrupt(&mut self) {
        if let Some((token, _)) = &self.scene_job {
            token.cancel();
        }
        self.last_position = None;
        self.scenes.stop_animation();
    }

    pub(super) fn capture_ready(&self) -> Option<bool> {
        self.capture_samples.as_ref().map(|pending| {
            self.time_floor.is_some() && pending.is_empty() && self.scene_job.is_none()
        })
    }

    pub fn seek(&mut self, position: f64) {
        self.interrupt();
        self.start_title.visible = None;
        self.start_title.prepared = None;
        self.audio_sample = None;
        self.time_floor = Some(position);
        if let Some(pending) = &mut self.capture_samples {
            *pending = capture_window(position);
        }
        self.played_until_sample = self.played_until_sample.max(FIRST_SAMPLE as f64);
        self.last_activity = Instant::now();
    }

    pub fn reset_track(&mut self) {
        self.scenes.reset();
        self.reset_sampling();
    }

    fn reset_sampling(&mut self) {
        self.interrupt();
        self.start_title.visible = None;
        self.start_title.prepared = None;
        self.audio_sample = None;
        self.sheet = None;
        self.time_floor = None;
        self.played_until_sample = FIRST_SAMPLE as f64;
        self.last_activity = Instant::now();
        self.last_visible = None;
    }

    pub fn detach(&mut self) {
        if !self.attached {
            return;
        }
        self.attached = false;
        self.caption_pos = 100;
        self.reset_sampling();
        self.scenes.update(None, &Value::Null, 0., None);
        if let Some(job) = self.art_job.take() {
            job.abort();
        }
        self.art = None;
        self.art_url.clear();
        self.art_cache.clear();
        self.images = [NO_IMAGE; 6];
        self.ass = Default::default();
        self.failed_ass = Default::default();
        self.playback_body = None;
        self.playback_transport = None;
        self.current_index = None;
        self.playing_index = None;
        self.video_hud = None;
        self.channel_preview = None;
        self.picker = None;
        self.progress = None;
        self.marks = Marks::default();
        self.presenting = false;
        self.photos.detach();
        self.native_photo = NativePhoto::default();
        self.photo_motion = None;
        self.still.layer.detach();
        self.still.badge = None;
        self.photo_hud = None;
        self.still_hud = None;
        self.photo_track = None;
        self.preview = "Off (no display)";
    }

    async fn artwork(&mut self, url: &str) {
        if self.art_url != url {
            if let Some(job) = self.art_job.take() {
                job.abort();
            }
            url.clone_into(&mut self.art_url);
            self.art = None;
            if let Some(index) = self.art_cache.iter().position(|(key, _)| key == url) {
                let (key, picture) = self
                    .art_cache
                    .remove(index)
                    .expect("index came from this cache");
                self.art = Some(picture.clone());
                self.art_cache.push_back((key, picture));
            } else if !url.is_empty()
                && let Some(client) = self.client.as_ref().cloned()
            {
                self.art_job = Some(tokio::spawn(preview::artwork(
                    client,
                    url.into(),
                    self.runtime.clone(),
                )));
            }
        }
        if self.art_job.as_ref().is_some_and(JoinHandle::is_finished) {
            if let Some(picture) = self
                .art_job
                .take()
                .expect("job is finished")
                .await
                .ok()
                .flatten()
            {
                self.art = Some(picture.clone());
                if self.art_cache.len() == 6 {
                    self.art_cache.pop_front();
                }
                self.art_cache.push_back((self.art_url.clone(), picture));
            }
        }
    }

    async fn scene_work(
        &mut self,
        state: &Value,
        active: Option<&Active>,
        play: &Playback,
        dimmed: bool,
        live: bool,
    ) {
        let settings = &state["settings"];
        let mode = settings["scenes"]
            .as_str()
            .or_else(|| active?.load["settings"]["scenes"].as_str())
            .unwrap_or("auto");
        let allowed = !live && active.is_some_and(Active::audio_only) && mode != "artwork";
        let monotonic = play.settled && allowed;
        let position = active.map_or(0.0, |a| a.position);
        let segments = &state["skip_ranges"];
        let id = active
            .filter(|_| allowed)
            .and_then(|a| a.load["item"]["id"].as_str());
        self.scenes
            .update(id, segments, position, state["tv"]["scene_focus"].as_u64());
        if !allowed {
            self.sheet = None;
            self.preview = if live {
                "Live feed"
            } else if mode == "artwork" {
                "Artwork only"
            } else {
                "Off"
            };
        } else {
            self.preview = "Artwork (waiting for a scene)";
        }
        // Only the isolated screenshot launcher opts in. A paused seek can
        // fetch past frames without competing with live playback for CPU.
        let capturing = self.capture_samples.is_some()
            && allowed
            && play.status == "paused"
            && self
                .time_floor
                .is_some_and(|target| (position - target).abs() < 0.5)
            && active.is_some_and(|track| !track.seeking());
        if !capturing
            && (!monotonic || !play.sample || dimmed || preview::excluded(segments, position))
        {
            if let Some((token, _)) = &self.scene_job {
                token.cancel();
            }
        }
        if self
            .scene_job
            .as_ref()
            .is_some_and(|(_, job)| job.is_finished())
        {
            let (token, job) = self.scene_job.take().expect("job is finished");
            if let Ok((scene, sheet)) = job.await {
                if !token.is_cancelled() {
                    if let Some(pending) = &mut self.capture_samples {
                        pending.next();
                    }
                    self.sheet = sheet;
                    if let Some(scene) =
                        scene.filter(|s| s.time <= position && !preview::excluded(segments, s.time))
                    {
                        self.scenes.insert(scene);
                    }
                }
            }
        }
        let Some(active) = active.filter(|_| allowed) else {
            self.last_position = None;
            return;
        };
        if let Some(pending) = &mut self.capture_samples {
            if !capturing || !self.scenes.ready() || self.scene_job.is_some() {
                return;
            }
            while !pending.is_empty() {
                let stamp = ((FIRST_SAMPLE + pending.start * SAMPLE_INTERVAL) as f64).min(position);
                if !self.scenes.covered(stamp) && !preview::excluded(segments, stamp) {
                    self.start_sample(active, segments, stamp, 0., false);
                    break;
                }
                pending.next();
            }
            return;
        }
        if !monotonic {
            self.last_position = None;
            return;
        }
        if let Some(last) = self.last_position.replace(position) {
            let delta = position - last;
            if (0.0..=1.5).contains(&delta) {
                self.played_until_sample -= delta;
            }
        }
        if self.played_until_sample > 0.0 || !self.scenes.ready() {
            return;
        }
        // A busy or briefly under-buffered start shouldn't suppress the
        // first scene for an entire minute. Never queue catch-up work.
        if !play.sample
            || dimmed
            || self.scene_job.is_some()
            || preview::excluded(segments, position)
            || !cpu_room()
        {
            self.played_until_sample = 5.0;
            return;
        }
        self.played_until_sample = SAMPLE_INTERVAL as f64;
        if self.scenes.covered(position)
            || (active.load["preview_url"].is_null()
                && active.load["storyboards"]
                    .as_array()
                    .is_none_or(Vec::is_empty))
        {
            return;
        }
        let time_floor = self
            .time_floor
            .unwrap_or_else(|| super::seconds(&active.load["start"]));
        self.start_sample(
            active,
            segments,
            position,
            time_floor,
            mode == "clips" && !reduced(settings),
        );
    }

    fn start_sample(
        &mut self,
        active: &Active,
        segments: &Value,
        position: f64,
        time_floor: f64,
        clips: bool,
    ) {
        let cancel = CancellationToken::new();
        let work = preview::Job {
            client: self.client.as_ref().cloned(),
            runtime: self.runtime.clone(),
            exe: self.exe.clone(),
            storyboards: active.load["storyboards"].clone(),
            video: active.load["preview_url"].as_str().map(str::to_owned),
            headers: active.load["preview_headers"].clone(),
            segments: segments.clone(),
            position,
            clips,
            sheet: self.sheet.clone(),
            time_floor,
        };
        self.scene_job = Some((cancel.clone(), tokio::spawn(preview::sample(work, cancel))));
    }

    pub(super) fn has_prepared_title(&self) -> bool {
        self.start_title.prepared.is_some()
    }

    pub async fn clear_overlays(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        self.stop_photo_updates(mpv).await?;
        self.start_title.visible = None;
        self.start_title.prepared = None;
        self.photo_hud = None;
        self.still_hud = None;
        self.playback_body = None;
        self.playback_transport = None;
        self.audio_sample = None;
        self.video_hud = None;
        self.channel_preview = None;
        self.picker = None;
        for id in 0..self.ass.len() {
            self.set_ass(id, Ass::default(), mpv).await?;
        }
        self.progress = None;
        self.marks.shown = None;
        for id in 0..self.images.len() {
            self.set_image(id, None, mpv).await?;
        }
        Ok(())
    }

    async fn set_ass(&mut self, id: usize, mut data: Ass, mpv: &mut Mpv) -> io::Result<()> {
        let empty = data.0.is_empty();
        if empty {
            data.1 = Canvas::default();
        }
        if self.failed_ass[id] || self.ass[id] != data {
            // Keep the main libass renderer warm between remote interactions.
            // Removing the track destroys its font cache on the playback path.
            let hide = empty
                && id == BODY_LAYER
                && matches!(mpv.output, super::Output::Drm { yu12: true, .. });
            let (canvas, update) = if hide {
                (self.ass[id].1, AssUpdate::Hide)
            } else {
                (data.1, AssUpdate::Show)
            };
            let result = send_ass(id, &data.0, canvas, update, mpv).await;
            self.failed_ass[id] = result.is_err();
            result?;
            self.ass[id] = data;
        }
        Ok(())
    }

    // Prefix-based renderers update the buffer in place. If IPC fails its
    // contents no longer identify what is on screen, even during a mode switch.
    async fn submit_ass_buffer(&mut self, id: usize, mpv: &mut Mpv) -> io::Result<()> {
        let Ass(data, canvas) = &self.ass[id];
        let result = send_ass(id, data, *canvas, AssUpdate::Show, mpv).await;
        self.failed_ass[id] = result.is_err();
        result
    }

    async fn set_channel_preview(
        &mut self,
        preview: ChannelPreview<'_>,
        area: Rect,
        canvas: Canvas,
        theme: Theme,
        now_ms: u64,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let lang = self.lang;
        let step = preview.step_at(now_ms);
        let ass = &mut self.ass[CHANNEL_LAYER];
        let same_layout = self.channel_preview.as_ref().filter(|shown| {
            shown.title == preview.title
                && shown.position == preview.position
                && shown.area == area
                && shown.theme == theme
                && ass.1 == canvas
        });
        let p = theme.palette();
        if let Some(shown) = same_layout.as_ref() {
            // On non-video screens mpv flips the entire primary buffer on
            // every animation tick. Let DRM copy one stable frame, then catch
            // up to the absolute deadline. Selection and cancellation never wait.
            if shown.step == step
                || (area != CHANNEL_VIDEO && self.reading_display.load(Ordering::Relaxed))
            {
                return Ok(());
            }
            ass.0.truncate(shown.static_len);
        } else {
            ass.0.clear();
            ass.1 = canvas;
            preview.draw(ass, area, p, lang);
        }
        let static_len = ass.0.len();
        channel_countdown(ass, area, step, p, lang);

        // Submit only this small overlay as the countdown changes. In
        // particular the YU12 video HUD's static layout and cache stay intact.
        let same_layout = same_layout.is_some();
        if let Err(error) = self.submit_ass_buffer(CHANNEL_LAYER, mpv).await {
            self.channel_preview = None;
            return Err(error);
        }
        if same_layout {
            self.channel_preview.as_mut().unwrap().step = step;
        } else {
            self.channel_preview = Some(CachedChannelPreview {
                title: preview.title.into(),
                position: preview.position,
                area,
                theme,
                static_len,
                step,
            });
        }
        Ok(())
    }

    async fn set_playlist_picker(
        &mut self,
        picker: PlaylistPicker<&str>,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        if !self.failed_ass[PLAYLIST_LAYER]
            && matches!(&self.picker, Some(Picker::Playlists(shown))
                if shown.map_text(String::as_str) == picker)
        {
            return Ok(());
        }
        self.set_ass(PLAYLIST_LAYER, picker.draw(self.lang), mpv)
            .await?;
        self.picker = Some(Picker::Playlists(picker.map_text(|name| (*name).into())));
        Ok(())
    }

    async fn set_video_hud(
        &mut self,
        hud: VideoHud<&str>,
        streams: StreamInfo,
        time: Option<PlaybackTime>,
        progress: Option<Progress>,
        marks_changed: bool,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let marks = progress.and_then(|progress| self.marks.view(progress, hud.canvas));
        let sample = VideoSample {
            time,
            progress,
            marks,
        };
        let same_layout = self
            .video_hud
            .as_ref()
            .filter(|shown| shown.hud.borrowed() == hud && shown.streams == streams);
        if same_layout.is_some_and(|shown| shown.sample == sample)
            && !(marks_changed && marks.is_some())
        {
            return Ok(());
        }

        // Reuse the static ASS prefix; direct video submits panel, clock
        // and rail together instead of issuing separate overlays per tick.
        let ass = &mut self.ass[BODY_LAYER];
        let static_len = if let Some(shown) = same_layout {
            ass.0.truncate(shown.static_len);
            None
        } else {
            ass.0.clear();
            ass.1 = hud.canvas;
            hud.draw(ass, &streams, self.lang);
            Some(ass.0.len())
        };
        sample.append(
            ass,
            Overlay {
                p: hud.theme.palette(),
                alpha: hud.alpha,
                video: true,
                lang: self.lang,
            },
            &self.marks.spans,
        );

        if let Err(error) = self.submit_ass_buffer(BODY_LAYER, mpv).await {
            self.video_hud = None;
            return Err(error);
        }
        if let Some(static_len) = static_len {
            self.video_hud = Some(CachedVideoHud {
                hud: hud.into_owned(),
                streams,
                static_len,
                sample,
            });
        } else if let Some(shown) = &mut self.video_hud {
            shown.sample = sample;
        }
        Ok(())
    }

    async fn set_timeline(
        &mut self,
        timeline: Option<Timeline>,
        position: f64,
        segments: &Value,
        canvas: Canvas,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        self.audio_sample = None;
        let progress = timeline.map(|timeline| timeline.progress(position, canvas));
        let shown = &self.ass[PROGRESS_LAYER];
        if self.failed_ass[PROGRESS_LAYER]
            || self.progress != progress
            || (progress.is_some() && shown.1 != canvas)
            || (progress.is_none() && !shown.0.is_empty())
        {
            let data = progress.map_or_else(Ass::default, |progress| progress.draw(canvas));
            self.set_ass(PROGRESS_LAYER, data, mpv).await?;
            self.progress = progress;
        }

        let marks = timeline.zip(progress).and_then(|(timeline, progress)| {
            self.marks.update_layout(timeline, segments, canvas.0);
            self.marks.view(progress, canvas)
        });
        self.set_marks(marks, mpv).await
    }

    async fn set_marks(&mut self, marks: Option<MarkView>, mpv: &mut Mpv) -> io::Result<()> {
        if self.failed_ass[MARKS_LAYER]
            || self.marks.shown != marks
            || (marks.is_none() && !self.ass[MARKS_LAYER].0.is_empty())
        {
            let data = marks.map_or_else(Ass::default, |view| view.draw(&self.marks.spans));
            self.set_ass(MARKS_LAYER, data, mpv).await?;
            self.marks.shown = marks;
        }
        Ok(())
    }

    async fn set_image(
        &mut self,
        id: usize,
        image: Option<Bitmap>,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        if self.images[id] != image {
            if let Some(image) = &image {
                image.submit(id, image.offset, mpv).await?;
            } else {
                mpv.send(json!(["overlay-remove", id])).await?;
            }
            self.images[id] = image;
        }
        Ok(())
    }

    fn shade_change(&mut self, id: usize, shade: Option<(usize, Rect)>) -> Option<Option<Bitmap>> {
        let desired = if let Some((level, pixels)) = shade {
            let _ = self.ensure_shade(level);
            self.shades[level]
                .as_deref()
                .map(|path| (path, (1, 1), pixels))
        } else {
            None
        };
        Bitmap::change(self.images[id].as_ref(), desired)
    }

    fn ensure_shade(&mut self, level: usize) -> Option<()> {
        if self.shades[level].is_none() {
            let mut file = tempfile::Builder::new()
                .prefix("shade-")
                .tempfile_in(&self.runtime)
                .ok()?;
            file.write_all(&[0, 0, 0, [180, 118, 58, 160][level]])
                .ok()?;
            self.shades[level] = Some(file.into_temp_path());
        }
        Some(())
    }

    async fn presentation(
        &mut self,
        view: &View<'_>,
        active: Option<&Active>,
        play: &Playback,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        if !self.presenting {
            self.reset_sampling();
            if let Some(job) = self.art_job.take() {
                job.abort();
                self.art_url.clear();
            }
            // Normal scene sampling, artwork, timeline and transport must never
            // compete with a presentation even when its music is still playing.
            self.clear_overlays(mpv).await?;
            self.presenting = true;
        }
        let state = view.state;
        let show = &state["presentation"];
        let now = Instant::now();
        if show["standby"] == true {
            self.photo_motion = None;
            self.photos.set_pan_held(now, true);
            if self.native_photo.viewport.is_some()
                || !self.ass[BODY_LAYER].0.is_empty()
                || self.failed_ass.iter().any(|&failed| failed)
                || self.images.iter().any(Option::is_some)
            {
                self.clear_overlays(mpv).await?;
            }
            return Ok(());
        }
        let tv = view.tv;
        let canvas = view.canvas;
        let theme = view.theme;
        let dims = view.dims;
        let channel_preview = matches!(view.drawer, Drawer::Channel(_));
        let focus = text(tv, "control");
        let controls = tv["interacting"] == true;
        let pairing = controls && focus == "pairing" && !channel_preview;
        let native = show["video"] == true && matches!(play.video, Video::Ready);
        let gpu = play.gpu;
        let reduced = reduced(view.settings);
        let requested = self
            .photos
            .layout()
            .unwrap_or_else(|| Layout::parse(text(show, "layout")));
        let area = photo_area(requested, dims, canvas);
        let Rect(_, _, w, h) = if requested == Layout::Pan {
            // A DRM raster can be stretched at scanout. Crop in the physical
            // display aspect, then let the VO map it to the full raster.
            area.fit((canvas.0, canvas.1))
        } else {
            area
        };
        let size = (w.max(1), h.max(1));
        let light = theme == Theme::Light;
        let drm_pan = requested == Layout::Pan
            && !self.native_photo.unavailable
            && !gpu
            && matches!(mpv.output, super::Output::Drm { yu12: true, .. });
        let target = if drm_pan {
            photos::Target::drm_pan(size, light)
        } else {
            photos::Target::new(size, requested, light, gpu)
        };
        let shade = self
            .photos
            .update(
                target,
                &self.runtime,
                now,
                (gpu || requested == Layout::Pan) && !controls && !native && !reduced,
                cpu_room,
            )
            .await;

        let music = active.filter(|a| a.audio_only()).map(|a| &a.load["item"]);
        let song = music.map_or("", |item| text(item, "title"));
        let song_key = music.map_or("", |item| text(item, "key"));
        if song_key.is_empty() {
            self.photo_track = None;
        } else if self
            .photo_track
            .as_ref()
            .is_none_or(|(last, _)| last != song_key)
        {
            self.photo_track = Some((song_key.into(), now));
        }
        let toast = self
            .photo_track
            .as_ref()
            .is_some_and(|(_, since)| now.duration_since(*since) < Duration::from_millis(3400))
            && !song.is_empty();

        self.set_caption_position(canvas, controls && native, mpv)
            .await?;
        let surface = self.photos.front.as_ref().filter(|_| !native && !pairing);
        let mode = if channel_preview {
            PhotoMode::ChannelPreview
        } else if pairing {
            PhotoMode::Pairing
        } else if controls {
            PhotoMode::Controls
        } else if native {
            PhotoMode::Bare
        } else if let Some(surface) = surface {
            match surface.layout {
                Layout::Frame => PhotoMode::Frame,
                Layout::Memories => PhotoMode::Memories,
                Layout::Music => PhotoMode::Music,
                Layout::Ambient => PhotoMode::Ambient,
                Layout::Auto | Layout::Pan if toast && shade.is_none() => PhotoMode::Track,
                _ => PhotoMode::Bare,
            }
        } else {
            PhotoMode::Waiting
        };

        // The opaque drawer and toast can cover the native crop without
        // interrupting motion. Keep clipping legacy bitmaps and keep the
        // existing software veil ordering during fades.
        let cutoff = match mode {
            PhotoMode::Controls | PhotoMode::ChannelPreview => Some(PHOTO_DRAWER_Y),
            PhotoMode::Track => Some(PHOTO_TRACK_Y),
            _ => None,
        };
        let native_pan = drm_pan
            && (cutoff.is_none() || self.native_photo.pan_supported == Some(true))
            && shade.is_none()
            && surface.is_some_and(|surface| surface.drm_atlas().is_some());
        let rate = if native_pan {
            PanRate::Drm
        } else if gpu {
            PanRate::Gpu
        } else {
            PanRate::Software
        };
        let motion = self
            .pan_photo(now, show["paused"] == true, reduced, rate, mpv)
            .await?;
        let surface = self.photos.front.as_ref().filter(|_| !native && !pairing);
        let raster = surface.filter(|_| !native_pan).and_then(|surface| {
            let area = photo_area(surface.layout, dims, canvas);
            let area = if surface.layout != requested && surface.layout != Layout::Pan {
                area.fit(surface.size)
            } else {
                area
            };
            photo_rows(area, surface.size, cutoff.map(|y| photo_y(y, dims, canvas)))
                .map(|(pixels, rows)| (surface, pixels, rows))
        });
        let veil_pixels = raster.map(|(_, pixels, _)| pixels);
        let picture = Bitmap::crop_change(
            self.images[0].as_ref(),
            raster.map(|(surface, pixels, rows)| {
                (
                    (&*surface.path, (surface.size.0, rows), pixels),
                    surface.stride,
                    surface.offset,
                )
            }),
        );
        self.photo_motion = motion.filter(|_| native_pan || raster.is_some()).map(|d| {
            let due = now + d;
            let at = self.photo_motion.map_or(due, |(at, _)| due.min(at));
            (at, rate)
        });

        if mode == PhotoMode::Bare {
            self.set_ass(BODY_LAYER, Ass::default(), mpv).await?;
            self.photo_hud = None;
        } else {
            let shown_title = text(show, "title");
            let name = text(show, "name");
            let error = text(show, "error");
            let caption = surface.map_or("", |surface| surface.caption.as_str());
            let ambient = surface.is_some_and(|surface| surface.layout == Layout::Ambient);
            let hud = PhotoHud {
                mode,
                canvas,
                theme,
                native,
                ambient,
                has_image: surface.is_some(),
                music_available: !view.queue.is_empty(),
                focus: match focus {
                    "music" => PhotoControl::Music,
                    "language" => PhotoControl::Language,
                    "power" => PhotoControl::Power,
                    _ => PhotoControl::Photos,
                },
                power: if mode == PhotoMode::Controls {
                    TvPower::read(tv)
                } else {
                    TvPower::Unavailable
                },
                power_error: if mode == PhotoMode::Controls && focus == "power" {
                    text(tv, "power_error")
                } else {
                    ""
                },
                paused: show["paused"] == true,
                playing_music: music.is_some() && play.status != "paused",
                index: show["index"].as_u64().unwrap_or(0) + 1,
                count: show["count"].as_u64().unwrap_or(0),
                minute: if ambient {
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                        / 60
                } else {
                    0
                },
                connection: if pairing {
                    ControllerLink::new(state)
                } else {
                    ControllerLink::default()
                },
                title: if pairing { "" } else { shown_title },
                name,
                caption,
                song,
                artist: music.map_or("", |item| source_channel(item, view.lang)),
                message: if !error.is_empty() {
                    view.lang.message(error)
                } else if self.photos.failed {
                    view.lang.tr("This photo cannot be displayed.")
                } else if show["loading"] == true {
                    view.lang.tr("Loading…")
                } else {
                    ""
                },
            };
            if self.failed_ass[BODY_LAYER]
                || self
                    .photo_hud
                    .as_ref()
                    .is_none_or(|last| last.borrowed() != hud)
            {
                let body = hud.draw(&mut self.qr, view.lang);
                let hud = hud.into_owned();
                self.set_ass(BODY_LAYER, body, mpv).await?;
                self.photo_hud = Some(hud);
            }
        }
        if let Some(picture) = picture {
            self.set_image(0, picture, mpv).await?;
        }
        if !native_pan {
            self.native_photo.clear(mpv).await?;
        }
        if let Some(veil) = self.shade_change(5, shade.zip(veil_pixels)) {
            self.set_image(5, veil, mpv).await?;
        }
        Ok(())
    }

    async fn still_preview(
        &mut self,
        view: &View<'_>,
        volume_level: f64,
        drawer: StillDrawer,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let state = view.state;
        let player = &state["player"];
        let status = text(player, "status");
        let canvas = view.canvas;
        let dims = view.dims;

        self.still
            .update(player["still_at"].as_u64(), dims, &self.runtime)
            .await;
        let stale = self.still.layer.failed || player["still_failed"] == true;
        let surface = self.still.layer.front.as_ref();
        let Rect(badge_x, badge_y, _, badge_height) =
            Rect(28, 26, 0, STILL_BADGE_HEIGHT).pixels(canvas, dims);
        let badge_height = badge_height.max(1);
        if let Some(at) = surface.and_then(|surface| surface.still_at) {
            let label = StillLabel {
                at,
                paused: status == "paused",
                stale,
                lang: view.lang,
            };
            if self
                .still
                .badge
                .as_ref()
                .is_none_or(|badge| badge.label != label || badge.size.1 != badge_height)
            {
                self.still.badge = StillBadge::new(label, badge_height, &self.runtime).ok();
            }
        }
        let badge = surface.and(self.still.badge.as_ref());
        // ASS is below overlay-add: hide the still behind the centered picker.
        // The regular control drawer only needs the bottom rows carved out.
        let picture = Bitmap::change(
            self.images[0].as_ref(),
            surface
                .filter(|_| badge.is_some() && drawer != StillDrawer::Playlists)
                .and_then(|surface| {
                    let area = Rect(0, 0, dims.0, dims.1);
                    let cutoff = drawer.cutoff().map(|y| photo_y(y, dims, canvas));
                    photo_rows(area, surface.size, cutoff)
                        .map(|(pixels, rows)| (&*surface.path, (surface.size.0, rows), pixels))
                }),
        );
        let badge_bitmap = Bitmap::change(
            self.images[STILL_BADGE_LAYER].as_ref(),
            badge.map(|badge| {
                let (w, h) = badge.size;
                (&*badge.path, badge.size, Rect(badge_x, badge_y, w, h))
            }),
        );

        self.video_hud = None;
        self.playback_body = None;
        self.playback_transport = None;
        if drawer == StillDrawer::Hidden && badge.is_some() {
            self.set_ass(BODY_LAYER, Ass::default(), mpv).await?;
            self.still_hud = None;
        } else {
            self.current_index = view.queue_index(&state["current"], self.current_index);
            let unavailable = badge.is_none().then_some(
                if stale || player["live_still"] == "unavailable" || surface.is_some() {
                    view.lang.tr("Still preview unavailable")
                } else {
                    view.lang.tr("Waiting for a still frame…")
                },
            );
            let hud =
                hud::StillHud::new(view, drawer, self.current_index, unavailable, volume_level);
            if self.failed_ass[BODY_LAYER]
                || self
                    .still_hud
                    .as_ref()
                    .is_none_or(|shown| shown.map_text(String::as_str) != hud)
            {
                self.set_ass(BODY_LAYER, hud.draw(view.lang), mpv).await?;
                self.still_hud = Some(hud.map_text(|s| (*s).into()));
            }
        }
        self.set_ass(TRANSPORT_LAYER, Ass::default(), mpv).await?;
        self.set_timeline(None, 0., &Value::Null, canvas, mpv)
            .await?;
        for id in 1..STILL_BADGE_LAYER {
            self.set_image(id, None, mpv).await?;
        }
        if let Some(bitmap) = badge_bitmap {
            self.set_image(STILL_BADGE_LAYER, bitmap, mpv).await?;
        }
        if let Some(picture) = picture {
            self.set_image(0, picture, mpv).await?;
        }
        Ok(())
    }

    pub async fn update(
        &mut self,
        state: &Value,
        queue: &[Value],
        active: Option<&Active>,
        play: Playback,
        display: Display,
        mpv: &mut Mpv,
        streams: impl FnOnce() -> StreamInfo,
    ) -> io::Result<()> {
        if !self.attached {
            self.attached = true;
            self.last_activity = Instant::now();
        }
        let view = View::new(state, queue, display);
        if self.lang != view.lang {
            self.lang = view.lang;
            // Keep the submitted ASS for comparison and retain image/QR caches.
            // Text layouts and prefixes must be rebuilt even when their raw inputs match.
            self.playback_body = None;
            self.playback_transport = None;
            self.audio_sample = None;
            self.video_hud = None;
            self.channel_preview = None;
            self.picker = None;
            self.photo_hud = None;
            self.still_hud = None;
        }
        self.clear_closed_drawers(&view.drawer, mpv).await?;
        if view.presenting {
            self.presentation(&view, active, &play, mpv).await?;
            if let Drawer::Channel(preview) = view.drawer {
                self.set_channel_preview(
                    preview,
                    CHANNEL_PHOTO,
                    view.canvas,
                    view.theme,
                    channel_clock_ms(),
                    mpv,
                )
                .await?;
            }
            return Ok(());
        }
        if self.presenting {
            self.presenting = false;
            self.stop_photo_updates(mpv).await?;
            self.photo_hud = None;
            self.photo_track = None;
            self.reset_sampling();
        }
        if !text(&state["player"], "live_still").is_empty() {
            self.start_title.visible = None;
            self.start_title.prepared = None;
            let drawer = match view.drawer {
                Drawer::Playlists(_) | Drawer::Quality(_) => StillDrawer::Playlists,
                Drawer::Channel(_) => StillDrawer::Channel,
                Drawer::Closed if view.tv["interacting"] == true => StillDrawer::Controls,
                Drawer::Closed => StillDrawer::Hidden,
            };
            self.still_preview(&view, play.volume, drawer, mpv).await?;
            return self.show_drawer(&view, DrawerLayout::Still, mpv).await;
        }
        self.still_hud = None;
        self.playback(&view, active, play, mpv, streams).await
    }

    async fn set_caption_position(
        &mut self,
        canvas: Canvas,
        above_transport: bool,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let y = if above_transport {
            canvas.position(0, VIDEO_CAPTION_Y).1 * 100 / canvas.1
        } else {
            100
        };
        if self.caption_pos != y {
            mpv.set("sub-pos", json!(y)).await?;
            self.caption_pos = y;
        }
        Ok(())
    }

    async fn clear_closed_drawers(&mut self, drawer: &Drawer<'_>, mpv: &mut Mpv) -> io::Result<()> {
        if !drawer.modal()
            && (self.failed_ass[PLAYLIST_LAYER] || !self.ass[PLAYLIST_LAYER].0.is_empty())
        {
            self.set_ass(PLAYLIST_LAYER, Ass::default(), mpv).await?;
            self.picker = None;
        }
        if !matches!(drawer, Drawer::Channel(_))
            && (self.failed_ass[CHANNEL_LAYER] || !self.ass[CHANNEL_LAYER].0.is_empty())
        {
            self.channel_preview = None;
            self.set_ass(CHANNEL_LAYER, Ass::default(), mpv).await?;
        }
        Ok(())
    }

    async fn show_drawer(
        &mut self,
        view: &View<'_>,
        layout: DrawerLayout,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let canvas = view.canvas;
        let theme = view.theme;
        match &view.drawer {
            Drawer::Closed => Ok(()),
            Drawer::Channel(preview) => {
                let area = match layout {
                    DrawerLayout::Video => CHANNEL_VIDEO,
                    DrawerLayout::Audio => CHANNEL_AUDIO,
                    DrawerLayout::Idle => CHANNEL_IDLE,
                    DrawerLayout::Still => CHANNEL_STILL,
                };
                self.set_channel_preview(*preview, area, canvas, theme, channel_clock_ms(), mpv)
                    .await
            }
            Drawer::Playlists(window) => {
                let picker = window.view(canvas, theme, !view.queue.is_empty());
                self.set_playlist_picker(picker, mpv).await
            }
            Drawer::Quality(picker) => {
                if self.failed_ass[PLAYLIST_LAYER]
                    || !matches!(&self.picker, Some(Picker::Quality(shown)) if shown == picker)
                {
                    self.set_ass(PLAYLIST_LAYER, picker.draw(self.lang), mpv)
                        .await?;
                    self.picker = Some(Picker::Quality(*picker));
                }
                Ok(())
            }
        }
    }
}

fn audio_display_position(
    position: f64,
    duration: f64,
    settled: bool,
    previous: Option<f64>,
    seek: Option<f64>,
) -> f64 {
    if !settled || duration < 1.0 || position >= duration {
        return position;
    }
    let second = position.floor();
    // Keep an exact seek or paused position until the next clock step, so
    // resuming playback cannot move the displayed rail backwards.
    previous
        .into_iter()
        .chain(seek)
        .filter(|anchor| (second..=position).contains(anchor))
        .fold(second, f64::max)
}

impl Drop for Tv {
    fn drop(&mut self) {
        if let Some(job) = self.art_job.take() {
            job.abort();
        }
        if let Some((cancel, _)) = &self.scene_job {
            cancel.cancel();
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn photo_y(y: u32, dims: (u32, u32), canvas: Canvas) -> u32 {
    canvas.position(0, y).1 * dims.1 / canvas.1
}

fn photo_area(layout: Layout, dims: (u32, u32), canvas: Canvas) -> Rect {
    match layout {
        Layout::Ambient => Rect(
            0,
            0,
            canvas.position(PHOTO_AMBIENT_X, 0).0 * dims.0 / canvas.0,
            dims.1,
        ),
        Layout::Frame | Layout::Memories | Layout::Music => {
            Rect(0, 0, dims.0, photo_y(PHOTO_META_Y, dims, canvas))
        }
        _ => Rect(0, 0, dims.0, dims.1),
    }
}

fn photo_rows(area: Rect, size: (u32, u32), cutoff: Option<u32>) -> Option<(Rect, u32)> {
    let Rect(x, y, w, h) = area;
    let visible = cutoff.map_or(h, |bottom| bottom.saturating_sub(y).min(h));
    (w > 0 && visible > 0).then(|| {
        let rows = (u64::from(visible) * u64::from(size.1) / u64::from(h)).max(1) as u32;
        (Rect(x, y, w, visible), rows)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PhotoMode {
    Bare,
    Waiting,
    Controls,
    ChannelPreview,
    Pairing,
    Frame,
    Memories,
    Music,
    Track,
    Ambient,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PhotoControl {
    Photos,
    Music,
    Language,
    Power,
}

#[derive(PartialEq, Eq)]
struct PhotoHud<S> {
    mode: PhotoMode,
    canvas: Canvas,
    theme: Theme,
    native: bool,
    has_image: bool,
    ambient: bool,
    music_available: bool,
    focus: PhotoControl,
    power: TvPower,
    power_error: S,
    paused: bool,
    playing_music: bool,
    index: u64,
    count: u64,
    minute: u64,
    connection: ControllerLink<S>,
    title: S,
    name: S,
    caption: S,
    song: S,
    artist: S,
    message: S,
}

impl<S> PhotoHud<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> PhotoHud<T> {
        PhotoHud {
            mode: self.mode,
            canvas: self.canvas,
            theme: self.theme,
            native: self.native,
            has_image: self.has_image,
            ambient: self.ambient,
            music_available: self.music_available,
            focus: self.focus,
            power: self.power,
            power_error: f(&self.power_error),
            paused: self.paused,
            playing_music: self.playing_music,
            index: self.index,
            count: self.count,
            minute: self.minute,
            connection: self.connection.map_text(&f),
            title: f(&self.title),
            name: f(&self.name),
            caption: f(&self.caption),
            song: f(&self.song),
            artist: f(&self.artist),
            message: f(&self.message),
        }
    }
}

impl PhotoHud<String> {
    fn borrowed(&self) -> PhotoHud<&str> {
        self.map_text(String::as_str)
    }
}

impl PhotoHud<&str> {
    fn into_owned(self) -> PhotoHud<String> {
        self.map_text(|s| (*s).into())
    }

    fn draw(&self, qr: &mut ConnectionQr, lang: Language) -> Ass {
        let mut ass = Ass::new(self.canvas);
        let p = self.theme.palette();
        let title = if self.title.is_empty() {
            self.name
        } else {
            self.title
        };
        match self.mode {
            PhotoMode::Bare => {}
            PhotoMode::Pairing => pairing(&mut ass, &self.connection, qr, p, lang),
            PhotoMode::Waiting => self.waiting(&mut ass, title, p, lang),
            PhotoMode::Controls | PhotoMode::ChannelPreview => {
                if self.ambient {
                    self.ambient(&mut ass, p, lang);
                } else if !self.has_image && !self.native {
                    self.waiting(&mut ass, title, p, lang);
                }
                self.drawer(&mut ass, title, p, lang);
            }
            PhotoMode::Ambient => self.ambient(&mut ass, p, lang),
            PhotoMode::Frame | PhotoMode::Memories => {
                photo_footer(&mut ass, PHOTO_META_Y, p.background, 0);
                let label = if self.mode == PhotoMode::Memories {
                    lang.tr("LINEUP  /  MEMORIES")
                } else {
                    lang.tr("LINEUP  /  GALLERY")
                };
                ass.text(Rect(MARGIN, 627, CONTENT, 24), 17, label, p.accent, 0);
                ass.fit_text(Rect(MARGIN, 651, CONTENT - 350, 42), 30, title, p.text, 0);
                if self.caption != title {
                    ass.right(
                        Rect(WIDTH - MARGIN - 330, 656, 330, 34),
                        22,
                        self.caption,
                        p.muted,
                        0,
                    );
                }
            }
            PhotoMode::Music | PhotoMode::Track => {
                let y = if self.mode == PhotoMode::Track {
                    PHOTO_TRACK_Y
                } else {
                    PHOTO_META_Y
                };
                photo_footer(&mut ass, y, p.background, 0);
                Mode::Audio
                    .icon()
                    .draw(&mut ass, MARGIN + 19, y + 40, p.accent, 0);
                let x = MARGIN + 58;
                let song = if self.song.is_empty() {
                    lang.tr("No music playing")
                } else {
                    self.song
                };
                ass.text(
                    Rect(x, y + 10, 560, 24),
                    17,
                    lang.tr("NOW LISTENING"),
                    p.accent,
                    0,
                );
                ass.fit_text(Rect(x, y + 34, 660, 43), 29, song, p.text, 0);
                ass.right(
                    Rect(WIDTH - MARGIN - 415, y + 37, 415, 34),
                    21,
                    self.artist,
                    p.muted,
                    0,
                );
            }
        }
        ass
    }

    fn ambient(&self, ass: &mut Ass, p: &Palette, lang: Language) {
        let (x, _) = self.canvas.position(PHOTO_AMBIENT_X, 0);
        ass.rect_at(
            Rect(x, 0, self.canvas.0 - x, self.canvas.1),
            p.background,
            0,
        );
        let x = PHOTO_AMBIENT_X + 25;
        let w = WIDTH - MARGIN - x;
        ass.fit_text(
            Rect(x, 210, w, 26),
            20,
            lang.tr("LINEUP  /  AMBIENT"),
            p.accent,
            0,
        );
        if let Some((time, date)) = ambient_clock(self.minute, lang) {
            ass.fit_text(Rect(x - 5, 245, w + 5, 105), 86, &time, p.text, 0);
            ass.fit_text(Rect(x, 362, w, 34), 25, &date, p.muted, 0);
        }
        ass.rect(Rect(x, 426, 36, 2), p.outline, 0);
        ass.fit_text(Rect(x, 452, w, 33), 24, self.name, p.text, 0);
    }

    fn waiting(&self, ass: &mut Ass, title: &str, p: &Palette, lang: Language) {
        ass.background(p.background);
        ass.rounded(Rect(WIDTH / 2 - 31, 222, 62, 62), 16, p.accent_well, 0);
        ass.path(
            WIDTH / 2 - 17,
            253 - 14,
            p.accent,
            0,
            "m 0 0 l 34 0 34 28 0 28 m 3 3 l 3 25 31 25 31 3 m 5 22 l 14 12 21 18 26 12 29 22",
        );
        ass.aligned_text(
            Rect(MARGIN, 313, CONTENT, 48),
            36,
            &fit(title, CONTENT, 36),
            p.text,
            0,
            Align::Center,
        );
        let message = if self.message.is_empty() {
            lang.tr("Preparing photo presentation…")
        } else {
            self.message
        };
        ass.aligned_text(
            Rect(MARGIN, 379, CONTENT, 40),
            23,
            &fit(message, CONTENT, 23),
            p.muted,
            0,
            Align::Center,
        );
    }

    fn drawer(&self, ass: &mut Ass, title: &str, p: &Palette, lang: Language) {
        photo_footer(
            ass,
            PHOTO_DRAWER_Y,
            p.background,
            if self.native { 20 } else { 0 },
        );
        ass.text(
            Rect(MARGIN, 572, 520, 25),
            17,
            lang.tr("LINEUP  /  PHOTO PRESENTATION"),
            p.accent,
            0,
        );
        let count = format!("{} / {}", self.index, self.count);
        let info = if self.message.is_empty() {
            self.name
        } else {
            self.message
        };
        let overlay = Overlay {
            p,
            alpha: 0,
            video: false,
            lang,
        };
        if self.mode == PhotoMode::ChannelPreview {
            ass.fit_text(Rect(MARGIN, 598, 545, 45), 32, title, p.text, 0);
            ass.text(Rect(MARGIN, 645, 105, 29), 20, &count, p.muted, 0);
            ass.fit_text(Rect(MARGIN + 115, 645, 429, 29), 20, info, p.muted, 0);
            return;
        }

        let power_available = self.power.available();
        let playing = !self.paused;
        let buttons = [
            Some((
                PhotoControl::Photos,
                lang.tr("Photos"),
                if playing {
                    lang.tr("Pause")
                } else {
                    lang.tr("Resume")
                },
                Control::Toggle.icon(playing, Mode::Audio),
            )),
            self.music_available.then(|| {
                (
                    PhotoControl::Music,
                    lang.tr("Music"),
                    if self.playing_music {
                        lang.tr("Pause")
                    } else {
                        lang.tr("Play")
                    },
                    Control::Toggle.icon(self.playing_music, Mode::Audio),
                )
            }),
            Some((
                PhotoControl::Language,
                lang.tr("Language"),
                lang.name(),
                Control::Language.icon(false, Mode::Audio),
            )),
            power_available.then(|| {
                (
                    PhotoControl::Power,
                    lang.tr("TV power"),
                    self.power.label(true, lang),
                    Control::Power.icon(false, Mode::Audio),
                )
            }),
        ];
        let action = if self.power_error.is_empty() {
            buttons
                .iter()
                .flatten()
                .find_map(|&(button, _, action, _)| (button == self.focus).then_some(action))
        } else {
            Some(lang.message(self.power_error))
        };
        panel_heading(ass, 584, title, action, overlay);
        ass.text(Rect(MARGIN, 641, 105, 29), 20, &count, p.muted, 0);
        ass.fit_text(Rect(MARGIN + 115, 641, 429, 29), 20, info, p.muted, 0);
        let count = 2 + u32::from(self.music_available) + u32::from(power_available);
        let w = 596 / count;
        for (i, (button, label, _, icon)) in buttons.into_iter().flatten().enumerate() {
            let x = 630 + i as u32 * w;
            let d = CONTROL_DIAMETER;
            control_disk(
                ass,
                Rect(x + (w - d) / 2, 633, d, d),
                icon,
                button == PhotoControl::Photos,
                button == self.focus,
                overlay,
            );
            ass.aligned_text(
                Rect(x + 4, 696, w - 8, 24),
                17,
                &fit(label, w - 8, 17),
                p.muted,
                0,
                Align::Center,
            );
        }
        let hint = lang.tr("← / →  Focus     ↑ / ↓  Change photo     Back  Hide");
        ass.fit_text(
            Rect(MARGIN, 670, 555, 25),
            text_size(hint, 555, 18).max(15),
            hint,
            p.muted,
            0,
        );
        ass.fit_text(
            Rect(MARGIN, 696, 555, 22),
            17,
            lang.tr("Menu  Connection"),
            p.muted,
            0,
        );
    }
}

fn photo_footer(ass: &mut Ass, y: u32, color: Color, alpha: u8) {
    let (_, top) = ass.1.position(0, y);
    ass.rect_at(Rect(0, top, ass.1.0, ass.1.1 - top), color, alpha);
}

const MONTHS: [&str; 12] = [
    mark("Jan"),
    mark("Feb"),
    mark("Mar"),
    mark("Apr"),
    mark("May"),
    mark("Jun"),
    mark("Jul"),
    mark("Aug"),
    mark("Sep"),
    mark("Oct"),
    mark("Nov"),
    mark("Dec"),
];

fn ambient_clock(minute: u64, lang: Language) -> Option<(String, String)> {
    const DAYS: [&str; 7] = [
        mark("Sunday"),
        mark("Monday"),
        mark("Tuesday"),
        mark("Wednesday"),
        mark("Thursday"),
        mark("Friday"),
        mark("Saturday"),
    ];
    let time = local_time(minute.checked_mul(60)?)?;
    let day = lang.tr(DAYS[time.tm_wday as usize]);
    let month = lang.tr(MONTHS[time.tm_mon as usize]);
    Some((
        format!("{:02}:{:02}", time.tm_hour, time.tm_min),
        lang.fmt(
            "{weekday} · {day} {month}",
            &[
                ("weekday", day),
                ("day", &time.tm_mday.to_string()),
                ("month", month),
            ],
        ),
    ))
}

fn local_time(seconds: u64) -> Option<libc::tm> {
    let seconds = seconds.try_into().ok()?;
    let mut time = std::mem::MaybeUninit::uninit();
    // localtime_r writes the supplied tm only on success and is thread-safe.
    unsafe {
        libc::localtime_r(&seconds, time.as_mut_ptr())
            .as_ref()
            .copied()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StillDrawer {
    Hidden,
    Controls,
    Channel,
    Playlists,
}

impl StillDrawer {
    fn cutoff(self) -> Option<u32> {
        match self {
            Self::Hidden | Self::Playlists => None,
            Self::Controls | Self::Channel => Some(STILL_DRAWER_Y),
        }
    }
}

#[derive(Default)]
struct Still {
    layer: photos::Layer,
    staged: Option<photos::Frame>,
    requested_at: Option<u64>,
    badge: Option<StillBadge>,
}

impl Still {
    fn clear(&mut self) {
        self.staged = None;
        if self.requested_at.take().is_some() {
            self.badge = None;
            self.layer.set(None);
        }
    }

    async fn update(&mut self, at: Option<u64>, dims: (u32, u32), runtime: &Path) {
        // The player receives the frame before the view announcing its capture
        // time. Bind the new time to this decode, never to the old front.
        if at.is_some()
            && self.requested_at != at
            && let Some(frame) = self.staged.take()
        {
            self.layer.set(Some(frame));
            self.requested_at = at;
        }
        if let Some(at) = self.requested_at {
            self.layer
                .update(
                    photos::Target::still(dims, at),
                    runtime,
                    Instant::now(),
                    false,
                    || false,
                )
                .await;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StillLabel {
    at: u64,
    paused: bool,
    stale: bool,
    lang: Language,
}

struct StillBadge {
    label: StillLabel,
    path: tempfile::TempPath,
    size: (u32, u32),
}

impl StillBadge {
    fn new(label: StillLabel, height: u32, runtime: &Path) -> io::Result<Self> {
        static FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
            FontRef::try_from_slice(include_bytes!("fonts/DejaVuSans.ttf"))
                .expect("bundled DejaVu Sans is a valid font")
        });
        const SCRIM: [u8; 4] = [21, 17, 15, 235];
        let warning = label.lang.tr("NOT LIVE");
        let mut text = String::from(warning);
        text.push_str("  ");
        if let Some(time) = local_time(label.at / 1000) {
            let _ = write!(
                text,
                "{:02}:{:02}:{:02}",
                time.tm_hour, time.tm_min, time.tm_sec
            );
        }
        let time_end = text.len();
        if label.paused {
            text.push_str("  ");
            text.push_str(label.lang.tr("PAUSED"));
        }
        let stale_start = text.len();
        if label.stale {
            text.push_str("  ");
            text.push_str(label.lang.tr("STALE"));
        }

        // Rasterize directly at mpv's display size; scaling a smaller bitmap
        // would soften the letterforms on 1080p and 4K displays.
        let scale = height as f32 / STILL_BADGE_HEIGHT as f32;
        let font = FONT.as_scaled(33.0 * scale);
        let pad = 12.0 * scale;
        let baseline = height as f32 * 0.75;
        let glyphs = || {
            text.char_indices()
                .scan((pad, None), |(x, previous), (i, c)| {
                    let id = font.glyph_id(c);
                    if let Some(previous) = previous.replace(id) {
                        *x += font.kern(previous, id);
                    }
                    let glyph = id.with_scale_and_position(font.scale(), point(*x, baseline));
                    *x += font.h_advance(id);
                    Some((i, glyph))
                })
        };
        let (_, last) = glyphs().last().expect("badge text is nonempty");
        let width = (last.position.x + font.h_advance(last.id) + pad).ceil() as usize;
        let mut file = tempfile::Builder::new()
            .prefix("still-badge-")
            .tempfile_in(runtime)?;
        let mut bgra = vec![[0; 4]; width * height as usize];

        // A premultiplied dark scrim keeps the label legible on bright scenes.
        let radius = 7.0 * scale;
        for (y, row) in bgra.chunks_exact_mut(width).enumerate() {
            let dy = radius - y.min(height as usize - 1 - y) as f32 - 0.5;
            let inset = if dy > 0.0 {
                radius - (radius * radius - dy * dy).sqrt()
            } else {
                0.0
            };
            let full = inset.ceil() as usize;
            row[full..width - full].fill(SCRIM);
            if full > 0 {
                let edge =
                    SCRIM.map(|value| (f32::from(value) * (full as f32 - inset)).round() as u8);
                row[full - 1] = edge;
                row[width - full] = edge;
            }
        }

        for (i, glyph) in glyphs() {
            let Some(outlined) = font.outline_glyph(glyph) else {
                continue;
            };
            let ink: [u8; 4] = if i < warning.len() || (label.stale && i >= stale_start) {
                [140, 207, 255, 255]
            } else if i >= time_end {
                [224, 210, 192, 255]
            } else {
                [255, 250, 244, 255]
            };
            let bounds = outlined.px_bounds();
            let (left, top) = (bounds.min.x as i32, bounds.min.y as i32);
            outlined.draw(|x, y, coverage| {
                let x = (left + x as i32) as usize;
                let y = (top + y as i32) as usize;
                if coverage <= 0.0 || x >= width || y >= height as usize {
                    return;
                }
                let pixel = &mut bgra[y * width + x];
                if coverage >= 1.0 {
                    *pixel = ink;
                } else {
                    // Source-over an opaque ink color masked by glyph coverage.
                    for (dst, src) in pixel.iter_mut().zip(ink) {
                        let blended =
                            f32::from(*dst) * (1.0 - coverage) + f32::from(src) * coverage;
                        *dst = blended.round() as u8;
                    }
                }
            });
        }
        file.write_all(bgra.as_flattened())?;
        Ok(Self {
            label,
            path: file.into_temp_path(),
            size: (width as u32, height),
        })
    }
}

fn reduced(settings: &Value) -> bool {
    settings["reduced_motion"] == true
}

fn cpu_room() -> bool {
    let load = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_ascii_whitespace().next()?.parse::<f64>().ok());
    // /proc/loadavg includes other services, even when systemd limits
    // LineUp itself to a fraction of the board's cores.
    let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    online < 1 || load.is_none_or(|load| load < online as f64 * 0.85)
}

enum AssUpdate {
    Show,
    Hide,
    Prepare,
}

async fn send_ass(
    id: usize,
    data: &str,
    canvas: Canvas,
    update: AssUpdate,
    mpv: &mut Mpv,
) -> io::Result<()> {
    let hide = matches!(update, AssUpdate::Hide);
    let format = if data.is_empty() && !hide {
        "none"
    } else {
        "ass-events"
    };
    let mut command = json!({
        "name":"osd-overlay", "id":id, "format":format, "data":data,
        "res_x":canvas.0, "res_y":canvas.1, "z":id, "hidden":hide
    });
    if matches!(update, AssUpdate::Prepare) {
        command["compute_bounds"] = true.into();
    }
    mpv.send(command).await?;
    Ok(())
}

#[derive(Default, PartialEq, Eq)]
struct Ass(String, Canvas);

#[cfg(test)]
thread_local! {
    static ASS_EVENTS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy)]
struct Stroke(u8, Color);

impl Ass {
    fn new(canvas: Canvas) -> Self {
        Self(String::new(), canvas)
    }

    fn text(&mut self, area: Rect, size: u32, value: &str, color: Color, alpha: u8) {
        self.aligned_text(area, size, value, color, alpha, Align::Left);
    }

    fn fit_text(&mut self, area: Rect, size: u32, value: &str, color: Color, alpha: u8) {
        self.text(area, size, &fit(value, area.2, size), color, alpha);
    }

    fn right(&mut self, area: Rect, size: u32, value: &str, color: Color, alpha: u8) {
        self.aligned_text(
            area,
            size,
            &fit(value, area.2, size),
            color,
            alpha,
            Align::Right,
        );
    }

    fn paragraph(
        &mut self,
        Rect(x, y, w, h): Rect,
        size: u32,
        line_height: u32,
        mut value: &str,
        color: Color,
        alpha: u8,
    ) -> u32 {
        let lines = h / line_height;
        for line in 0..lines {
            value = value.trim_start();
            if value.is_empty() {
                return line * line_height;
            }
            let area = Rect(x, y + line * line_height, w, line_height);
            if line + 1 == lines {
                self.fit_text(area, size, value, color, alpha);
                return lines * line_height;
            }
            let (end, _) = prefix(value, w, size);
            if end == value.len() {
                self.text(area, size, value, color, alpha);
                return (line + 1) * line_height;
            }
            let cut = value[..end]
                .rfind(char::is_whitespace)
                .filter(|&i| i > 0)
                .unwrap_or(end);
            self.text(area, size, &value[..cut], color, alpha);
            value = &value[cut..];
        }
        0
    }

    fn aligned_text(
        &mut self,
        area: Rect,
        size: u32,
        value: &str,
        color: Color,
        alpha: u8,
        align: Align,
    ) {
        self.outlined_text(area, size, value, color, alpha, align, None);
    }

    fn outlined_text(
        &mut self,
        Rect(x, y, w, h): Rect,
        size: u32,
        value: &str,
        color: Color,
        alpha: u8,
        align: Align,
        stroke: Option<Stroke>,
    ) {
        if value.is_empty() {
            return;
        }
        let (x, y) = self.1.position(x, y);
        let (anchor, pos) = match align {
            Align::Left => (7, x),
            Align::Center => (8, x + w / 2),
            Align::Right => (9, x + w),
        };
        let _ = write!(
            self.0,
            "{{\\an{anchor}\\pos({pos},{y})\\q2\\clip({x},{y},{},{})\\fs{size}",
            x + w,
            y + h,
        );
        self.style(color, alpha, stroke);
        self.0.push('}');
        for c in value.chars() {
            match c {
                // Use libass's literal brace escape and break a literal backslash
                // with a word joiner, like mpv's own ASS escaping.
                '{' => self.0.push_str(r"\{"),
                '\\' => self.0.push_str("\\\u{2060}"),
                c if c.is_control()
                    || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
                {
                    self.0.push(' ');
                }
                c => self.0.push(c),
            }
        }
        self.0.push('\n');
    }

    fn style(&mut self, [r, g, b]: Color, alpha: u8, stroke: Option<Stroke>) {
        #[cfg(test)]
        ASS_EVENTS_BUILT.with(|built| built.set(built.get() + 1));
        let Stroke(border, [sr, sg, sb]) = stroke.unwrap_or(Stroke(0, [0; 3]));
        let _ = write!(
            self.0,
            "\\bord{border}\\shad0\\1c&H{b:02X}{g:02X}{r:02X}&\\3c&H{sb:02X}{sg:02X}{sr:02X}&\\alpha&H{alpha:02X}&"
        );
    }

    fn drawing(&mut self, x: u32, y: u32, color: Color, alpha: u8, stroke: Option<Stroke>) {
        let (x, y) = self.1.position(x, y);
        self.drawing_at(x, y, color, alpha, stroke);
    }

    fn drawing_at(&mut self, x: u32, y: u32, color: Color, alpha: u8, stroke: Option<Stroke>) {
        let _ = write!(self.0, "{{\\an7\\pos({x},{y})");
        self.style(color, alpha, stroke);
        self.0.push_str("\\p1}");
    }

    fn path(&mut self, x: u32, y: u32, color: Color, alpha: u8, path: &str) {
        self.outlined_path(x, y, color, alpha, None, path);
    }

    fn outlined_path(
        &mut self,
        x: u32,
        y: u32,
        color: Color,
        alpha: u8,
        stroke: Option<Stroke>,
        path: &str,
    ) {
        self.drawing(x, y, color, alpha, stroke);
        self.0.push_str(path);
        self.0.push('\n');
    }

    fn background(&mut self, color: Color) {
        self.rect_at(Rect(0, 0, self.1.0, self.1.1), color, 0);
    }

    fn rect(&mut self, Rect(x, y, w, h): Rect, color: Color, alpha: u8) {
        let (x, y) = self.1.position(x, y);
        self.rect_at(Rect(x, y, w, h), color, alpha);
    }

    fn rect_at(&mut self, Rect(x, y, w, h): Rect, color: Color, alpha: u8) {
        self.drawing_at(x, y, color, alpha, None);
        self.box_path(w, h);
    }

    fn box_path(&mut self, w: u32, h: u32) {
        let _ = writeln!(self.0, "m 0 0 l {w} 0 {w} {h} 0 {h}");
    }

    fn rounded(&mut self, area: Rect, radius: u32, color: Color, alpha: u8) {
        self.rounded_outline(area, radius, color, alpha, None);
    }

    fn rounded_outline(
        &mut self,
        Rect(x, y, w, h): Rect,
        radius: u32,
        color: Color,
        alpha: u8,
        stroke: Option<Stroke>,
    ) {
        self.drawing(x, y, color, alpha, stroke);
        let r = radius.min(w / 2).min(h / 2);
        if r == 0 {
            self.box_path(w, h);
            return;
        }
        // Cubic control points for quarter circles, rounded to drawing pixels.
        let k = r - (r * 9 + 8) / 16;
        let right = w - r;
        let bottom = h - r;
        let right_ctrl = w - k;
        let bottom_ctrl = h - k;
        let _ = writeln!(
            self.0,
            "m {r} 0 l {right} 0 b {right_ctrl} 0 {w} {k} {w} {r} \
             l {w} {bottom} b {w} {bottom_ctrl} {right_ctrl} {h} {right} {h} \
             l {r} {h} b {k} {h} 0 {bottom_ctrl} 0 {bottom} \
             l 0 {r} b 0 {k} {k} 0 {r} 0"
        );
    }
}

// Approximate advance in sixteenths of an em. Budget wide and fallback-font
// glyphs conservatively; the clip is still the hard limit for each text box.
fn glyph_units(c: char) -> u32 {
    match c {
        'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' => 6,
        ' ' | '!' | '|' | '-' => 7,
        'm' | 'w' | 'M' | 'W' | '@' | '%' => 15,
        'A'..='Z' => 12,
        '\u{0300}'..='\u{036f}' | '\u{200d}' | '\u{fe0e}' | '\u{fe0f}' => 0,
        c if c.is_ascii() => 10,
        '\u{00a0}'..='\u{02ff}' => 12,
        'ж' | 'м' | 'ф' | 'ш' | 'щ' | 'ю' => 16,
        'Ж' | 'М' | 'Ф' | 'Ш' | 'Щ' | 'Ю' => 17,
        '\u{0400}'..='\u{04ff}' => 12,
        _ => 17,
    }
}

fn text_size(label: &str, width: u32, preferred: u32) -> u32 {
    let units = label.chars().map(glyph_units).sum::<u32>().max(1);
    (width * 16 / units).clamp(1, preferred)
}

fn prefix(text: &str, width: u32, size: u32) -> (usize, usize) {
    let budget = width * 16 / size;
    let mut used = 0;
    let mut ellipsis = 0;
    for (i, c) in text.char_indices() {
        used += glyph_units(c);
        if used > budget {
            return (i, ellipsis);
        }
        if used + 17 <= budget {
            ellipsis = i + c.len_utf8();
        }
    }
    (text.len(), ellipsis)
}

fn fit(text: &str, width: u32, size: u32) -> std::borrow::Cow<'_, str> {
    let (end, ellipsis) = prefix(text, width, size);
    if end == text.len() {
        text.into()
    } else {
        format!("{}…", text[..ellipsis].trim_end()).into()
    }
}

struct Clock(u64);

impl fmt::Display for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(total) = *self;
        if total < 3600 {
            write!(f, "{}:{:02}", total / 60, total % 60)
        } else {
            write!(
                f,
                "{}:{:02}:{:02}",
                total / 3600,
                total / 60 % 60,
                total % 60
            )
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaybackTime {
    Live,
    Recorded {
        position: u64,
        duration: Option<u64>,
    },
}

impl PlaybackTime {
    fn new(position: f64, duration: f64) -> Self {
        if duration.is_finite() && duration > 0.0 {
            Self::Recorded {
                position: position.min(duration) as u64,
                duration: Some(duration as u64),
            }
        } else {
            Self::Recorded {
                position: position as u64,
                duration: None,
            }
        }
    }

    fn label(self, lang: Language) -> Cow<'static, str> {
        match self {
            Self::Live => lang.tr("LIVE").into(),
            Self::Recorded {
                position,
                duration: Some(duration),
            } => format!("{}  /  {}", Clock(position), Clock(duration)).into(),
            Self::Recorded {
                position,
                duration: None,
            } => Clock(position).to_string().into(),
        }
    }
}

#[derive(Clone, Copy)]
struct Overlay<'a> {
    p: &'a Palette,
    alpha: u8,
    video: bool,
    lang: Language,
}

impl Overlay<'_> {
    fn surface_alpha(self, transparency: u8) -> u8 {
        self.alpha + ((255 - u16::from(self.alpha)) * u16::from(transparency) / 255) as u8
    }

    fn text(self, ass: &mut Ass, area: Rect, size: u32, value: &str, color: Color, align: Align) {
        ass.outlined_text(
            area,
            size,
            &fit(value, area.2, size),
            color,
            self.alpha,
            align,
            self.video
                .then_some(Stroke(if size >= 32 { 3 } else { 2 }, self.p.background)),
        );
    }
}

#[derive(PartialEq, Eq)]
struct AudioPanel<S> {
    title: S,
    warning: S,
    status: &'static str,
    volume: u32,
    scene_focus: bool,
    buttons: Buttons<S>,
}

impl<S> AudioPanel<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> AudioPanel<T> {
        AudioPanel {
            title: f(&self.title),
            warning: f(&self.warning),
            status: self.status,
            volume: self.volume,
            scene_focus: self.scene_focus,
            buttons: self.buttons.map_text(f),
        }
    }
}

impl AudioPanel<&str> {
    fn draw(&self, ass: &mut Ass, streams: &StreamInfo, overlay: Overlay<'_>) {
        let Overlay { p, lang, .. } = overlay;
        let action = if self.scene_focus {
            Some(lang.tr("Audio scene preview").into())
        } else {
            self.buttons.action(lang)
        };
        panel_heading(ass, PANEL_Y, self.title, action.as_deref(), overlay);
        panel_metadata(
            ass,
            PANEL_META_Y,
            PANEL_CLOCK.0 - 12,
            [
                (self.status, Some(350), p.muted, None),
                (self.warning, None, p.accent, None),
            ],
            overlay,
        );
        panel_metadata(
            ass,
            PANEL_STREAM_Y,
            PANEL_RIGHT - 96,
            [(&streams.audio, None, p.muted, Some(AUDIO_INFO_ICON))],
            overlay,
        );
        volume(ass, PANEL_RIGHT, PANEL_STREAM_Y, self.volume, overlay);
        self.buttons.draw(ass, overlay);
    }
}

#[derive(PartialEq, Eq)]
struct VideoPanel<S> {
    warning: S,
    status: &'static str,
    buttons: Buttons<S>,
}

impl<S> VideoPanel<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> VideoPanel<T> {
        VideoPanel {
            warning: f(&self.warning),
            status: self.status,
            buttons: self.buttons.map_text(f),
        }
    }
}

impl VideoPanel<&str> {
    fn draw(&self, ass: &mut Ass, streams: &StreamInfo, overlay: Overlay<'_>) {
        const ICON_CELL: u32 = 24;
        let Overlay { p, alpha, lang, .. } = overlay;
        let mut right = PANEL_RIGHT - VIDEO_CLOCK_WIDTH - VIDEO_GAP;
        // Resolution, frame rate and range are never squeezed by verbose
        // tracks or notices. Short track settings (notably Off) stay intact.
        let fields = [
            (streams.resolution.as_str(), p.muted, None, 120, 120),
            (streams.frame_rate.as_str(), p.muted, None, 112, 112),
            (streams.dynamic_range, p.muted, None, 55, 55),
            (
                streams.audio.as_str(),
                p.muted,
                Some(AUDIO_INFO_ICON),
                240,
                54,
            ),
            (
                streams.subtitles.as_str(),
                p.muted,
                Some(SUBTITLE_INFO_ICON),
                240,
                54,
            ),
            (self.status, p.accent, None, 160, 104),
            (self.warning, p.accent, None, 420, 32),
        ];
        let mut first = true;
        let mut geometry = fields.each_ref().map(|(label, _, icon, cap, minimum)| {
            if label.is_empty() {
                return (0, 0, 0);
            }
            let gap = if std::mem::replace(&mut first, false) {
                0
            } else {
                VIDEO_GAP
            };
            let pad = gap + u32::from(icon.is_some()) * ICON_CELL;
            let width = label_width(label, VIDEO_DETAIL_SIZE, *cap);
            (gap, width + pad, width.min(*minimum) + pad)
        });
        // Keep the shorter track name intact when it fits its cell; a long
        // commentary title should not also truncate the subtitle language.
        if let Some((_, (_, width, floor))) = fields
            .iter()
            .zip(&mut geometry)
            .filter(|((_, _, icon, cap, _), (gap, width, _))| {
                icon.is_some() && *width > 0 && *width < cap + gap + ICON_CELL
            })
            .min_by_key(|(_, (_, width, _))| *width)
        {
            *floor = *width;
        }
        let fixed: u32 = geometry.iter().map(|(_, _, floor)| floor).sum();
        if let Some(action) = self.buttons.action(lang) {
            let room = right - PANEL_LEFT - VIDEO_GAP - fixed;
            right = video_action(ass, right, room, &action, overlay) - VIDEO_GAP;
        }
        let available = right - PANEL_LEFT;
        let used: u32 = geometry.iter().map(|(_, width, _)| width).sum();
        let squeeze = (used > available).then(|| (available - fixed, used - fixed));
        let mut x = PANEL_LEFT;
        for ((label, color, icon, _, _), (gap, width, floor)) in fields.into_iter().zip(geometry) {
            if width == 0 {
                continue;
            }
            let next =
                x + squeeze.map_or(width, |(room, flex)| floor + (width - floor) * room / flex);
            x += gap;
            if let Some(icon) = icon {
                icon.draw(ass, x + 10, VIDEO_BASELINE - 7, color, alpha);
                x += ICON_CELL;
            }
            ass.fit_text(
                video_label_area(x, next - x, VIDEO_DETAIL_SIZE),
                VIDEO_DETAIL_SIZE,
                label,
                color,
                alpha,
            );
            x = next;
        }
        self.buttons.draw(ass, overlay);
    }
}

#[derive(PartialEq, Eq)]
struct VideoHud<S> {
    canvas: Canvas,
    theme: Theme,
    alpha: u8,
    visible: bool,
    title: S,
    panel: Option<VideoPanel<S>>,
    queue: Option<hud::QueueCard<S, 4>>,
}

impl<S> VideoHud<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> VideoHud<T> {
        VideoHud {
            canvas: self.canvas,
            theme: self.theme,
            alpha: self.alpha,
            visible: self.visible,
            title: f(&self.title),
            panel: self.panel.as_ref().map(|panel| panel.map_text(&f)),
            queue: self.queue.as_ref().map(|queue| queue.map_text(f)),
        }
    }
}

impl VideoHud<String> {
    fn borrowed(&self) -> VideoHud<&str> {
        self.map_text(String::as_str)
    }
}

impl VideoHud<&str> {
    fn into_owned(&self) -> VideoHud<String> {
        self.map_text(|s| (*s).into())
    }

    fn draw(&self, ass: &mut Ass, streams: &StreamInfo, lang: Language) {
        let overlay = Overlay {
            p: self.theme.palette(),
            alpha: self.alpha,
            video: true,
            lang,
        };
        if let Some(queue) = &self.queue {
            queue.draw(ass, Rect(828, 92, 398, 271), overlay);
        }
        if self.visible {
            panel_surface(ass, VIDEO_PANEL_Y, overlay);
            video_title(ass, self.title, overlay);
        }
        if let Some(panel) = &self.panel {
            panel.draw(ass, streams, overlay);
        }
    }
}

struct CachedVideoHud {
    hud: VideoHud<String>,
    streams: StreamInfo,
    static_len: usize,
    sample: VideoSample,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VideoSample {
    time: Option<PlaybackTime>,
    progress: Option<Progress>,
    marks: Option<MarkView>,
}

impl VideoSample {
    fn append(self, ass: &mut Ass, overlay: Overlay<'_>, spans: &[Mark]) {
        if let Some(time) = self.time {
            panel_clock(ass, time, overlay);
        }
        if let Some(progress) = self.progress {
            progress.append(ass);
        }
        if let Some(marks) = self.marks {
            marks.append(ass, spans);
        }
    }
}

pub(super) struct Decimal(pub(super) f64, pub(super) Language);

impl fmt::Display for Decimal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.1 == Language::En {
            return fmt::Display::fmt(&self.0, out);
        }
        // Every other offered language uses a decimal comma. Write directly
        // into the badge without allocating a temporary string each update.
        struct Comma<'a, 'b>(&'a mut fmt::Formatter<'b>);
        impl fmt::Write for Comma<'_, '_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                if let Some((whole, fraction)) = text.split_once('.') {
                    self.0.write_str(whole)?;
                    self.0.write_char(',')?;
                    self.0.write_str(fraction)
                } else {
                    self.0.write_str(text)
                }
            }
        }
        write!(Comma(out), "{}", self.0)
    }
}

fn audio_facts(upload_date: &str, view_count: Option<u64>, lang: Language) -> String {
    let mut facts = String::new();
    if let Some((year, rest)) = upload_date.split_once('-')
        && let Some((month, day)) = rest.split_once('-')
        && let Some(month) = month.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
        && let Some(month) = MONTHS.get(month)
    {
        facts = lang.fmt(
            "Uploaded {day} {month} {year}",
            &[
                ("day", day.trim_start_matches('0')),
                ("month", lang.tr(month)),
                ("year", year),
            ],
        );
    }
    if let Some(views) = view_count {
        if !facts.is_empty() {
            facts.push_str("  ·  ");
        }
        if lang == Language::En && views >= 1_000 {
            let mut count = views as f64 / 1000.0;
            for suffix in ["K", "M", "B", "T", "Qa", "Qi"] {
                let rounded = (count * 10.0).round() / 10.0;
                if rounded < 1000.0 {
                    let _ = write!(facts, "{rounded}{suffix} views");
                    break;
                }
                count /= 1000.0;
            }
        } else {
            facts.push_str(&lang.plural(
                "{count} view",
                "{count} views",
                usize::try_from(views).unwrap_or(usize::MAX),
            ));
        }
    }
    facts
}

fn source_channel(item: &Value, lang: Language) -> &str {
    let channel = text(item, "channel");
    if library::live(item) {
        match channel {
            "RTSP" => lang.tr("Live · RTSP"),
            "HTTP" => lang.tr("Live · HTTP"),
            "HTTPS" => lang.tr("Live · HTTPS"),
            "HTSP" => lang.tr("Live · HTSP"),
            _ => lang.tr("Live feed"),
        }
    } else {
        channel
    }
}

fn live_warning(state: &Value, live: bool, lang: Language) -> &str {
    if live {
        lang.message(text(&state["player"], "live_warning"))
    } else {
        ""
    }
}

fn playback_status(play: &Playback, live: bool, lang: Language) -> &'static str {
    if live {
        return match (play.status, play.video) {
            ("paused", _) => lang.tr("Paused · Play reconnects"),
            ("error", _) => lang.tr("Live feed unavailable"),
            ("buffering", _) => lang.tr("Buffering live feed…"),
            ("loading" | "idle", _) | (_, Video::Loading { .. }) => lang.tr("Opening live feed…"),
            (_, Video::None) => lang.tr("Playing live"),
            _ => "",
        };
    }
    match (play.status, play.video) {
        ("error", _) => lang.tr("Playback error"),
        (_, Video::Loading { .. }) => lang.tr("Loading video…"),
        ("loading", _) => lang.tr("Opening media…"),
        ("buffering", _) => lang.tr("Buffering…"),
        ("idle", _) => lang.tr("Preparing media…"),
        ("paused", Video::None) => lang.tr("Paused"),
        (_, Video::None) => lang.tr("Playing"),
        _ => "",
    }
}

fn volume(ass: &mut Ass, right: u32, y: u32, volume: u32, overlay: Overlay<'_>) {
    let Overlay { p, alpha, .. } = overlay;
    let speaker = right - 82;
    ass.path(
        speaker,
        y + 1,
        p.muted,
        alpha,
        "m 0 6 l 5 6 11 0 11 18 5 12 0 12 \
         m 14 5 b 18 6 18 12 14 13 l 14 11 b 16 10 16 8 14 7 \
         m 16 1 b 24 4 24 14 16 17 l 16 15 b 21 13 21 5 16 3",
    );
    ass.right(
        Rect(speaker + 24, y, 58, 27),
        20,
        &format!("{volume}{}", overlay.lang.tr("%")),
        p.text,
        alpha,
    );
}

fn panel_clock(ass: &mut Ass, time: PlaybackTime, overlay: Overlay<'_>) {
    let label = time.label(overlay.lang);
    let (area, size) = if overlay.video {
        let size = text_size(&label, VIDEO_CLOCK_WIDTH, VIDEO_TEXT_SIZE);
        (
            video_label_area(PANEL_RIGHT - VIDEO_CLOCK_WIDTH, VIDEO_CLOCK_WIDTH, size),
            size,
        )
    } else {
        (PANEL_CLOCK, 22)
    };
    ass.right(
        area,
        size,
        &label,
        if time == PlaybackTime::Live {
            overlay.p.accent
        } else {
            overlay.p.text
        },
        overlay.alpha,
    );
}

fn panel_surface(ass: &mut Ass, y: u32, overlay: Overlay<'_>) {
    ass.rounded(
        Rect(PANEL_X, y, PANEL_WIDTH, PANEL_BOTTOM - y),
        PANEL_RADIUS_PLAYER,
        overlay.p.panel,
        overlay.surface_alpha(255 - panel::OPACITY),
    );
}

fn label_width(value: &str, size: u32, max: u32) -> u32 {
    if value.is_empty() {
        return 0;
    }
    let mut units = 0;
    for c in value.chars() {
        units += glyph_units(c);
        if units * size >= max * 16 {
            return max;
        }
    }
    ((units * size).div_ceil(16) + 4).min(max)
}

fn panel_heading(ass: &mut Ass, y: u32, title: &str, action: Option<&str>, overlay: Overlay<'_>) {
    let Overlay { p, alpha, .. } = overlay;
    let y = y + PANEL_TITLE_OFFSET;
    let mut right = PANEL_RIGHT;
    if let Some(action) = action {
        let width = label_width(action, 21, (PANEL_RIGHT - PANEL_LEFT) / 2)
            .max(panel::linux(panel::LABEL_WIDTH));
        right -= width;
        action_text(ass, Rect(right, y + 5, width, 33), action, overlay);
        right -= 16;
    }
    ass.fit_text(
        Rect(PANEL_LEFT, y, right - PANEL_LEFT, 37),
        32,
        title,
        p.text,
        alpha,
    );
}

fn action_text(ass: &mut Ass, area: Rect, action: &str, overlay: Overlay<'_>) {
    let size = text_size(action, area.2, 21).max(16);
    ass.right(
        area,
        size,
        &fit(action, area.2, size),
        overlay.p.accent,
        overlay.alpha,
    );
}

fn video_label_area(x: u32, width: u32, size: u32) -> Rect {
    Rect(x, VIDEO_BASELINE - size, width, size + 8)
}

fn video_title(ass: &mut Ass, title: &str, overlay: Overlay<'_>) {
    const TOP: u32 = panel::linux(panel::VIDEO_TITLE_TOP);
    const PAD: u32 = panel::linux(panel::PADDING);
    const SIZE: u32 = panel::linux(panel::VIDEO_TITLE_SIZE);
    const BASELINE: u32 = TOP + panel::linux(panel::VIDEO_TITLE_BASELINE);
    let width = label_width(title, SIZE, PANEL_WIDTH - 2 * PAD);
    if width == 0 {
        return;
    }
    ass.rounded(
        Rect(
            PANEL_X,
            TOP,
            width + 2 * PAD,
            panel::linux(panel::VIDEO_TITLE_HEIGHT),
        ),
        panel::linux(panel::VIDEO_TITLE_RADIUS),
        overlay.p.panel,
        overlay.surface_alpha(255 - panel::OPACITY),
    );
    ass.fit_text(
        Rect(
            PANEL_X + PAD,
            BASELINE - SIZE,
            width,
            SIZE + panel::linux(6.0),
        ),
        SIZE,
        title,
        overlay.p.text,
        overlay.alpha,
    );
}

fn video_action(ass: &mut Ass, right: u32, room: u32, action: &str, overlay: Overlay<'_>) -> u32 {
    const MIN_SIZE: u32 = 18;
    // Localized actions and errors can borrow space at the left of the
    // action column without moving the clock or crowding out the media facts.
    let width = label_width(action, MIN_SIZE, room).max(VIDEO_ACTION_WIDTH.min(room));
    let size = text_size(action, width, VIDEO_TEXT_SIZE).max(MIN_SIZE);
    let left = right - width;
    ass.right(
        video_label_area(left, width, size),
        size,
        action,
        overlay.p.accent,
        overlay.alpha,
    );
    left
}

fn panel_metadata<const N: usize>(
    ass: &mut Ass,
    y: u32,
    right: u32,
    fields: [(&str, Option<u32>, Color, Option<ControlIcon>); N],
    overlay: Overlay<'_>,
) {
    const SIZE: u32 = 19;
    const SEP: u32 = 17;
    const ICON_WIDTH: u32 = 26;
    let available = right - PANEL_LEFT;
    let widths = fields
        .each_ref()
        .map(|(value, cap, ..)| cap.map(|cap| label_width(value, SIZE, cap)));
    let fixed: u32 = widths.iter().flatten().copied().sum();
    let (count, icons) = fields
        .iter()
        .filter(|(value, ..)| !value.is_empty())
        .fold((0u32, 0u32), |(count, icons), (_, _, _, icon)| {
            (count + 1, icons + u32::from(icon.is_some()))
        });
    let flex = available - SEP * count.saturating_sub(1) - ICON_WIDTH * icons - fixed;
    let mut x = PANEL_LEFT;
    for ((value, _, color, icon), width) in fields.into_iter().zip(widths) {
        if value.is_empty() {
            continue;
        }
        if x > PANEL_LEFT {
            ass.text(
                Rect(x, y, SEP, 27),
                SIZE,
                "·",
                overlay.p.outline,
                overlay.alpha,
            );
            x += SEP;
        }
        if let Some(icon) = icon {
            icon.draw(ass, x + 10, y + 13, color, overlay.alpha);
            x += ICON_WIDTH;
        }
        let width = width.unwrap_or_else(|| label_width(value, SIZE, flex));
        ass.fit_text(Rect(x, y, width, 27), SIZE, value, color, overlay.alpha);
        x += width;
    }
}

struct ControlIcon {
    // Optical center measured from the drawing's normalized top-left bounds.
    center_x: u32,
    center_y: u32,
    path: &'static str,
}

impl ControlIcon {
    const fn new(center_x: u32, center_y: u32, path: &'static str) -> Self {
        Self {
            center_x,
            center_y,
            path,
        }
    }

    fn draw(self, ass: &mut Ass, x: u32, y: u32, color: Color, alpha: u8) {
        ass.path(
            x - self.center_x,
            y - self.center_y,
            color,
            alpha,
            self.path,
        );
    }

    fn draw_button(self, ass: &mut Ass, x: u32, y: u32, color: Color, alpha: u8) {
        // Leave clearance between even the square corners of a glyph
        // and the ring. Scale the vector rather than rounding its vertices.
        let (x, y) = ass.1.position(x, y);
        let _ = write!(ass.0, "{{\\an5\\pos({x},{y})\\fscx75\\fscy75");
        ass.style(color, alpha, None);
        let _ = writeln!(ass.0, "\\p1}}{}", self.path);
    }
}

const AUDIO_INFO_ICON: ControlIcon = ControlIcon::new(
    10,
    9,
    "m 0 10 b 0 -3 20 -3 20 10 l 20 16 b 20 18 19 18 17 18 l 14 18 14 10 18 10 \
     b 18 0 2 0 2 10 l 6 10 6 18 3 18 b 1 18 0 18 0 16",
);
const SUBTITLE_INFO_ICON: ControlIcon = ControlIcon::new(
    10,
    8,
    "m 0 0 l 20 0 20 16 0 16 m 2 2 l 2 14 18 14 18 2 \
     m 4 6 l 7 6 7 8 4 8 m 9 6 l 16 6 16 8 9 8 \
     m 4 10 l 12 10 12 12 4 12 m 14 10 l 16 10 16 12 14 12",
);

fn control_disk(
    ass: &mut Ass,
    button: Rect,
    icon: ControlIcon,
    primary: bool,
    focused: bool,
    overlay: Overlay<'_>,
) {
    let Overlay { p, alpha, .. } = overlay;
    let Rect(x, y, d, _) = button;
    ass.rounded_outline(
        button,
        d / 2,
        if primary { p.accent } else { p.raised },
        alpha,
        focused.then_some(Stroke(CONTROL_RING, p.text)),
    );
    icon.draw_button(
        ass,
        x + d / 2,
        y + d / 2,
        if primary { p.background } else { p.text },
        alpha,
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TvPower {
    Unavailable,
    On,
    Standby,
    Waking,
    Sleeping,
}

impl TvPower {
    fn read(tv: &Value) -> Self {
        match tv["power"].as_str() {
            Some("on") => Self::On,
            Some("standby") => Self::Standby,
            Some("waking") => Self::Waking,
            Some("sleeping") => Self::Sleeping,
            _ => Self::Unavailable,
        }
    }

    fn available(self) -> bool {
        self != Self::Unavailable
    }

    fn label(self, compact: bool, lang: Language) -> &'static str {
        match self {
            Self::Unavailable => lang.tr("TV power unavailable"),
            Self::On if compact => lang.tr("verb|Standby"),
            Self::On => lang.tr("Put TV in standby"),
            Self::Standby => lang.tr("Wake TV"),
            Self::Waking if compact => lang.tr("Waking…"),
            Self::Waking => lang.tr("Waking TV…"),
            Self::Sleeping if compact => lang.tr("Sleeping…"),
            Self::Sleeping => lang.tr("Entering standby…"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Audio,
    Video,
}

impl Mode {
    fn target(state: &Value, video: bool) -> Self {
        match state["tv"]["mode_target"].as_str() {
            Some("audio") => Self::Audio,
            Some("video") => Self::Video,
            _ if video => Self::Audio,
            _ => Self::Video,
        }
    }

    fn icon(self) -> ControlIcon {
        match self {
            Self::Audio => ControlIcon::new(
                20,
                18,
                "m 12 8 l 40 0 40 26 b 40 30 36 32 30 32 b 27 32 24 30 24 27 \
                 b 24 24 30 21 36 22 l 36 7 17 13 17 29 b 17 33 12 36 7 36 \
                 b 2 36 0 34 0 31 b 0 27 6 25 12 26",
            ),
            Self::Video => ControlIcon::new(
                20,
                18,
                "m 5 0 l 35 0 b 38 0 40 2 40 5 l 40 31 b 40 34 38 36 35 36 \
                 l 5 36 b 2 36 0 34 0 31 l 0 5 b 0 2 2 0 5 0 \
                 m 5 4 b 4 4 4 5 4 6 l 4 30 b 4 31 4 32 5 32 \
                 l 35 32 b 36 32 36 31 36 30 l 36 6 b 36 5 36 4 35 4 l 5 4 \
                 m 15 10 l 28 18 15 26",
            ),
        }
    }
}

impl Control {
    fn slot(self, quality: bool) -> u32 {
        match self {
            Self::Playlists => 0,
            Self::Previous => 1,
            Self::Rewind => 2,
            Self::Toggle => 3,
            Self::Forward => 4,
            Self::Next => 5,
            Self::Mode => 6,
            Self::AudioTrack => 7,
            Self::SubtitleTrack | Self::Qr => 8,
            Self::VideoQuality => 9,
            Self::Language => 9 + u32::from(quality),
            Self::Power => 10 + u32::from(quality),
        }
    }

    fn focused(tv: &Value, show_focus: bool) -> Option<Self> {
        if !show_focus || tv["focus"] != -1 || !tv["scene_focus"].is_null() {
            return None;
        }
        Some(match tv["control"].as_str() {
            Some("playlists") => Self::Playlists,
            Some("previous") => Self::Previous,
            Some("rewind") => Self::Rewind,
            Some("forward") => Self::Forward,
            Some("next") => Self::Next,
            Some("mode") => Self::Mode,
            Some("audio_track") => Self::AudioTrack,
            Some("subtitle_track") => Self::SubtitleTrack,
            Some("video_quality") => Self::VideoQuality,
            Some("qr") => Self::Qr,
            Some("language") => Self::Language,
            Some("power") => Self::Power,
            Some("pairing") => return None,
            _ => Self::Toggle,
        })
    }

    fn icon(self, playing: bool, mode: Mode) -> ControlIcon {
        // Paths rather than symbol fonts keep the transport legible on a bare TV install.
        match self {
            Self::Playlists => ControlIcon::new(
                19,
                15,
                "m 2 0 l 33 0 b 36 0 36 5 33 5 l 2 5 b -1 5 -1 0 2 0 \
                 m 2 12 l 17 12 b 20 12 20 17 17 17 l 2 17 b -1 17 -1 12 2 12 \
                 m 2 24 l 17 24 b 20 24 20 29 17 29 l 2 29 b -1 29 -1 24 2 24 \
                 m 25 11 l 39 20 25 29",
            ),
            Self::Previous => ControlIcon::new(
                19,
                17,
                "m 0 2 l 5 2 5 32 0 32 \
                 m 34 0 b 35 0 36 1 36 2 l 36 32 b 36 33 35 34 34 34 \
                 l 13 19 b 11 18 11 16 13 15 l 34 0",
            ),
            Self::Rewind => ControlIcon::new(
                19,
                21,
                "m 18 0 l 18 6 b 29 6 38 12 38 22 b 38 31 30 38 19 38 b 9 38 1 31 0 22 \
                 l 4 22 b 5 29 11 34 19 34 b 27 34 34 29 34 22 b 34 15 27 10 18 10 \
                 l 18 16 8 8 18 0 \
                 m 10 20 l 14 17 17 17 17 29 14 29 14 21 10 23 \
                 m 23 17 l 28 17 30 19 30 27 28 29 23 29 21 27 21 19 \
                 m 24 20 l 24 26 27 26 27 20",
            ),
            Self::Toggle if playing => ControlIcon::new(
                17,
                18,
                "m 2 0 l 10 0 b 11 0 12 1 12 2 l 12 34 b 12 35 11 36 10 36 \
                 l 2 36 b 1 36 0 35 0 34 l 0 2 b 0 1 1 0 2 0 \
                 m 24 0 l 32 0 b 33 0 34 1 34 2 l 34 34 b 34 35 33 36 32 36 \
                 l 24 36 b 23 36 22 35 22 34 l 22 2 b 22 1 23 0 24 0",
            ),
            Self::Toggle => ControlIcon::new(
                17,
                18,
                "m 3 0 b 1 0 0 1 0 4 l 0 32 b 0 35 1 36 3 36 \
                 l 32 21 b 33 20 34 19 34 18 b 34 17 33 16 32 15 l 3 0",
            ),
            Self::Forward => ControlIcon::new(
                19,
                21,
                "m 20 0 l 20 6 b 9 6 0 12 0 22 b 0 31 8 38 19 38 b 29 38 37 31 38 22 \
                 l 34 22 b 33 29 27 34 19 34 b 11 34 4 29 4 22 b 4 15 11 10 20 10 \
                 l 20 16 30 8 20 0 \
                 m 10 20 l 14 17 17 17 17 29 14 29 14 21 10 23 \
                 m 23 17 l 28 17 30 19 30 27 28 29 23 29 21 27 21 19 \
                 m 24 20 l 24 26 27 26 27 20",
            ),
            Self::Next => ControlIcon::new(
                17,
                17,
                "m 31 2 l 36 2 36 32 31 32 \
                 m 2 0 b 1 0 0 1 0 2 l 0 32 b 0 33 1 34 2 34 \
                 l 23 19 b 25 18 25 16 23 15 l 2 0",
            ),
            Self::Mode => mode.icon(),
            Self::AudioTrack => ControlIcon::new(
                19,
                17,
                "m 0 19 b 0 -6 38 -6 38 19 l 38 29 b 38 33 36 34 32 34 l 27 34 27 19 34 19 \
                 b 34 0 4 0 4 19 l 11 19 11 34 6 34 b 2 34 0 33 0 29",
            ),
            Self::SubtitleTrack => ControlIcon::new(
                20,
                15,
                "m 5 0 l 35 0 b 38 0 40 2 40 5 l 40 25 b 40 28 38 30 35 30 \
                 l 5 30 b 2 30 0 28 0 25 l 0 5 b 0 2 2 0 5 0 \
                 m 5 4 b 4 4 4 5 4 6 l 4 24 b 4 25 4 26 5 26 \
                 l 35 26 b 36 26 36 25 36 24 l 36 6 b 36 5 36 4 35 4 l 5 4 \
                 m 18 9 l 12 9 b 6 9 6 21 12 21 l 18 21 18 18 13 18 b 10 18 10 12 13 12 l 18 12 \
                 m 32 9 l 26 9 b 20 9 20 21 26 21 l 32 21 32 18 27 18 b 24 18 24 12 27 12 l 32 12",
            ),
            Self::VideoQuality => ControlIcon::new(
                20,
                17,
                "m 3 0 l 37 0 40 3 40 31 37 34 3 34 0 31 0 3 \
                 m 4 4 l 4 30 36 30 36 4 \
                 m 9 10 l 31 10 31 13 9 13 \
                 m 9 21 l 31 21 31 24 9 24 \
                 m 14 7 l 18 7 18 16 14 16 \
                 m 24 18 l 28 18 28 27 24 27",
            ),
            Self::Qr => ControlIcon::new(
                18,
                18,
                "m 0 0 l 15 0 15 15 0 15 m 4 4 l 4 11 11 11 11 4 \
                 m 21 0 l 36 0 36 15 21 15 m 25 4 l 25 11 32 11 32 4 \
                 m 0 21 l 15 21 15 36 0 36 m 4 25 l 4 32 11 32 11 25 \
                 m 21 21 l 27 21 27 27 21 27 m 31 21 l 36 21 36 29 29 29 29 25 31 25 \
                 m 21 31 l 27 31 27 36 21 36 m 31 32 l 36 32 36 36 31 36",
            ),
            Self::Language => ControlIcon::new(
                19,
                19,
                "m 19 0 b 8 0 0 8 0 19 b 0 30 8 38 19 38 b 30 38 38 30 38 19 \
                 b 38 8 30 0 19 0 m 19 3 b 28 3 35 10 35 19 b 35 28 28 35 19 35 \
                 b 10 35 3 28 3 19 b 3 10 10 3 19 3 \
                 m 19 1 b 8 1 8 37 19 37 b 30 37 30 1 19 1 \
                 m 19 4 b 26 4 26 34 19 34 b 12 34 12 4 19 4 \
                 m 2 17 l 36 17 36 21 2 21",
            ),
            Self::Power => ControlIcon::new(
                19,
                21,
                "m 25 6 b 33 9 37 15 37 23 b 37 33 29 41 19 41 \
                 b 9 41 1 33 1 23 b 1 15 5 9 13 6 l 13 11 \
                 b 8 14 6 18 6 23 b 6 30 12 36 19 36 \
                 b 26 36 32 30 32 23 b 32 18 30 14 25 11 \
                 m 17 0 l 21 0 21 19 17 19",
            ),
        }
    }

    fn action(
        self,
        playing: bool,
        mode: Mode,
        live: bool,
        power: TvPower,
        lang: Language,
    ) -> Cow<'static, str> {
        let action = match self {
            Self::Playlists => lang.tr("OK  Playlists"),
            Self::Previous => lang.tr("Previous item"),
            Self::Rewind => lang.tr("Back 10 seconds"),
            Self::Toggle if playing => lang.tr("Pause"),
            Self::Toggle if live => lang.tr("Play live"),
            Self::Toggle => lang.tr("Play"),
            Self::Forward => lang.tr("Forward 10 seconds"),
            Self::Next => lang.tr("Next item"),
            Self::Mode if mode == Mode::Audio => lang.tr("Switch to audio only"),
            Self::Mode => lang.tr("Switch to video"),
            Self::AudioTrack => lang.tr("Next audio track"),
            Self::SubtitleTrack => lang.tr("Next subtitle track"),
            Self::VideoQuality => lang.tr("Video quality"),
            Self::Qr => lang.tr("OK  Connection details"),
            Self::Language => {
                return lang
                    .fmt("Language: {language} · OK", &[("language", lang.name())])
                    .into();
            }
            Self::Power => power.label(false, lang),
        };
        action.into()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlRow {
    Idle,
    Still,
    Audio,
    Video,
}

impl ControlRow {
    fn items(
        self,
        [audio_track, subtitle_track]: [bool; 2],
        live: bool,
        power: bool,
        quality: bool,
    ) -> impl Iterator<Item = Control> {
        osd::linux_controls(
            live,
            self == Self::Audio,
            (audio_track, subtitle_track),
            power,
            quality,
        )
    }

    fn button(self, i: usize, control: Control, quality: bool) -> Rect {
        let (x, y, d) = if self == Self::Still {
            // The snapshot drawer reserves the sides for the title and queue.
            (457 + i as u32 * 60, 619, 50)
        } else {
            // Keep the main buttons still as track selectors and power appear.
            const STEP: u32 = panel::linux(panel::CELL);
            let x = osd::centered_start(WIDTH as f32, 11, STEP as f32) as u32
                + STEP / 2
                + control.slot(quality) * STEP;
            let y = if self == Self::Video {
                VIDEO_CONTROL_Y
            } else {
                CONTROL_Y
            };
            (x, y, CONTROL_DIAMETER)
        };
        Rect(x - d / 2, y - d / 2, d, d)
    }
}

#[cfg(test)]
fn controls(
    ass: &mut Ass,
    tv: &Value,
    status: &str,
    row: ControlRow,
    mode: Mode,
    overlay: Overlay<'_>,
    live: bool,
) {
    let buttons = Buttons::new(
        tv,
        status,
        row,
        mode,
        !overlay.video || tv["interacting"] == true,
        live,
    );
    let action = buttons.action(overlay.lang);
    if overlay.video {
        if let Some(action) = action {
            video_action(
                ass,
                PANEL_RIGHT - VIDEO_CLOCK_WIDTH - VIDEO_GAP,
                PANEL_RIGHT - PANEL_LEFT - VIDEO_CLOCK_WIDTH - 2 * VIDEO_GAP,
                &action,
                overlay,
            );
        }
    } else {
        panel_heading(ass, PANEL_Y, "", action.as_deref(), overlay);
    }
    buttons.draw(ass, overlay);
}

#[derive(PartialEq, Eq)]
struct Buttons<S> {
    row: ControlRow,
    mode: Mode,
    selected: Option<Control>,
    playing: bool,
    live: bool,
    tracks: [bool; 2],
    power: TvPower,
    quality: bool,
    notice: S,
}

impl<S> Buttons<S> {
    fn map_text<'a, T>(&'a self, f: impl FnOnce(&'a S) -> T) -> Buttons<T> {
        Buttons {
            row: self.row,
            mode: self.mode,
            selected: self.selected,
            playing: self.playing,
            live: self.live,
            tracks: self.tracks,
            power: self.power,
            quality: self.quality,
            notice: f(&self.notice),
        }
    }
}

impl<'a> Buttons<&'a str> {
    fn new(
        tv: &'a Value,
        status: &str,
        row: ControlRow,
        mode: Mode,
        show_focus: bool,
        live: bool,
    ) -> Self {
        let tracks = [
            matches!(row, ControlRow::Audio | ControlRow::Video) && tv["audio_track"] == true,
            row == ControlRow::Video && tv["subtitle_track"] == true,
        ];
        let selected = Control::focused(tv, show_focus);
        Self {
            row,
            mode,
            selected,
            playing: matches!(status, "playing" | "buffering" | "loading"),
            live,
            tracks,
            power: TvPower::read(tv),
            quality: row == ControlRow::Video && !live && tv["quality_available"] == true,
            notice: match selected {
                Some(Control::AudioTrack | Control::SubtitleTrack) => text(tv, "track_notice"),
                Some(Control::Power) => text(tv, "power_error"),
                _ => "",
            },
        }
    }

    fn action(&self, lang: Language) -> Option<Cow<'_, str>> {
        let control = self.selected?;
        if !self.notice.is_empty() {
            return Some(lang.message(self.notice).into());
        }
        if !self.items().any(|item| item == control) {
            return None;
        }
        Some(match (self.row, control, self.playing) {
            (ControlRow::Still, Control::Toggle, true) => lang.tr("Pause refresh").into(),
            (ControlRow::Still, Control::Toggle, false) => lang.tr("Resume refresh").into(),
            _ => control.action(self.playing, self.mode, self.live, self.power, lang),
        })
    }

    fn items(&self) -> impl Iterator<Item = Control> {
        self.row
            .items(self.tracks, self.live, self.power.available(), self.quality)
    }

    fn draw(&self, ass: &mut Ass, overlay: Overlay<'_>) {
        for (i, control) in self.items().enumerate() {
            control_disk(
                ass,
                self.row.button(i, control, self.quality),
                control.icon(self.playing, self.mode),
                control == Control::Toggle,
                Some(control) == self.selected,
                overlay,
            );
        }
    }
}

fn scene_card(index: usize) -> Rect {
    Rect(AUDIO_DETAIL.0 + index as u32 * 216, 354, 205, 129)
}

#[cfg(test)]
fn queue_items(state: &Value) -> &[Value] {
    state["queue"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn queue_focus(tv: &Value, len: usize) -> Option<usize> {
    focus_index(&tv["focus"], len)
}

fn focus_index(value: &Value, len: usize) -> Option<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&i| i < len)
}

fn active_playlist(ass: &mut Ass, Rect(x, y, w, h): Rect, name: &str, overlay: Overlay<'_>) {
    let Overlay { p, alpha, .. } = overlay;
    let mid = y + h / 2;
    ass.rounded(Rect(x, y, w, h), h / 2, p.raised, alpha);
    ass.rounded(Rect(x + 13, mid - 3, 6, 6), 3, p.accent, alpha);
    let label = overlay.lang.tr("ACTIVE");
    let label_width = (label.chars().map(glyph_units).sum::<u32>() + 3).clamp(69, 105);
    ass.fit_text(
        Rect(x + 27, mid - 10, label_width, 22),
        16,
        label,
        p.accent,
        alpha,
    );
    let name_x = x + 30 + label_width;
    ass.fit_text(
        Rect(name_x, mid - 14, x + w - name_x - 13, 28),
        22,
        name,
        p.text,
        alpha,
    );
}

struct PlaylistWindow<'a> {
    rows: &'a [Value],
    start: usize,
    focus: usize,
    total: usize,
}

impl<'a> PlaylistWindow<'a> {
    fn new(tv: &'a Value) -> Option<Self> {
        if tv["interacting"] != true || tv["control"] != "playlists" {
            return None;
        }
        let lists = tv["playlists"].as_array()?;
        let focus = focus_index(&tv["playlist_focus"], lists.len())?;
        let window = osd::list_window(
            lists.len(),
            PLAYLIST_ROWS,
            focus,
            osd::Scroll::Lead(PLAYLIST_ROWS / 2),
        );
        let start = window.start;
        Some(Self {
            rows: &lists[window],
            start,
            focus: focus - start,
            total: lists.len(),
        })
    }

    fn view(&self, canvas: Canvas, theme: Theme, has_queue: bool) -> PlaylistPicker<&'a str> {
        let height = PLAYLIST_TOP + self.rows.len() as u32 * PLAYLIST_ROW_STEP + PLAYLIST_FOOT;
        PlaylistPicker {
            area: Rect(
                (WIDTH - PLAYLIST_WIDTH) / 2,
                (HEIGHT - height) / 2,
                PLAYLIST_WIDTH,
                height,
            ),
            canvas,
            theme,
            has_queue,
            start: self.start,
            focus: self.focus,
            total: self.total,
            rows: std::array::from_fn(|i| {
                self.rows.get(i).map(|row| PlaylistRow {
                    name: text(row, "name"),
                    count: row["count"].as_u64().unwrap_or_default(),
                    active: row["active"] == true,
                    playable: row["playable"] == true,
                })
            }),
        }
    }
}

#[derive(PartialEq, Eq)]
struct PlaylistRow<S> {
    name: S,
    count: u64,
    active: bool,
    playable: bool,
}

#[derive(PartialEq, Eq)]
struct PlaylistPicker<S> {
    area: Rect,
    canvas: Canvas,
    theme: Theme,
    has_queue: bool,
    start: usize,
    focus: usize,
    total: usize,
    rows: [Option<PlaylistRow<S>>; PLAYLIST_ROWS],
}

impl<S> PlaylistPicker<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> PlaylistPicker<T> {
        PlaylistPicker {
            area: self.area,
            canvas: self.canvas,
            theme: self.theme,
            has_queue: self.has_queue,
            start: self.start,
            focus: self.focus,
            total: self.total,
            rows: self.rows.each_ref().map(|row| {
                row.as_ref().map(|row| PlaylistRow {
                    name: f(&row.name),
                    count: row.count,
                    active: row.active,
                    playable: row.playable,
                })
            }),
        }
    }
}

fn fit_playlist_row_name(name: &str, width: u32, size: u32) -> std::borrow::Cow<'_, str> {
    if prefix(name, width, size).0 == name.len() {
        return name.into();
    }

    // Keep room for the end of the name (e.g. a collection's volume number).
    let budget = width * 16 / size - glyph_units('…');
    let can_cut = |i| {
        // Use UTF-8 character boundaries and keep the combining marks and
        // joiners recognized by the width estimator with their base glyphs.
        !name[i..].starts_with(|c| glyph_units(c) == 0) && !name[..i].ends_with('\u{200d}')
    };
    let mut suffix = name.len();
    let mut suffix_width = 0;
    let mut used = 0;
    for (i, c) in name.char_indices().rev() {
        used += glyph_units(c);
        if used > budget / 3 {
            break;
        }
        if can_cut(i) {
            suffix = i;
            suffix_width = used;
        }
    }

    let mut head = prefix(&name[..suffix], (budget - suffix_width) * size / 16, size).0;
    while head > 0 && !can_cut(head) {
        head -= name[..head].chars().next_back().unwrap().len_utf8();
    }
    format!(
        "{}…{}",
        name[..head].trim_end(),
        name[suffix..].trim_start()
    )
    .into()
}

impl PlaylistPicker<&str> {
    fn draw(&self, lang: Language) -> Ass {
        let mut ass = Ass::new(self.canvas);
        let p = self.theme.palette();
        let Rect(x, y, w, h) = self.area;
        let left = x + 22;
        let right = x + w - 36;
        let top = y + PLAYLIST_TOP;
        ass.rounded(self.area, osd::panel::linux(17.0), p.panel, 0);
        let heading = lang.tr("Playlists");
        let heading_width = w - if self.total > PLAYLIST_ROWS { 246 } else { 44 };
        ass.fit_text(
            Rect(left, y + 14, heading_width, 48),
            36,
            heading,
            p.text,
            0,
        );
        if self.total > PLAYLIST_ROWS {
            ass.right(
                Rect(right - 176, y + 22, 176, 30),
                21,
                &visible_range(lang, self.start, self.start + PLAYLIST_ROWS, self.total),
                p.muted,
                0,
            );
        }
        ass.right(
            Rect(right - 140, top - 25, 140, 22),
            16,
            lang.tr("CLIPS"),
            p.muted,
            0,
        );

        let name_x = x + 55;
        let count_width = 148;
        let name_width = right - count_width - 12 - name_x;
        for (i, row) in self.rows.iter().flatten().enumerate() {
            let top = top + i as u32 * PLAYLIST_ROW_STEP;
            let mid = top + PLAYLIST_ROW / 2;
            let focused = i == self.focus;
            ass.rounded_outline(
                Rect(x + 16, top, w - 32, PLAYLIST_ROW),
                11,
                if focused { p.accent_well } else { p.raised },
                0,
                focused.then_some(Stroke(3, p.text)),
            );
            if row.active {
                ass.rounded(Rect(x + 31, mid - 5, 10, 10), 5, p.accent, 0);
            }
            let name_y = mid - if row.playable { 17 } else { 28 };
            const NAME_SIZE: u32 = 25;
            ass.text(
                Rect(name_x, name_y, name_width, 36),
                NAME_SIZE,
                &fit_playlist_row_name(row.name, name_width, NAME_SIZE),
                p.text,
                0,
            );
            if !row.playable {
                ass.fit_text(
                    Rect(name_x, mid + 4, name_width, 26),
                    18,
                    if row.count == 0 {
                        lang.tr("Empty")
                    } else {
                        lang.tr("Unavailable")
                    },
                    p.muted,
                    0,
                );
            }
            ass.right(
                Rect(right - count_width, mid - 15, count_width, 30),
                22,
                &row.count.to_string(),
                p.muted,
                0,
            );
        }

        let selected = self.rows[self.focus].as_ref();
        let show_clips = selected.is_some_and(|row| row.active && row.count > 0);
        let playable = selected.is_some_and(|row| row.playable);
        let action = if show_clips {
            lang.tr("OK  Clips")
        } else if playable {
            lang.tr("OK  Play")
        } else if selected.is_some_and(|row| row.count == 0) {
            lang.tr("Add clips in browser")
        } else {
            lang.tr("No playable clips")
        };
        // Give the action a full line. A translated explanation for an empty
        // or unavailable list can be much longer than the OK shortcut.
        let width = right - left;
        ass.text(
            Rect(left, y + h - 52, width, 25),
            text_size(action, width, 18),
            action,
            if playable || show_clips {
                p.accent
            } else {
                p.muted
            },
            0,
        );
        let browse_width = if self.total > 1 { width / 3 } else { 0 };
        if browse_width != 0 {
            let browse = lang.tr("↑↓  Browse");
            ass.text(
                Rect(left, y + h - 28, browse_width, 24),
                text_size(browse, browse_width, 18),
                browse,
                p.muted,
                0,
            );
        }
        let back = if self.has_queue {
            lang.tr("←  Clips   ·   Back  Close")
        } else {
            lang.tr("Back  Close")
        };
        let back_width = width - browse_width - 8;
        ass.right(
            Rect(right - back_width, y + h - 28, back_width, 24),
            text_size(back, back_width, 18),
            back,
            p.muted,
            0,
        );
        ass
    }
}

#[derive(Clone, Copy)]
struct ChannelPreview<'a> {
    title: &'a str,
    position: (usize, usize),
    until_ms: u64,
}

fn visible_range(lang: Language, start: usize, end: usize, total: usize) -> String {
    lang.fmt(
        "{first}–{last} of {total}",
        &[
            ("first", &(start + 1).to_string()),
            ("last", &end.to_string()),
            ("total", &total.to_string()),
        ],
    )
}

struct CachedChannelPreview {
    title: String,
    position: (usize, usize),
    area: Rect,
    theme: Theme,
    static_len: usize,
    step: usize,
}

impl<'a> ChannelPreview<'a> {
    fn new(tv: &Value, queue: &'a [Value], lang: Language) -> Option<Self> {
        let until_ms = tv["channel_until_ms"].as_u64().filter(|&n| n > 0)?;
        if tv["interacting"] != true {
            return None;
        }
        let index = queue_focus(tv, queue.len())?;
        let title = text(&queue[index], "title").trim();
        Some(Self {
            title: if title.is_empty() {
                lang.tr("Untitled")
            } else {
                title
            },
            position: (index + 1, queue.len()),
            until_ms,
        })
    }

    fn step_at(self, now_ms: u64) -> usize {
        self.until_ms
            .saturating_sub(now_ms)
            .min(CHANNEL_DELAY_MS)
            .div_ceil(CHANNEL_STEP_MS) as usize
    }

    fn draw(self, ass: &mut Ass, area: Rect, p: &Palette, lang: Language) {
        let Rect(x, y, w, _) = area;
        ass.rounded_outline(area, PANEL_RADIUS, p.panel, 0, Some(Stroke(2, p.accent)));
        ass.text(
            Rect(x + 20, y + 11, 220, 22),
            16,
            lang.tr("SELECTED CLIP"),
            p.accent,
            0,
        );
        let (index, count) = self.position;
        ass.right(
            Rect(x + w - 134, y + 10, 114, 24),
            17,
            &format!("{index} / {count}"),
            p.muted,
            0,
        );
        ass.rounded(Rect(x + 22, y + 40, 54, 54), 27, p.rail, 0);
        ass.rounded(Rect(x + 27, y + 45, 44, 44), 22, p.accent_well, 0);
        ass.path(x + 43, y + 57, p.accent, 0, "m 0 0 l 16 10 0 20");
        let title_width = w - 112;
        if prefix(self.title, title_width, 29).0 == self.title.len() {
            ass.text(
                Rect(x + 92, y + 49, title_width, 35),
                29,
                self.title,
                p.text,
                0,
            );
        } else {
            ass.paragraph(
                Rect(x + 92, y + 39, title_width, 56),
                23,
                28,
                self.title,
                p.text,
                0,
            );
        }
        ass.rect(Rect(x + 20, y + 101, w - 40, 1), p.rail, 0);
        ass.right(
            Rect(x + 170, y + 110, w - 188, 21),
            15,
            lang.tr("OK Play · Back Cancel"),
            p.muted,
            0,
        );
    }
}

fn channel_countdown(
    ass: &mut Ass,
    Rect(x, y, _, _): Rect,
    step: usize,
    p: &Palette,
    lang: Language,
) {
    // One point pair per draw tick: fill clockwise from 12 o'clock, then
    // reverse along the inner edge so the play icon remains unobscured.
    static RING: LazyLock<[[(i32, i32); 2]; CHANNEL_STEPS + 1]> = LazyLock::new(|| {
        std::array::from_fn(|i| {
            let (sin, cos) = (std::f64::consts::TAU * i as f64 / CHANNEL_STEPS as f64).sin_cos();
            [27.0, 22.0].map(|r| (27 + (sin * r).round() as i32, 27 - (cos * r).round() as i32))
        })
    });

    let label = if step == 0 {
        Cow::Borrowed(lang.tr("Playing now"))
    } else {
        ass.drawing(x + 22, y + 40, p.accent, 0, None);
        ass.0.push_str("m 27 0 l");
        for [point, _] in &RING[1..=step] {
            let _ = write!(ass.0, " {} {}", point.0, point.1);
        }
        for [_, point] in RING[..=step].iter().rev() {
            let _ = write!(ass.0, " {} {}", point.0, point.1);
        }
        ass.0.push('\n');
        let seconds = (step as u64 * CHANNEL_STEP_MS).div_ceil(1_000);
        lang.fmt("Playing in {count}s", &[("count", &seconds.to_string())])
            .into()
    };
    let width = 145;
    ass.text(
        Rect(x + 20, y + 108, width, 23),
        text_size(&label, width, 18),
        &label,
        p.accent,
        0,
    );
}

// Keep raw inputs in the HUD cache. Resolve addresses only when drawing, not
// while comparing an unchanged view on each player update.
#[derive(Default, PartialEq, Eq)]
struct ControllerLink<S> {
    advertised: S,
    listen: S,
}

impl<S> ControllerLink<S> {
    fn map_text<'a, T>(&'a self, f: impl Fn(&'a S) -> T) -> ControllerLink<T> {
        ControllerLink {
            advertised: f(&self.advertised),
            listen: f(&self.listen),
        }
    }
}

impl<'a> ControllerLink<&'a str> {
    fn new(state: &'a Value) -> Self {
        Self {
            advertised: text(state, "base_url"),
            listen: text(state, "controller_listen"),
        }
    }

    fn address(&self) -> ControllerAddress<'a> {
        let local_name = self
            .advertised
            .split_once("://")
            .and_then(|(_, authority)| authority.rsplit_once(':'))
            .is_some_and(|(host, _)| {
                let host = host.trim_matches(['[', ']']).trim_end_matches('.');
                host.rsplit('.')
                    .next()
                    .is_some_and(|label| label.eq_ignore_ascii_case("localhost"))
                    || host
                        .parse::<IpAddr>()
                        .is_ok_and(|ip| ip.to_canonical().is_loopback())
            });
        if let Ok(listen) = self.listen.parse::<SocketAddr>() {
            let local = listen.ip().to_canonical().is_loopback();
            if local || local_name || self.advertised.is_empty() {
                return ControllerAddress {
                    url: format!("http://{}", self.listen).into(),
                    local,
                };
            }
        }
        ControllerAddress {
            url: self.advertised.into(),
            local: local_name,
        }
    }
}

struct ControllerAddress<'a> {
    url: Cow<'a, str>,
    local: bool,
}

impl ControllerAddress<'_> {
    fn qr_url(&self) -> &str {
        if self.local { "" } else { &self.url }
    }

    fn heading(&self, lang: Language) -> &'static str {
        if self.local {
            lang.tr("Local access only")
        } else if self.url.is_empty() {
            lang.tr("Open the controller")
        } else {
            lang.tr("Connect your phone")
        }
    }

    fn instructions(&self, has_qr: bool, lang: Language) -> &'static str {
        if self.local {
            lang.tr("Open this address in a browser on the LineUp device, not on your phone.")
        } else if self.url.is_empty() {
            lang.tr("Waiting for a network address.")
        } else if has_qr {
            lang.tr("On the same network, scan the code or open this address.")
        } else {
            lang.tr("Open this address on a phone on the same network.")
        }
    }
}

#[derive(Default)]
struct ConnectionQr {
    url: String,
    layout: (u32, u32, u32),
    drawing: Ass,
}

impl ConnectionQr {
    fn draw(&mut self, ass: &mut Ass, url: &str, (x, y): (u32, u32), module: u32) -> bool {
        let layout = (x, y, module);
        let changed_url = self.url != url;
        if changed_url || self.layout != layout || self.drawing.1 != ass.1 {
            if changed_url {
                url.clone_into(&mut self.url);
            }
            self.layout = layout;
            self.drawing.0.clear();
            self.drawing.1 = ass.1;
            if let Some(code) = qr::encode(url.as_bytes()) {
                let quiet = 4 * module;
                let size = code.len() as u32 * module + quiet * 2;
                self.drawing
                    .rect(Rect(x, y, size, size), [255, 255, 255], 0);
                self.drawing.drawing(x + quiet, y + quiet, [0; 3], 0, None);
                for (y, row) in code.iter().enumerate() {
                    let mut x = 0;
                    while x < row.len() {
                        if !row[x] {
                            x += 1;
                            continue;
                        }
                        let start = x;
                        while x < row.len() && row[x] {
                            x += 1;
                        }
                        let (l, r) = (start as u32 * module, x as u32 * module);
                        let t = y as u32 * module;
                        let b = t + module;
                        let _ = write!(self.drawing.0, "m {l} {t} l {r} {t} {r} {b} {l} {b} ");
                    }
                }
                self.drawing.0.push('\n');
            }
        }
        ass.0.push_str(&self.drawing.0);
        !self.drawing.0.is_empty()
    }
}

fn pairing(
    ass: &mut Ass,
    link: &ControllerLink<&str>,
    qr: &mut ConnectionQr,
    p: &Palette,
    lang: Language,
) {
    ass.background(p.background);
    let address = link.address();
    let has_qr = qr.draw(ass, address.qr_url(), (124, 155), 10);
    let x = if has_qr { 578 } else { 126 };
    let w = 1154 - x;
    ass.text(
        Rect(x, 159, w, 29),
        22,
        lang.tr("LINEUP  /  CONNECT"),
        p.accent,
        0,
    );
    let heading = address.heading(lang);
    ass.text(
        Rect(x, 196, w, 59),
        text_size(heading, w, 46),
        heading,
        p.text,
        0,
    );
    ass.paragraph(
        Rect(x, 267, w, 81),
        25,
        27,
        address.instructions(has_qr, lang),
        p.muted,
        0,
    );
    if !address.url.is_empty() {
        let (y, h) = if has_qr { (354, 112) } else { (314, 196) };
        ass.rect(Rect(x, y + 14, 3, h - 28), p.outline, 0);
        ass.paragraph(
            Rect(x + 16, y + 14, w - 32, h - 28),
            22,
            28,
            &address.url,
            p.accent,
            0,
        );
    }
    if address.local {
        ass.paragraph(
            Rect(x, 455, w, 56),
            23,
            28,
            lang.tr(PHONE_SETUP),
            p.muted,
            0,
        );
    }
    ass.text(
        Rect(x, 535, w, 28),
        21,
        lang.tr("Back or OK to return"),
        p.muted,
        0,
    );
}

fn lineup_mark(ass: &mut Ass, x: u32, y: u32) {
    // The 48×48 mark from web/lineup.svg, with the capsule ends and play tip
    // expressed as ASS cubic Béziers.
    ass.path(
        x,
        y,
        [0xf3, 0x36, 0x49],
        0,
        "m 5.25 7 l 17.25 7 \
         b 19.321 7 21 8.679 21 10.75 21 12.821 19.321 14.5 17.25 14.5 \
         l 5.25 14.5 b 3.179 14.5 1.5 12.821 1.5 10.75 1.5 8.679 3.179 7 5.25 7 \
         m 9.25 20.25 l 17.25 20.25 \
         b 19.321 20.25 21 21.929 21 24 21 26.071 19.321 27.75 17.25 27.75 \
         l 9.25 27.75 b 7.179 27.75 5.5 26.071 5.5 24 5.5 21.929 7.179 20.25 9.25 20.25 \
         m 13.25 33.5 l 17.25 33.5 \
         b 19.321 33.5 21 35.179 21 37.25 21 39.321 19.321 41 17.25 41 \
         l 13.25 41 b 11.179 41 9.5 39.321 9.5 37.25 9.5 35.179 11.179 33.5 13.25 33.5 \
         m 25.5 7 l 45.5 22.75 b 46.5 23.583 46.5 24.417 45.5 25.25 l 25.5 41",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, BufReader, Lines},
        net::UnixStream,
        process::Command,
    };

    #[test]
    fn still_badge_raster_has_legible_ink_and_antialiased_edges_in_every_run() {
        let runtime = tempfile::tempdir().unwrap();
        let badge = StillBadge::new(
            StillLabel {
                at: 1000,
                paused: true,
                stale: true,
                lang: Language::En,
            },
            61,
            runtime.path(),
        )
        .unwrap();
        let (w, h) = (badge.size.0 as usize, badge.size.1 as usize);
        let bgra = std::fs::read(&badge.path).unwrap();
        assert_eq!(&bgra[..4], &[0; 4]);
        let pixel = |x: usize, y: usize| &bgra[4 * (y * w + x)..][..4];
        let span = |ink: [u8; 4]| {
            let mut columns = (0..w).filter(|&x| (0..h).any(|y| pixel(x, y) == ink.as_slice()));
            (columns.next().unwrap(), columns.next_back().unwrap())
        };
        let (warning_start, warning_end) = span([140, 207, 255, 255]);
        let (clock_start, clock_end) = span([255, 250, 244, 255]);
        let (paused_start, paused_end) = span([224, 210, 192, 255]);
        assert!(
            warning_start < clock_start && clock_end < paused_start && paused_end < warning_end
        );
        for (left, right) in [
            (warning_start, clock_start - 1),
            (clock_start, clock_end),
            (paused_start, paused_end),
            (paused_end + 1, warning_end),
        ] {
            assert!((left..=right).any(|x| (0..h).any(|y| {
                let p = pixel(x, y);
                (236..255).contains(&p[3])
                    && p[0] > 21
                    && p[..3].iter().all(|&channel| channel <= p[3])
            })));
        }
    }

    #[test]
    fn picture_drawer_clips_raw_rows_instead_of_squeezing_the_photo() {
        let dims = (1920, 1080);
        let canvas = Canvas::for_display(dims.into());
        let cutoff = photo_y(PHOTO_DRAWER_Y, dims, canvas);
        let area = photo_area(Layout::Auto, dims, canvas);
        let (Rect(x, y, w, h), rows) = photo_rows(area, (1280, 720), Some(cutoff)).unwrap();
        assert_eq!((x, y, w, h), (0, 0, 1920, 829));
        assert_eq!(rows, 552);
        let area = photo_area(Layout::Frame, dims, canvas);
        assert!(photo_rows(area, (1280, 610), None).unwrap().0.3 > cutoff);
    }

    #[test]
    fn titles_cannot_inject_ass_events_or_drawing_commands() {
        let mut ass = Ass::default();
        ass.text(
            Rect(50, 20, 500, 48),
            32,
            "A{\\p1}\\N\nDialogue: injected",
            Theme::Dark.palette().text,
            0,
        );
        assert_eq!(ass.0.lines().count(), 1);
        let text = ass.0.split_once('}').unwrap().1;
        assert_eq!(text, "A\\{\\\u{2060}p1}\\\u{2060}N Dialogue: injected\n");
    }

    #[test]
    fn idle_screen_keeps_the_focused_queue_item_on_screen() {
        let mut queue: Vec<_> = (0..20)
            .map(|i| json!({"key":i.to_string(),"title":format!("Media {i:02}")}))
            .collect();
        queue.push(json!({"key":"focused","title":"Focused media","channel":"Featured channel"}));
        let state = json!({"tv":{"focus":20},"base_url":"http://192.0.2.1:8080"});
        let mut body = Ass::default();
        let view = View::new(&state, &queue, (WIDTH, HEIGHT).into());
        hud::QueueCard::<_, 8>::new(&view, None).draw(
            &mut body,
            Rect(752, 67, 474, 492),
            Overlay {
                p: Theme::Dark.palette(),
                alpha: 0,
                video: false,
                lang: Language::En,
            },
        );
        assert!(body.0.contains("Focused media"));
        assert!(body.0.contains("Featured channel"));
        assert!(!body.0.contains("Media 00"));
    }

    #[test]
    fn audio_clip_card_shows_the_full_range_even_at_the_queue_limit() {
        let total = library::LIMIT;
        let queue = vec![Value::Null; total];
        for (focus, range) in [
            (84, format!("84–88 of {total}")),
            (total - 1, format!("{}–{total} of {total}", total - 4)),
        ] {
            let state = json!({"tv":{"interacting":true,"focus":focus}});
            let view = View::new(&state, &queue, (WIDTH, HEIGHT).into());
            let mut body = Ass::default();
            hud::QueueCard::<_, 5>::new(&view, None).draw(
                &mut body,
                Rect(828, 183, 398, 310),
                Overlay {
                    p: Theme::Dark.palette(),
                    alpha: 0,
                    video: false,
                    lang: Language::En,
                },
            );
            assert!(body.0.lines().any(|line| line.ends_with(&range)));
        }
    }

    #[test]
    fn invalid_channel_focus_does_not_replace_the_queue() {
        let queue = [json!({"title":"Current"}), json!({"title":" "})];
        let mut tv = json!({"interacting":true,"focus":1,"channel_until_ms":0});
        assert!(ChannelPreview::new(&tv, &queue, Language::En).is_none());
        tv["channel_until_ms"] = json!(2_000);
        let preview = ChannelPreview::new(&tv, &queue, Language::En).unwrap();
        assert_eq!(preview.title, "Untitled");
        assert_eq!(preview.position, (2, 2));
        for focus in [json!(-1), json!(2), Value::Null] {
            tv["focus"] = focus;
            assert!(ChannelPreview::new(&tv, &queue, Language::En).is_none());
        }
    }

    #[test]
    fn progress_accepts_unknown_and_out_of_range_playback_positions() {
        let timeline = |duration| Timeline::for_view(Theme::Dark, Video::Ready, false, duration, 0);
        assert!(timeline(0.0).is_none());
        assert!(timeline(f64::INFINITY).is_none());
        let canvas = Canvas::default();
        let width = |position| timeline(80.0).unwrap().progress(position, canvas).filled;
        assert_eq!(width(-5.0), 0);
        assert_eq!(width(f64::NAN), 0);
        assert_eq!(width(20.0), canvas.0 / 4);
        assert_eq!(width(90.0), canvas.0);
    }

    fn timeline_rects(canvas: Canvas, alpha: u8, rects: &[(Rect, Color)]) -> String {
        let mut ass = Ass::new(canvas);
        for &(rect, color) in rects {
            ass.rect_at(rect, color, alpha);
        }
        ass.0
    }

    #[test]
    fn progress_is_only_a_continuous_accent_and_black_line_at_the_display_edges() {
        for theme in [Theme::Dark, Theme::Light] {
            let timeline = Timeline::for_view(theme, Video::Ready, false, 40.0, 48).unwrap();
            let accent = theme.palette().accent;
            let h = PROGRESS_HEIGHT;
            for dims in [(1280, 720), (640, 480), (2560, 1080)] {
                let canvas = Canvas::for_display(dims.into());
                let w = canvas.0;
                let m = w / 2;
                let black = [0; 3];
                for (position, rects) in [
                    (0.0, &[(Rect(0, 0, w, h), black)][..]),
                    (
                        20.0,
                        &[(Rect(0, 0, m, h), accent), (Rect(m, 0, w - m, h), black)],
                    ),
                    (40.0, &[(Rect(0, 0, w, h), accent)]),
                ] {
                    let ass = timeline.progress(position, canvas).draw(canvas);
                    assert_eq!(ass.0, timeline_rects(canvas, 48, rects));
                }
            }
        }
    }

    #[test]
    fn video_progress_fades_with_the_controls_without_hiding_audio_progress() {
        let timeline =
            |video, audio, fade| Timeline::for_view(Theme::Dark, video, audio, 40.0, fade);
        assert_eq!(timeline(Video::Ready, false, 128).unwrap().alpha, 128);
        assert!(timeline(Video::Ready, false, 255).is_none());
        assert!(timeline(Video::Loading { hint: true }, false, 0).is_none());
        assert!(timeline(Video::None, false, 0).is_none());
        assert_eq!(timeline(Video::None, true, 255).unwrap().alpha, 0);
    }

    #[test]
    fn start_title_expires_by_wall_time_even_after_a_layout_change() {
        let mut title = StartTitle::default();
        let item = json!({"key":"first","title":"A film"});
        let start = Instant::now();
        let layout = ToastLayout {
            canvas: Canvas::default(),
            theme: Theme::Dark,
            lang: Language::En,
        };
        let dark = Some(layout);
        let light = Some(ToastLayout {
            theme: Theme::Light,
            ..layout
        });
        let at = |ms| start + Duration::from_millis(ms);
        assert!(matches!(
            title.update(start, Some(&item), dark),
            TitleUpdate::Draw(_)
        ));
        assert!(matches!(
            title.update(at(1000), Some(&item), dark),
            TitleUpdate::Unchanged
        ));
        assert!(matches!(
            title.update(at(2000), Some(&item), light),
            TitleUpdate::Draw(_)
        ));
        assert!(matches!(
            title.update(at(3000), Some(&item), light),
            TitleUpdate::Hidden
        ));
        // Neither a pause nor a subsequent reload of this entry re-arms it.
        title.update(at(3500), None, None);
        assert!(matches!(
            title.update(at(4000), Some(&item), light),
            TitleUpdate::Hidden
        ));
    }

    #[tokio::test]
    async fn new_clip_title_waits_for_playback_and_yields_to_the_remote() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let mut state = json!({"tv":{"interacting":false,"focus":-1,"control":"toggle"}});
        let active = |key, title| {
            Active::new(json!({"video":"clip.mp4","item":{
                "key":key,"id":"same-video","title":title,"channel":"Studio"
            }}))
        };
        let playback = |status, video| Playback {
            status,
            video,
            duration: 60.,
            volume: 95.,
            sample: false,
            gpu: false,
            settled: status == "playing",
        };
        let dims = (1920, 1080);
        let first = active("a", "First");
        let next = active("b", "Next");
        let streams = StreamInfo::default;
        for (status, video) in [
            ("loading", Video::Loading { hint: false }),
            ("loading", Video::Ready),
            ("paused", Video::Ready),
        ] {
            tv.update(
                &state,
                queue_items(&state),
                Some(&first),
                playback(status, video),
                dims.into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
            assert!(tv.ass[0].0.is_empty());
        }

        let playing = || playback("playing", Video::Ready);
        for clip in [&first, &next] {
            tv.reset_track();
            tv.update(
                &state,
                queue_items(&state),
                Some(clip),
                playing(),
                dims.into(),
                &mut mpv,
                streams,
            )
            .await
            .unwrap();
            let toast = &tv.ass[BODY_LAYER].0;
            assert!(toast.contains(text(&clip.load["item"], "title")));
            assert!(toast.lines().any(|line| line.ends_with("}Now playing")));
            assert!(
                toast
                    .lines()
                    .next()
                    .unwrap()
                    .starts_with(r"{\an7\pos(40,557)")
            );
            assert!(!toast.contains("Studio") && !toast.contains("0:00"));
            assert!(tv.ass[1..].iter().all(|ass| ass.0.is_empty()));
            assert_eq!(tv.caption_pos, 100);
            let before = mpv.serial;
            tv.update(
                &state,
                queue_items(&state),
                Some(clip),
                playing(),
                dims.into(),
                &mut mpv,
                streams,
            )
            .await
            .unwrap();
            assert_eq!(mpv.serial, before);
        }
        assert!(!tv.ass[0].0.contains("First"));

        state["tv"]["interacting"] = json!(true);
        tv.update(
            &state,
            queue_items(&state),
            Some(&next),
            playing(),
            dims.into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        let interactive = &tv.ass[BODY_LAYER].0;
        assert!(interactive.contains("Pause"));
        assert!(!interactive.contains("Now playing"));
        assert_eq!(
            interactive
                .lines()
                .filter(|line| line.ends_with("}Next"))
                .count(),
            1
        );
        state["tv"]["interacting"] = json!(false);
        tv.update(
            &state,
            queue_items(&state),
            Some(&next),
            playing(),
            dims.into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        assert!(tv.ass[0].0.is_empty());
    }

    #[tokio::test]
    async fn a_cold_prepared_title_survives_preroll_and_yields_to_the_remote() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let crate::player::Output::Drm { mode, .. } = &mut mpv.output else {
            unreachable!();
        };
        *mode = Some("1920x1080@59.94".into());
        let mut state = json!({
            "settings":{"tv_language":"fr"},
            "tv":{"interacting":false,"focus":-1,"control":"toggle"},
        });
        let active = Active::new(json!({"video":"clip.mp4","item":{
            "key":"first","title":"Cold clip","channel":"Studio"
        }}));
        tv.prepare_video_overlay(&state, &[], &active.load["item"], true, &mut mpv)
            .await
            .unwrap();
        assert!(tv.ass[BODY_LAYER].0.contains("Cold clip"));
        assert!(tv.ass[BODY_LAYER].0.contains("En cours de lecture"));
        let before = mpv.serial;
        let playback = |status| Playback {
            status,
            video: Video::Ready,
            duration: 60.,
            volume: 95.,
            sample: false,
            gpu: false,
            settled: status == "playing",
        };
        for status in ["loading", "buffering", "playing"] {
            tv.update(
                &state,
                &[],
                Some(&active),
                playback(status),
                (1920, 1080).into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
            assert!(tv.ass[BODY_LAYER].0.contains("Cold clip"));
            assert_eq!(mpv.serial, before);
        }
        state["tv"]["interacting"] = true.into();
        tv.update(
            &state,
            &[],
            Some(&active),
            playback("playing"),
            (1920, 1080).into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[BODY_LAYER].0.contains(Language::Fr.tr("Pause")));
    }

    #[test]
    fn video_title_ellipsizes_in_a_themed_header_below_the_rail() {
        let p = Theme::Light.palette();
        let mut ass = Ass::default();
        video_title(
            &mut ass,
            &"A long title that should not wrap\n".repeat(12),
            Overlay {
                p,
                alpha: 0,
                video: true,
                lang: Language::En,
            },
        );
        let mut lines = ass.0.lines();
        let backdrop = lines.next().unwrap();
        let label = lines.next().unwrap();
        assert!(lines.next().is_none());
        let (x, y) = drawing_position(backdrop);
        assert_eq!(
            (x, y),
            (panel::linux(30.0) as i32, panel::linux(16.0) as i32)
        );
        assert!(y > PROGRESS_HEIGHT as i32);
        assert!(y + panel::linux(36.0) as i32 <= CHANNEL_VIDEO.1 as i32);
        assert!(backdrop.contains(r"\alpha&H1F&"));
        assert!(label.contains(&format!(r"\fs{}", panel::linux(20.0))));
        assert!(label.ends_with('…'));
        let [r, g, b] = p.panel;
        assert_eq!(fill_color(backdrop), format!("&H{b:02X}{g:02X}{r:02X}&"));
        let [r, g, b] = p.text;
        assert_eq!(fill_color(label), format!("&H{b:02X}{g:02X}{r:02X}&"));
    }

    #[test]
    fn video_panel_reserves_details_action_and_clock_on_one_line() {
        let mut ass = Ass::default();
        let overlay = Overlay {
            p: Theme::Dark.palette(),
            alpha: 0,
            video: true,
            lang: Language::Es,
        };
        let focus = "An especially long notice on the focused audio control";
        let tv = json!({"focus": -1, "control": "audio_track", "track_notice":focus});
        let streams = StreamInfo {
            resolution: "3840×2160".into(),
            frame_rate: "59.94 fps".into(),
            dynamic_range: "HDR",
            audio: "English studio commentary and audio description".into(),
            subtitles: overlay.lang.tr("Off").into(),
        };
        VideoPanel {
            warning: "This intentionally long playback warning competes with the audio label for space",
            status: "Opening…",
            buttons: Buttons::new(&tv, "loading", ControlRow::Video, Mode::Audio, true, false),
        }
        .draw(&mut ass, &streams, overlay);
        panel_clock(&mut ass, PlaybackTime::new(20.0, 40.0), overlay);
        let line = |text: &str| {
            ass.0
                .lines()
                .find(|line| line.rsplit_once('}').is_some_and(|(_, tail)| tail == text))
                .unwrap()
        };
        let prefix_line = |prefix: &str| {
            ass.0
                .lines()
                .find(|line| {
                    line.rsplit_once('}')
                        .is_some_and(|(_, tail)| tail.starts_with(prefix))
                })
                .unwrap()
        };
        let action = prefix_line("An especially long notice");
        let clock = line("0:20  /  0:40");
        assert!(action.starts_with(r"{\an9") && clock.starts_with(r"{\an9"));
        assert_ne!(fill_color(action), fill_color(clock));
        let audio = prefix_line("Eng");
        let warning = prefix_line("T");
        assert!(audio.ends_with('…') && warning.ends_with('…'));
        let labels = [
            line("3840×2160"),
            line("59.94 fps"),
            line("HDR"),
            audio,
            line(overlay.lang.tr("Off")),
            line("Opening…"),
            warning,
            action,
            clock,
        ];
        assert_video_line(labels, ass.1);
        assert_eq!(drawing_position(clock).0, PANEL_RIGHT as i32);
    }

    fn assert_video_line<'a>(lines: impl IntoIterator<Item = &'a str>, canvas: Canvas) {
        let (panel_left, baseline) = canvas.position(PANEL_LEFT, VIDEO_BASELINE);
        let panel_right = canvas.position(PANEL_RIGHT, 0).0;
        let mut previous_right = panel_left;
        for line in lines {
            let (_, clip) = line.split_once(r"\clip(").unwrap();
            let (clip, _) = clip.split_once(')').unwrap();
            let values: Vec<_> = clip
                .split(',')
                .map(|value| value.parse::<u32>().unwrap())
                .collect();
            let [left, top, right, bottom] = values[..] else {
                panic!("unexpected clip: {clip}");
            };
            assert!(left >= previous_right && left < right && right <= panel_right);
            assert!(top < baseline && bottom == baseline + 8, "{line}");
            previous_right = right;
        }
    }

    async fn tv_with_ipc(yu12: bool) -> (tempfile::TempDir, Tv, Mpv, Lines<BufReader<UnixStream>>) {
        let runtime = tempfile::tempdir().unwrap();
        let cache = crate::cache::Cache::open(runtime.path().join("cache"))
            .await
            .unwrap();
        let tv = Tv::new(runtime.path().into(), "mpv".into(), cache);
        let (ipc, peer) = UnixStream::pair().unwrap();
        let (reader, writer) = ipc.into_split();
        let messages = BufReader::new(peer).lines();
        let mpv = Mpv {
            child: Command::new("true").kill_on_drop(true).spawn().unwrap(),
            dir: tempfile::tempdir_in(runtime.path()).unwrap(),
            reader: BufReader::new(reader).lines(),
            writer,
            started: Instant::now(),
            output: super::super::Output::Drm {
                device: None,
                connector: None,
                optimized: true,
                mode: None,
                yu12,
            },
            serial: 0,
            audio_device: "auto".into(),
            audio_fallback: super::super::AudioFallback::Off,
            null_audio: false,
            volume: 100.0,
            prefetch_guard: false,
            staged: None,
            entry: None,
            stateful: false,
            decoder_release: None,
            window_requested: Some(Instant::now()),
        };
        (runtime, tv, mpv, messages)
    }

    fn idle_playback() -> Playback {
        Playback {
            status: "idle",
            video: Video::None,
            duration: 0.0,
            volume: 95.0,
            gpu: false,
            sample: false,
            settled: false,
        }
    }

    fn audio_playback() -> Playback {
        Playback {
            status: "playing",
            duration: 40.0,
            settled: true,
            ..idle_playback()
        }
    }

    #[tokio::test]
    async fn idle_reuses_drawings_but_tracks_focus_qr_theme_and_detach() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(false).await;
        let mut state = json!({
            "base_url":"http://192.0.2.1:8080",
            "current":"k1",
            "settings":{"dim_seconds":0},
            "tv":{"interacting":true,"focus":-1,"control":"toggle"},
        });
        let mut queue: Vec<_> = (0..20)
            .map(|i| json!({"key":format!("k{i}"),"title":format!("Clip {i}")}))
            .collect();
        let dims = (1280, 720);

        tv.update(
            &state,
            &queue,
            None,
            idle_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[BODY_LAYER].0.contains("http://192.0.2.1:8080"));
        let built = ASS_EVENTS_BUILT.with(std::cell::Cell::get);
        let sent = mpv.serial;
        queue[0]["view_count"] = json!(12);
        queue[19]["title"] = json!("New end of queue");
        for _ in 0..3 {
            tv.update(
                &state,
                &queue,
                None,
                idle_playback(),
                dims.into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
        }
        // Checking IPC alone would miss rebuilding identical ASS and dropping it.
        assert_eq!(ASS_EVENTS_BUILT.with(std::cell::Cell::get), built);
        assert_eq!(mpv.serial, sent);

        let landing = tv.ass[BODY_LAYER].0.clone();
        state["client_count"] = json!(3);
        tv.update(
            &state,
            &queue,
            None,
            idle_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert_ne!(tv.ass[BODY_LAYER].0, landing);
        assert!(
            tv.ass[BODY_LAYER]
                .0
                .lines()
                .any(|line| line.ends_with("}3"))
        );

        state["tv"]["focus"] = json!(19);
        state["base_url"] = json!("http://192.0.2.2:8080");
        tv.update(
            &state,
            &queue,
            None,
            idle_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[BODY_LAYER].0.contains("New end of queue"));
        assert!(tv.ass[BODY_LAYER].0.contains("http://192.0.2.2:8080"));
        assert_eq!(tv.qr.url, "http://192.0.2.2:8080");

        let dark_color = tv.ass[BODY_LAYER].0.lines().next().unwrap().to_owned();
        state["settings"]["tv_theme"] = json!("light");
        tv.update(
            &state,
            &queue,
            None,
            idle_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert_ne!(tv.ass[BODY_LAYER].0.lines().next().unwrap(), dark_color);
        let sent = mpv.serial;
        tv.detach();
        tv.update(
            &state,
            &queue,
            None,
            idle_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(mpv.serial > sent);
        assert!(tv.ass[BODY_LAYER].0.contains("New end of queue"));
    }

    #[tokio::test]
    async fn ordinary_audio_reuses_static_drawings_and_picks_up_artwork_and_metadata() {
        let (runtime, mut tv, mut mpv, _messages) = tv_with_ipc(false).await;
        let state = json!({"current":"song","settings":{"scenes":"artwork","dim_seconds":0}});
        let mut active = Active::new(
            json!({"audio":"song.ogg","item":{"key":"song","title":"A song","channel":"The artist","thumbnail":"art"}}),
        );
        let mut queue = [json!({"key":"song","title":"A song","view_count":12})];
        let dims = (1280, 720);
        let streams = || StreamInfo {
            audio: "Stereo".into(),
            ..StreamInfo::default()
        };
        // Drive the completion of an artwork request without a network or worker race.
        tv.art_url = "art".into();
        tv.update(
            &state,
            &queue,
            Some(&active),
            audio_playback(),
            dims.into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        let initial_events = ASS_EVENTS_BUILT.with(std::cell::Cell::get);
        let sent = mpv.serial;
        assert!(tv.ass[BODY_LAYER].0.contains("12 views"));
        let transport = &tv.ass[TRANSPORT_LAYER].0;
        assert!(transport.contains("Stereo") && transport.contains("The artist"));
        assert!(!transport.contains("A song"));

        tv.update(
            &state,
            &queue,
            Some(&active),
            audio_playback(),
            dims.into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        assert_eq!(ASS_EVENTS_BUILT.with(std::cell::Cell::get), initial_events);
        assert_eq!(mpv.serial, sent);

        active.position = 2.0;
        tv.update(
            &state,
            &queue,
            Some(&active),
            audio_playback(),
            dims.into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        assert!(tv.ass[PROGRESS_LAYER].0.contains("0:02  /  0:40"));
        assert!(tv.ass[BODY_LAYER].0.contains("A song"));
        let added = ASS_EVENTS_BUILT.with(std::cell::Cell::get) - initial_events;
        assert!(
            added < initial_events,
            "a clock tick should not rebuild the gallery or transport"
        );

        let mut art = tempfile::NamedTempFile::new_in(runtime.path()).unwrap();
        art.write_all(&[0, 0, 0, 255]).unwrap();
        tv.art = Some(Arc::new(Picture {
            path: art.into_temp_path(),
            width: 1,
            height: 1,
        }));
        queue[0]["view_count"] = json!(25);
        tv.update(
            &state,
            &queue,
            Some(&active),
            audio_playback(),
            dims.into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        let image_rect = tv.images[0].as_ref().unwrap().pixels;
        assert!(!tv.ass[BODY_LAYER].0.contains("No artwork available"));
        assert!(tv.ass[BODY_LAYER].0.contains("25 views"));

        let built = ASS_EVENTS_BUILT.with(std::cell::Cell::get);
        tv.update(
            &state,
            &queue,
            Some(&active),
            audio_playback(),
            (1920, 1080).into(),
            &mut mpv,
            streams,
        )
        .await
        .unwrap();
        assert!(tv.images[0].as_ref().unwrap().pixels != image_rect);
        assert_eq!(
            ASS_EVENTS_BUILT.with(std::cell::Cell::get),
            built,
            "same canvas, new bitmap geometry"
        );

        // mpv's bitmap overlays would cover a centered ASS menu, even if the
        // new drawer event was submitted after the artwork.
        let mut picker = state.clone();
        picker["tv"] = picker_state();
        for (view, open) in [(&picker, true), (&state, false)] {
            tv.update(
                view,
                &queue,
                Some(&active),
                audio_playback(),
                dims.into(),
                &mut mpv,
                streams,
            )
            .await
            .unwrap();
            assert_eq!(tv.images[0].is_none(), open);
            assert_eq!(tv.ass[PLAYLIST_LAYER].0.contains("Evening"), open);
            assert_eq!(tv.ass[BODY_LAYER].0.contains("A song"), !open);
        }
    }

    #[tokio::test]
    async fn failed_audio_clock_submit_is_retried() {
        let (_runtime, mut tv, mut mpv, messages) = tv_with_ipc(false).await;
        let state = json!({"settings":{"scenes":"artwork","dim_seconds":0}});
        let mut active = Active::new(json!({"audio":"song.ogg","item":{"title":"A song"}}));
        let dims = (1280, 720);
        tv.update(
            &state,
            &[],
            Some(&active),
            audio_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        drop(messages);

        active.position = 7.0;
        assert!(
            tv.update(
                &state,
                &[],
                Some(&active),
                audio_playback(),
                dims.into(),
                &mut mpv,
                StreamInfo::default
            )
            .await
            .is_err()
        );

        let (_replacement, _, mut mpv, mut messages) = tv_with_ipc(false).await;
        tv.update(
            &state,
            &[],
            Some(&active),
            audio_playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let message: Value =
            serde_json::from_str(&messages.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(message["command"]["id"], PROGRESS_LAYER);
        let data = message["command"]["data"].as_str().unwrap();
        assert!(data.contains("0:07  /  0:40"));
        assert!(!data.contains("A song"));
    }

    fn picker_state() -> Value {
        json!({
            "interacting":true, "focus":-1, "control":"playlists",
            "playlist_focus":0, "playlist_name":"Queue",
            "playlists":[
                {"name":"Queue","count":0,"active":true,"playable":false},
                {"name":"Evening","count":11,"active":false,"playable":true},
                {"name":"Empty list","count":0,"active":false,"playable":false},
                {"name":"Sunday","count":1,"active":false,"playable":true},
                {"name":"Travel","count":2,"active":false,"playable":true},
                {"name":"Hallway","count":24,"active":false,"playable":true},
                {"name":"Offline","count":3,"active":false,"playable":false},
                {"name":"Nights","count":42,"active":false,"playable":true},
            ]
        })
    }

    #[test]
    fn playlist_picker_scrolls_without_confusing_the_cursor_with_the_active_list() {
        fn view(tv: &Value) -> PlaylistPicker<&str> {
            PlaylistWindow::new(tv)
                .unwrap()
                .view(Canvas::default(), Theme::Light, true)
        }

        let draw = |tv: &Value| view(tv).draw(Language::En).0;
        let mut tv = picker_state();
        tv["playlist_focus"] = json!(1);
        let picker = view(&tv);
        let Rect(x, y, _, _) = picker.area;
        let head = picker.draw(Language::En).0;
        assert!(head.contains("1–6 of 8"));
        assert!(head.lines().any(|line| line.ends_with("}CLIPS")));
        assert!(head.contains("Evening") && head.contains("OK  Play"));
        assert!(head.lines().any(|line| line.ends_with("}11")));
        let top = y + PLAYLIST_TOP;
        let dot = format!(r"\pos({},{})", x + 31, top + PLAYLIST_ROW / 2 - 5);
        let focus = format!(r"\pos({},{})", x + 16, top + PLAYLIST_ROW_STEP);
        let ring = head
            .lines()
            .find(|line| line.contains(r"\bord3\") && line.contains(r"\p1}"))
            .unwrap();
        assert!(ring.contains(&focus));
        assert!(
            head.lines()
                .any(|line| line.contains(&dot) && line.contains(r"\p1}"))
        );
        assert!(head.lines().any(|line| line.ends_with("}Empty")));
        assert!(!head.contains("Nights"));

        tv["playlist_focus"] = json!(0);
        tv["playlists"][0]["count"] = json!(crate::library::LIMIT);
        tv["playlists"][0]["playable"] = json!(true);
        let current = draw(&tv);
        assert!(current.contains("OK  Clips"));
        assert!(
            current
                .lines()
                .any(|line| line.ends_with(&format!("}}{}", crate::library::LIMIT)))
        );

        tv["playlist_focus"] = json!(6);
        let tail = draw(&tv);
        assert!(tail.contains("3–8 of 8") && tail.contains("Nights"));
        assert!(tail.contains("Offline") && tail.contains("Unavailable"));
        assert!(tail.contains("No playable clips") && tail.contains("Back  Close"));
        assert!(!tail.contains(&dot));
        assert!(!tail.contains("Queue") && !tail.contains("Evening") && !tail.contains("OK  Play"));
    }

    #[tokio::test]
    async fn changing_osd_language_refreshes_an_open_picker_and_the_focused_language_control() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let mut state = json!({"settings":{"tv_language":"en"},"tv":picker_state()});
        async fn update(tv: &mut Tv, mpv: &mut Mpv, state: &Value) {
            tv.update(
                state,
                &[],
                None,
                idle_playback(),
                (WIDTH, HEIGHT).into(),
                mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
        }

        update(&mut tv, &mut mpv, &state).await;
        assert!(
            tv.ass[PLAYLIST_LAYER]
                .0
                .lines()
                .any(|line| line.ends_with("}Playlists"))
        );

        state["settings"]["tv_language"] = json!("fr");
        update(&mut tv, &mut mpv, &state).await;
        let ass = &tv.ass[PLAYLIST_LAYER].0;
        assert!(ass.lines().any(|line| line.ends_with("}Listes de lecture")));
        assert!(ass.lines().any(|line| line.ends_with("}Queue")));
        let serial = mpv.serial;
        update(&mut tv, &mut mpv, &state).await;
        assert_eq!(mpv.serial, serial);

        state["tv"]["control"] = json!("language");
        update(&mut tv, &mut mpv, &state).await;
        assert!(tv.ass[TRANSPORT_LAYER].0.contains(Language::Fr.name()));

        state["settings"]["tv_language"] = json!("en");
        update(&mut tv, &mut mpv, &state).await;
        assert!(tv.ass[TRANSPORT_LAYER].0.contains(Language::En.name()));
        assert!(!tv.ass[TRANSPORT_LAYER].0.contains(Language::Fr.name()));
    }

    #[test]
    fn playlist_picker_keeps_distinguishing_suffixes_visible() {
        let tv = json!({
            "interacting":true, "control":"playlists", "playlist_focus":1,
            "playlists":[
                {"name":"Music collection 01","count":12,"playable":true},
                {"name":"Music collection 02","count":12,"playable":true},
                {"name":"Music collection with a very long common prefix Cafe\u{0301} 01",
                 "count":crate::library::LIMIT,"active":true,"playable":true},
                {"name":"Music collection with a very long common prefix Cafe\u{0301} 02",
                 "count":12,"playable":true}
            ]
        });
        let picker = PlaylistWindow::new(&tv)
            .unwrap()
            .view(Canvas::default(), Theme::Dark, true)
            .draw(Language::En);
        let labels = picker
            .0
            .lines()
            .filter_map(|line| line.split_once('}').map(|(_, label)| label));
        for full in ["Music collection 01", "Music collection 02"] {
            assert!(labels.clone().any(|label| label == full));
        }
        for suffix in ["e\u{0301} 01", "e\u{0301} 02"] {
            assert!(labels.clone().any(|label| {
                label.starts_with("Music") && label.contains('…') && label.ends_with(suffix)
            }));
        }
        let count = crate::library::LIMIT.to_string();
        assert!(labels.clone().any(|label| label == count));
    }

    #[test]
    fn playlist_picker_stays_centered_as_its_visible_rows_change() {
        let mut tv = picker_state();
        let area = |tv: &Value| {
            PlaylistWindow::new(tv)
                .unwrap()
                .view(Canvas::default(), Theme::Dark, false)
                .area
        };
        let full = area(&tv);
        tv["playlists"].as_array_mut().unwrap().truncate(1);
        let single = area(&tv);
        assert!(single.3 < full.3);
        for Rect(x, y, w, h) in [full, single] {
            assert_eq!(2 * x + w, WIDTH);
            assert!((2 * y + h).abs_diff(HEIGHT) <= 1);
        }
        let picker = PlaylistWindow::new(&tv)
            .unwrap()
            .view(Canvas::default(), Theme::Dark, false)
            .draw(Language::En);
        assert!(picker.0.contains("Add clips in browser"));
        assert!(!picker.0.contains("Browse"));
        assert!(picker.0.contains("Back  Close"));
    }

    #[tokio::test]
    async fn video_playlist_picker_hides_the_playback_panel_and_restores_it_on_close() {
        for (yu12, status) in [(true, "playing"), (true, "paused"), (false, "playing")] {
            let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(yu12).await;
            let mut active =
                Active::new(json!({"video":"test.mp4","item":{"title":"Current video"}}));
            active.position = 10.0;
            let playback = || Playback {
                status,
                video: Video::Ready,
                duration: 40.0,
                volume: 95.0,
                sample: false,
                gpu: false,
                settled: true,
            };
            let streams = || StreamInfo {
                resolution: "1920×1080".into(),
                ..StreamInfo::default()
            };
            let mut state = json!({"queue":[{"title":"Another video"}],"tv":picker_state()});
            let dims = (1920, 1080);
            let transport = if yu12 { BODY_LAYER } else { TRANSPORT_LAYER };

            tv.update(
                &state,
                queue_items(&state),
                Some(&active),
                playback(),
                dims.into(),
                &mut mpv,
                streams,
            )
            .await
            .unwrap();
            let body = &tv.ass[BODY_LAYER].0;
            assert!(!body.contains("Current video") && !body.contains("0:10  /  0:40"));
            assert!(tv.ass[TRANSPORT_LAYER].0.is_empty());
            let progress = if yu12 { BODY_LAYER } else { PROGRESS_LAYER };
            assert!(tv.ass[progress].0.contains(r"\pos(0,0)"));
            assert!(tv.ass[PLAYLIST_LAYER].0.contains("Back  Close"));
            assert_eq!(tv.caption_pos, 100, "captions can stay below the picker");

            state["tv"]["playlist_focus"] = Value::Null;
            tv.update(
                &state,
                queue_items(&state),
                Some(&active),
                playback(),
                dims.into(),
                &mut mpv,
                streams,
            )
            .await
            .unwrap();
            assert!(tv.ass[PLAYLIST_LAYER].0.is_empty());
            let body = &tv.ass[BODY_LAYER].0;
            assert!(body.contains("Current video"));
            assert!(body.contains("0:10  /  0:40"));
            assert!(tv.ass[transport].0.contains("1920×1080"));
            assert!(tv.ass[transport].0.contains("Playlists"));
            let canvas = Canvas::for_display(dims.into());
            assert_eq!(
                tv.caption_pos,
                canvas.position(0, VIDEO_CAPTION_Y).1 * 100 / canvas.1
            );
        }
    }

    #[tokio::test]
    async fn video_quality_picker_keeps_the_focused_resolution_during_replacement() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let mut active = Active::new(json!({"video":"test.mp4","item":{"title":"Current video"}}));
        active.position = 10.0;
        let playback = |video, status| Playback {
            status,
            video,
            duration: 40.0,
            volume: 95.0,
            sample: false,
            gpu: false,
            settled: true,
        };
        let mut state = json!({"tv": {
            "focus": -1, "interacting":true, "control":"video_quality",
            "quality_available":true, "quality_heights":[2160,1440,1080,720,480,360,240],
            "quality_focus":7, "quality_selected":0
        }});
        for (video, status) in [
            (Video::Ready, "playing"),
            (Video::Loading { hint: false }, "loading"),
            (Video::Ready, "playing"),
        ] {
            tv.update(
                &state,
                &[],
                Some(&active),
                playback(video, status),
                (1920, 1080).into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
            let drawer = &tv.ass[PLAYLIST_LAYER].0;
            assert!(drawer.contains("Video quality") && drawer.contains("360p"));
            assert!(!drawer.contains("Auto · Resolution"));
            assert!(!tv.ass[BODY_LAYER].0.contains("Current video"));
        }
        state["tv"]["quality_focus"] = Value::Null;
        tv.update(
            &state,
            &[],
            Some(&active),
            playback(Video::Ready, "playing"),
            (1920, 1080).into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[PLAYLIST_LAYER].0.is_empty());
        assert!(tv.ass[BODY_LAYER].0.contains("Video quality"));
    }

    #[tokio::test]
    async fn idle_with_an_empty_queue_offers_the_picker_and_restores_transport_on_close() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let playback = || Playback {
            status: "idle",
            video: Video::None,
            duration: 0.0,
            volume: 95.0,
            gpu: false,
            sample: false,
            settled: false,
        };
        let mut state = json!({
            "queue":[],
            "tv":{"interacting":true,"focus":-1,"control":"playlists","playlist_name":"Queue"}
        });
        let dims = (1280, 720);

        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[0].0.contains("No clips yet"));
        assert!(tv.ass[0].0.contains("Add a clip in the browser."));
        assert!(tv.ass[1].0.contains("OK  Playlists"));
        assert!(tv.ass[PLAYLIST_LAYER].0.is_empty());

        state["tv"] = picker_state();
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let picker = &tv.ass[PLAYLIST_LAYER].0;
        assert!(picker.contains("Evening") && picker.contains("Add clips in browser"));
        assert!(!picker.contains("←  Clips"));
        assert!(tv.ass[TRANSPORT_LAYER].0.is_empty());
        assert!(!tv.ass[BODY_LAYER].0.contains("LineUp"));
        assert!(!tv.ass[BODY_LAYER].0.contains("No clips yet"));

        let built = ASS_EVENTS_BUILT.with(std::cell::Cell::get);
        state["tv"]["playlists"][7]["name"] = json!("Renamed off-screen");
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert_eq!(ASS_EVENTS_BUILT.with(std::cell::Cell::get), built);

        state["tv"]["playlists"][1]["name"] = json!("Renamed visible");
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[PLAYLIST_LAYER].0.contains("Renamed visible"));

        state["tv"]["playlist_focus"] = Value::Null;
        state["tv"]["playlists"] = Value::Null;
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[PLAYLIST_LAYER].0.is_empty());
        assert!(tv.ass[BODY_LAYER].0.contains("No clips yet"));
        assert!(tv.ass[TRANSPORT_LAYER].0.contains("OK  Playlists"));
    }

    #[tokio::test]
    async fn yu12_clock_and_focus_updates_keep_the_menu_atomic() {
        let (_runtime, mut tv, mut mpv, mut messages) = tv_with_ipc(true).await;
        let mut active = Active::new(json!({"video":"test.mp4","item":{"title":"Current video"}}));
        let mut state = json!({
            "queue":[{"title":"Another video"}],
            "tv":{"interacting":true,"focus":-1,"control":"toggle","subtitle_track":true}
        });
        let playback = || Playback {
            status: "playing",
            video: Video::Ready,
            duration: 40.0,
            volume: 95.0,
            sample: false,
            gpu: false,
            settled: true,
        };
        let dims = (1920, 1080);
        active.position = 10.1;
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let before = mpv.serial;
        for _ in 0..before {
            messages.next_line().await.unwrap().unwrap();
        }

        active.position = 10.9;
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert_eq!(mpv.serial, before, "don't repaint a subsecond clock change");

        for (position, focus, time, action) in [
            (11.1, "toggle", "0:11  /  0:40", "Pause"),
            (11.2, "subtitle_track", "0:11  /  0:40", "Updating tracks…"),
        ] {
            active.position = position;
            state["tv"]["control"] = json!(focus);
            state["tv"]["track_notice"] = json!("Updating tracks…");
            let before = mpv.serial;
            tv.update(
                &state,
                queue_items(&state),
                Some(&active),
                playback(),
                dims.into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
            assert_eq!(mpv.serial - before, 1, "don't submit partial menu frames");
            let line = messages.next_line().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(&line).unwrap();
            let ass = command["command"]["data"].as_str().unwrap();
            assert!(ass.contains("Current video"));
            assert!(!ass.contains("↓  Clips") && !ass.contains("95%"));
            assert!(ass.lines().any(|line| line.ends_with(time)));
            assert!(ass.lines().any(|line| line.ends_with(action)));
        }

        state["tv"] = picker_state();
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[PLAYLIST_LAYER].0.contains("Add clips in browser"));
        let before = mpv.serial;

        // A cursor move is not a change to the cached base HUD.
        state["tv"]["playlist_focus"] = json!(1);
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert_eq!(mpv.serial, before + 1);
        assert!(tv.ass[PLAYLIST_LAYER].0.contains("OK  Play"));

        // An identical model and subsecond clock change submit neither layer.
        active.position = 11.9;
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert_eq!(mpv.serial, before + 1);
    }

    #[tokio::test]
    async fn channel_countdown_animates_without_resubmitting_the_yu12_video_hud() {
        let (_runtime, mut tv, mut mpv, mut messages) = tv_with_ipc(true).await;
        let active = Active::new(json!({"video":"test.mp4","item":{"title":"Current video"}}));
        let playback = || Playback {
            status: "playing",
            video: Video::Ready,
            duration: 40.0,
            volume: 95.0,
            sample: false,
            gpu: false,
            settled: true,
        };
        let mut state = json!({
            "queue":[{"title":"Seaside"},{"title":"Night ferry"}],
            "tv":{"interacting":true,"focus":0,"channel_until_ms":u64::MAX},
        });
        let dims = (1920, 1080);
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let initial = tv.ass[CHANNEL_LAYER].0.clone();
        assert!(initial.contains("Seaside") && initial.contains("Playing in 2s"));
        assert!(!tv.ass[0].0.contains("Seaside"));
        for _ in 0..mpv.serial {
            messages.next_line().await.unwrap().unwrap();
        }

        let preview = ChannelPreview::new(&state["tv"], queue_items(&state), Language::En).unwrap();
        let mut previous = initial;
        for (elapsed, label) in [
            (500, "Playing in 2s"),
            (1_000, "Playing in 1s"),
            (2_000, "Playing now"),
        ] {
            let before = mpv.serial;
            let now = u64::MAX - CHANNEL_DELAY_MS + elapsed;
            let canvas = Canvas::for_display(dims.into());
            tv.set_channel_preview(preview, CHANNEL_VIDEO, canvas, Theme::Dark, now, &mut mpv)
                .await
                .unwrap();
            assert_eq!(mpv.serial - before, 1, "only submit the channel overlay");
            let line = messages.next_line().await.unwrap().unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            let command = &message["command"];
            assert_eq!(command["id"], CHANNEL_LAYER);
            let data = command["data"].as_str().unwrap();
            assert!(data.contains("Seaside") && data.contains(label));
            assert_ne!(
                data, previous,
                "the ring drains even within the same second"
            );
            previous.clear();
            previous.push_str(data);

            tv.set_channel_preview(
                preview,
                CHANNEL_VIDEO,
                canvas,
                Theme::Dark,
                now.saturating_add(1),
                &mut mpv,
            )
            .await
            .unwrap();
            assert_eq!(
                mpv.serial - before,
                1,
                "no repaint in the same countdown step"
            );
        }

        state["tv"]["focus"] = json!(1);
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let ass = &tv.ass[CHANNEL_LAYER].0;
        assert!(ass.contains("Night ferry") && ass.contains("Playing in 2s"));
        assert!(!ass.contains("Seaside"));

        state["tv"]["channel_until_ms"] = Value::Null;
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[CHANNEL_LAYER].0.is_empty());
        assert!(
            tv.ass[0].0.contains("Night ferry"),
            "ordinary queue focus is restored"
        );
    }

    #[tokio::test]
    async fn live_hud_has_no_clock_seek_buttons_or_progress_even_with_a_duration() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let endpoint = "rtsp://user:secret@example.test/camera";
        let item = json!({
            "key":"camera", "id":"live-abcd", "provider":"live", "channel":"RTSP",
            "title":"Front camera", "duration":90, "thumbnail":endpoint,
        });
        let mut state = json!({
            "current":"camera", "queue":[item],
            "player":{"status":"playing","live_warning":"Feed exceeds the tested video limit"},
            "tv":{"interacting":true,"focus":-1,"control":"toggle","playlist_name":"Cameras"},
        });
        let mut active = Active::new(json!({"video":endpoint,"item":state["queue"][0]}));
        active.position = 35.0;
        let playback = |status, video| Playback {
            status,
            video,
            duration: 90.0,
            volume: 95.0,
            sample: true,
            gpu: false,
            settled: status == "playing",
        };
        let dims = (1280, 720);

        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback("playing", Video::Ready),
            dims.into(),
            &mut mpv,
            || StreamInfo {
                resolution: "1920×1080".into(),
                audio: "Stereo".into(),
                ..StreamInfo::default()
            },
        )
        .await
        .unwrap();
        let ass = &tv.ass[0].0;
        assert!(ass.contains("Front camera"));
        assert!(!ass.contains("Cameras") && !ass.contains("Live · RTSP"));
        assert!(ass.contains("1920×1080") && ass.contains("Stereo"));
        assert!(ass.contains("Feed exceeds the tested video limit"));
        assert!(ass.lines().any(|line| line.ends_with("}LIVE")));
        assert!(ass.lines().any(|line| line.ends_with("}Pause")));
        assert!(!ass.contains("0:35") && !ass.contains("0:00"));
        assert!(!ass.contains(endpoint));
        for control in [Control::Rewind, Control::Forward] {
            assert!(!ass.contains(control.icon(true, Mode::Audio).path));
        }
        assert!(tv.video_hud.as_ref().unwrap().sample.progress.is_none());

        // Cover the audio screen after a pause while the source was still opening.
        state["player"]["status"] = json!("paused");
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback("idle", Video::None),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(
            tv.ass[TRANSPORT_LAYER]
                .0
                .contains("Paused · Play reconnects")
        );
        assert!(
            tv.ass[BODY_LAYER]
                .0
                .lines()
                .any(|line| line.ends_with("}Cameras"))
        );
        let clock = &tv.ass[PROGRESS_LAYER].0;
        assert!(clock.lines().any(|line| line.ends_with("}LIVE")));
        assert!(!clock.contains(r"\p1}") && !clock.contains("0:00"));
        assert!(
            tv.ass[TRANSPORT_LAYER]
                .0
                .lines()
                .any(|line| line.ends_with("}Play live"))
        );

        state["tv"]["interacting"] = json!(false);
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback("paused", Video::Ready),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.ass[0].0.contains("Live feed paused · Play reconnects"));
        assert!(!tv.ass[0].0.contains("Feed exceeds the tested video limit"));
        assert!(!tv.ass[0].0.contains("Cameras"));
    }

    fn test_frame(layout: &str) -> photos::Frame {
        let mut png = io::Cursor::new(Vec::new());
        image::RgbImage::new(32, 18)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        photos::Frame {
            images: vec![png.into_inner().into()],
            layout: layout.into(),
            transition: String::new(),
            caption: String::new(),
            interval: None,
        }
    }

    async fn draw_test_photo(tv: &mut Tv, mpv: &mut Mpv, state: &Value, active: Option<&Active>) {
        tv.update(
            state,
            &[],
            active,
            idle_playback(),
            (320, 180).into(),
            mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
    }

    async fn load_test_pan(tv: &mut Tv, mpv: &mut Mpv, state: &Value) -> u64 {
        let mut frame = test_frame("pan");
        frame.interval = Some(Duration::from_secs(8));
        tv.photo(Some(frame));
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut tick = tokio::time::interval(Duration::from_millis(1));
            loop {
                tick.tick().await;
                draw_test_photo(tv, mpv, state, None).await;
                if let Some(id) = tv
                    .native_photo
                    .viewport
                    .as_ref()
                    .and_then(|v| v.pending_load)
                {
                    break id;
                }
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn native_pan_survives_refresh_toast_controls_and_vo_restore_without_restarting() {
        let (_runtime, mut tv, mut mpv, mut messages) = tv_with_ipc(true).await;
        let mut state = json!({"presentation":{"active":true,"layout":"pan"}});
        let load_id = load_test_pan(&mut tv, &mut mpv, &state).await;
        assert!(tv.photo_update_at().is_none());
        assert_eq!(
            tv.photo_reply(&json!({"request_id":load_id,"error":"success"})),
            Some(true)
        );
        draw_test_photo(&mut tv, &mut mpv, &state, None).await;
        let pan_id = tv
            .native_photo
            .viewport
            .as_ref()
            .and_then(|v| v.pending_pan)
            .unwrap();
        assert_eq!(
            tv.photo_reply(&json!({"request_id":pan_id,"error":"success"})),
            Some(false)
        );

        let music = Active::new(json!({"audio":"song.flac","item":{"key":"song","title":"Song"}}));
        draw_test_photo(&mut tv, &mut mpv, &state, Some(&music)).await;
        assert!(tv.ass[BODY_LAYER].0.contains("NOW LISTENING"));
        draw_test_photo(&mut tv, &mut mpv, &state, None).await;
        assert!(tv.photo_update_at().is_none());

        tv.photos
            .set_pan_held(Instant::now() + Duration::from_secs(2), true);
        state["presentation"]["paused"] = json!(true);
        state["tv"] = json!({"interacting":true,"control":"photos"});
        for _ in 0..2 {
            draw_test_photo(&mut tv, &mut mpv, &state, None).await;
        }
        assert!(tv.ass[BODY_LAYER].0.contains("Resume"));

        tv.photo_vo_lost(&mut mpv).await.unwrap();
        draw_test_photo(&mut tv, &mut mpv, &state, None).await;
        let load_id = tv
            .native_photo
            .viewport
            .as_ref()
            .and_then(|v| v.pending_load)
            .unwrap();
        assert_eq!(
            tv.photo_reply(&json!({"request_id":load_id,"error":"success"})),
            Some(true)
        );
        draw_test_photo(&mut tv, &mut mpv, &state, None).await;

        state["presentation"]["paused"] = json!(false);
        state["tv"] = Value::Null;
        for _ in 0..2 {
            draw_test_photo(&mut tv, &mut mpv, &state, None).await;
        }
        assert!(tv.photo_update_at().is_none());

        state["settings"]["reduced_motion"] = json!(true);
        for _ in 0..2 {
            draw_test_photo(&mut tv, &mut mpv, &state, None).await;
        }
        assert!(tv.photo_update_at().is_none());
        drop(mpv);

        let mut commands = Vec::new();
        while let Some(line) = messages.next_line().await.unwrap() {
            let value: Value = serde_json::from_str(&line).unwrap();
            let command = &value["command"];
            if command[0]
                .as_str()
                .is_some_and(|name| name.starts_with("drm-photo-"))
            {
                commands.push(command.clone());
            }
            assert!(command["name"] != "overlay-add" || command["id"] != 0);
        }
        let [load, start, pause, clear, reload, restore, resume, center] = commands.as_slice()
        else {
            panic!("unexpected photo command sequence: {commands:?}");
        };
        assert_eq!(load[0], "drm-photo-load");
        let interval = 8000;
        assert_eq!(start, &json!(["drm-photo-pan", 0, interval, 0, 0]));
        let elapsed = pause[1].as_u64().unwrap();
        assert!(elapsed >= 2000);
        assert_eq!(pause, &json!(["drm-photo-pan", elapsed, interval, 0, 1]));
        assert_eq!(clear, &json!(["drm-photo-clear"]));
        assert_eq!(reload[0], "drm-photo-load");
        assert_eq!(reload[1], load[1]);
        assert_eq!(restore, pause);
        assert_eq!(resume, &json!(["drm-photo-pan", elapsed, interval, 0, 0]));
        assert_eq!(center, &json!(["drm-photo-pan", 1, 2, 0, 1]));
    }

    #[tokio::test]
    async fn yu12_pan_falls_back_to_integer_moves_or_a_bitmap_on_older_mpv() {
        for load_supported in [true, false] {
            let (_runtime, mut tv, mut mpv, mut messages) = tv_with_ipc(true).await;
            let state = json!({"presentation":{"active":true,"layout":"pan"}});
            let load_id = load_test_pan(&mut tv, &mut mpv, &state).await;
            let error = if load_supported {
                "success"
            } else {
                "invalid parameter"
            };
            assert_eq!(
                tv.photo_reply(&json!({"request_id":load_id,"error":error})),
                Some(true)
            );
            draw_test_photo(&mut tv, &mut mpv, &state, None).await;
            if load_supported {
                let pan_id = tv
                    .native_photo
                    .viewport
                    .as_ref()
                    .and_then(|v| v.pending_pan)
                    .unwrap();
                assert!(tv.photo_update_at().is_none());
                assert_eq!(
                    tv.photo_reply(&json!({"request_id":pan_id,"error":"invalid parameter"})),
                    Some(true)
                );
                draw_test_photo(&mut tv, &mut mpv, &state, None).await;
            }
            let at = tv.photo_update_at().unwrap() + Duration::from_secs(4);
            tv.animate_photo(at, &mut mpv).await.unwrap();
            drop(mpv);

            let mut load = None;
            let mut pan = None;
            let mut moved = None;
            let mut bitmap = None;
            while let Some(line) = messages.next_line().await.unwrap() {
                let value: Value = serde_json::from_str(&line).unwrap();
                let command = &value["command"];
                match command[0].as_str() {
                    Some("drm-photo-load") => {
                        assert!(load.replace(command.clone()).is_none());
                    }
                    Some("drm-photo-pan") => {
                        assert!(pan.replace(command.clone()).is_none());
                    }
                    Some("drm-photo-move") => moved = Some(command.clone()),
                    _ if command["name"] == "overlay-add" && command["id"] == 0 => {
                        bitmap = Some(command.clone());
                    }
                    _ => {}
                }
            }
            let load = load.expect("one atlas upload attempt");
            assert_eq!(pan.is_some(), load_supported);
            if load_supported {
                let moved = moved.expect("a new viewport, not a second upload");
                let (x, y) = (moved[1].as_u64().unwrap(), moved[2].as_u64().unwrap());
                assert_eq!((x | y) & 1, 0);
                assert!(x > load[6].as_u64().unwrap() && y > load[7].as_u64().unwrap());
                assert!(bitmap.is_none());
            } else {
                let bitmap = bitmap.expect("legacy player still displays the photo");
                assert_eq!(bitmap["file"], load[1]);
                assert!(bitmap["offset"].as_u64().unwrap() > 0);
                assert!(moved.is_none());
            }
        }
    }

    #[tokio::test]
    async fn photo_pan_reuses_the_atlas_and_leaves_the_paused_drawer_uncovered() {
        let (_runtime, mut tv, mut mpv, mut messages) = tv_with_ipc(false).await;
        let mut frame = test_frame("pan");
        frame.interval = Some(Duration::from_secs(12));
        tv.photo(Some(frame));
        let mut state =
            json!({"presentation":{"active":true,"title":"Photo album","layout":"pan"}});
        let dims = (320, 180);
        let display = Display::new(dims, Some(4.0 / 3.0));
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut tick = tokio::time::interval(Duration::from_millis(1));
            while tv.photo_update_at().is_none() {
                tick.tick().await;
                tv.update(
                    &state,
                    &[],
                    None,
                    idle_playback(),
                    display,
                    &mut mpv,
                    StreamInfo::default,
                )
                .await
                .unwrap();
            }
        })
        .await
        .unwrap();

        let initial = tv.images[0].as_ref().unwrap();
        assert!(initial.pixels == Rect(0, 0, dims.0, dims.1));
        assert_eq!((initial.w, initial.h), (240, 180));
        let path = initial.path.clone();
        let stride = initial.stride;
        assert!(stride > initial.w * 4);
        let offset = initial.offset;
        let at = tv.photo_update_at().unwrap() + Duration::from_secs(6);
        tv.animate_photo(at, &mut mpv).await.unwrap();
        let moved = tv.images[0].as_ref().unwrap();
        assert_eq!(moved.path, path);
        assert_eq!(moved.stride, stride);
        assert!(moved.offset > offset);
        let offset = moved.offset;

        state["presentation"]["paused"] = json!(true);
        state["tv"] = json!({"interacting":true,"control":"photos"});
        tv.update(
            &state,
            &[],
            None,
            idle_playback(),
            display,
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.photo_update_at().is_none());
        let paused = tv.images[0].as_ref().unwrap();
        assert_eq!(paused.path, path);
        assert_eq!(paused.offset, offset);
        assert_eq!(paused.stride, stride);
        let drawer = photo_y(PHOTO_DRAWER_Y, dims, Canvas::for_display(display));
        assert!(paused.pixels == Rect(0, 0, dims.0, drawer));
        assert!(tv.ass[BODY_LAYER].0.contains("Resume"));

        drop(mpv);
        let mut last = Value::Null;
        while let Some(line) = messages.next_line().await.unwrap() {
            let response: Value = serde_json::from_str(&line).unwrap();
            let command = &response["command"];
            if command["name"] == "overlay-add" && command["id"] == 0 {
                last = response;
            }
        }
        let crop = &last["command"];
        assert_eq!(crop["file"], json!(path));
        assert_eq!(crop["offset"], offset);
        assert_eq!(crop["stride"], stride);
        assert_eq!(crop["dh"], drawer);
    }

    #[tokio::test]
    async fn music_presentation_leaves_the_channel_preview_uncovered() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(false).await;
        tv.photo(Some(test_frame("music")));
        let mut state = json!({
            "current":"soundtrack",
            "queue":[{"key":"soundtrack","title":"Photo soundtrack"},{"title":"Night ferry"}],
            "presentation":{"active":true,"title":"Photo album","layout":"music"},
        });
        let active = Active::new(json!({"audio":"song.flac","item":state["queue"][0]}));
        let playback = || Playback {
            status: "paused",
            video: Video::None,
            duration: 95.0,
            volume: 95.0,
            sample: false,
            gpu: false,
            settled: true,
        };
        let dims = (320, 180);
        let card = CHANNEL_PHOTO.pixels(Canvas::for_display(dims.into()), dims);
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut tick = tokio::time::interval(Duration::from_millis(1));
            while tv.images[0].is_none() {
                tick.tick().await;
                tv.update(
                    &state,
                    queue_items(&state),
                    Some(&active),
                    playback(),
                    dims.into(),
                    &mut mpv,
                    StreamInfo::default,
                )
                .await
                .unwrap();
            }
        })
        .await
        .unwrap();
        let Rect(_, y, _, h) = tv.images[0].as_ref().unwrap().pixels;
        assert!(y + h > card.1);
        assert!(tv.ass[0].0.contains("Photo soundtrack"));

        state["tv"] = json!({"interacting":true,"focus":1,"channel_until_ms":u64::MAX});
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let Rect(_, y, _, h) = tv.images[0].as_ref().unwrap().pixels;
        assert!(y + h < card.1);
        assert!(tv.ass[CHANNEL_LAYER].0.contains("Night ferry"));
        assert!(!tv.ass[0].0.contains("↑ / ↓  Change photo"));

        state["tv"] = Value::Null;
        tv.update(
            &state,
            queue_items(&state),
            Some(&active),
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let Rect(_, y, _, h) = tv.images[0].as_ref().unwrap().pixels;
        assert!(y + h > card.1);
        assert!(tv.ass[0].0.contains("Photo soundtrack"));
        assert!(tv.ass[CHANNEL_LAYER].0.is_empty());
    }

    #[tokio::test]
    async fn paused_snapshot_uses_the_full_display_until_the_remote_drawer_opens() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        tv.set_still(Some(test_frame("fit")));
        let mut state = json!({
            "current":"camera",
            "queue":[{"key":"camera","provider":"live","title":"Front camera"}],
            "player":{
                "status":"paused", "live_still":"ready", "still_at":1000,
                "live_warning":"Use a lower resolution for live video"
            },
            "tv":{"interacting":false,"focus":-1,"control":"toggle","dimmed":true},
        });
        let playback = || Playback {
            status: "idle",
            video: Video::None,
            duration: 0.0,
            volume: 95.0,
            sample: false,
            gpu: false,
            settled: false,
        };
        let dims = (1920, 1080);
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut tick = tokio::time::interval(Duration::from_millis(1));
            while tv.images[0].is_none() {
                tick.tick().await;
                tv.update(
                    &state,
                    queue_items(&state),
                    None,
                    playback(),
                    dims.into(),
                    &mut mpv,
                    StreamInfo::default,
                )
                .await
                .unwrap();
            }
        })
        .await
        .unwrap();

        let image = tv.images[0].as_ref().unwrap();
        assert!(image.pixels == Rect(0, 0, dims.0, dims.1));
        assert!(tv.ass[0].0.is_empty());
        let badge = tv.images[STILL_BADGE_LAYER].as_ref().unwrap();
        assert!(badge.pixels.0 > 0 && badge.pixels.3 < 100);
        assert_eq!((badge.w, badge.h), (badge.pixels.2, badge.pixels.3));
        let path = image.path.clone();

        state["tv"]["interacting"] = json!(true);
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let image = tv.images[0].as_ref().unwrap();
        assert_eq!(image.path, path);
        assert!(image.pixels == Rect(0, 0, dims.0, 750));
        assert!(tv.ass[0].0.contains("Resume refresh"));

        state["tv"]["focus"] = json!(0);
        state["tv"]["channel_until_ms"] = json!(u64::MAX);
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        let overlay = &tv.ass[CHANNEL_LAYER];
        assert!(overlay.0.contains("Front camera") && overlay.0.contains("Playing in 2s"));
        let card = CHANNEL_STILL.pixels(overlay.1, dims);
        let Rect(_, y, _, h) = tv.images[0].as_ref().unwrap().pixels;
        assert!(y + h < card.1, "the still bitmap is above the ASS layer");

        let preview = ChannelPreview::new(&state["tv"], queue_items(&state), Language::En).unwrap();
        let canvas = Canvas::for_display(dims.into());
        let at = u64::MAX - 600;
        tv.reading_display.store(true, Ordering::Relaxed);
        tv.set_channel_preview(preview, CHANNEL_STILL, canvas, Theme::Dark, at, &mut mpv)
            .await
            .unwrap();
        assert!(tv.ass[CHANNEL_LAYER].0.contains("Playing in 2s"));
        tv.reading_display.store(false, Ordering::Relaxed);
        tv.set_channel_preview(preview, CHANNEL_STILL, canvas, Theme::Dark, at, &mut mpv)
            .await
            .unwrap();
        assert!(tv.ass[CHANNEL_LAYER].0.contains("Playing in 1s"));

        state["tv"] = picker_state();
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(
            tv.images[0].is_none(),
            "the bitmap must not cover the picker"
        );
        assert!(tv.images[STILL_BADGE_LAYER].is_some());
        assert!(!tv.ass[BODY_LAYER].0.contains("Front camera"));
        assert!(tv.ass[PLAYLIST_LAYER].0.contains("Evening"));
        assert!(tv.ass[CHANNEL_LAYER].0.is_empty());

        state["tv"] = json!({"interacting":false,"focus":-1,"control":"toggle"});
        tv.update(
            &state,
            queue_items(&state),
            None,
            playback(),
            dims.into(),
            &mut mpv,
            StreamInfo::default,
        )
        .await
        .unwrap();
        assert!(tv.images[0].as_ref().unwrap().pixels == Rect(0, 0, dims.0, dims.1));
        assert!(tv.ass[0].0.is_empty());
        assert!(tv.ass[CHANNEL_LAYER].0.is_empty());
        assert!(tv.ass[PLAYLIST_LAYER].0.is_empty());
    }

    #[test]
    fn language_follows_tracks_and_qr_and_precedes_power() {
        for (row, mode, action, audio) in [
            (ControlRow::Audio, Mode::Video, "Switch to video", true),
            (
                ControlRow::Video,
                Mode::Audio,
                "Switch to audio only",
                false,
            ),
        ] {
            let mut ass = Ass::default();
            let tv = json!({
                "focus": -1, "control": "mode", "interacting": true,
                "audio_track": true, "subtitle_track": true, "power": "on"
            });
            let overlay = Overlay {
                p: Theme::Light.palette(),
                alpha: 0,
                video: !audio,
                lang: Language::En,
            };
            controls(&mut ass, &tv, "playing", row, mode, overlay, false);
            let at = |control: Control| ass.0.find(control.icon(true, mode).path).unwrap();
            let mode_at = at(Control::Mode);
            let (circle, glyph) = rendered_button(&ass.0, mode.icon());
            let (shell, shell_path) = drawing_geometry(circle);
            let (icon, _) = drawing_geometry(glyph);
            let (x, y) = drawing_position(shell);
            let (_, _, w, h) = glyph_bounds(shell_path);
            assert!(icon.contains(r"\an5"));
            assert_eq!(drawing_position(icon), (x + w / 2, y + h / 2));
            assert!(at(Control::Playlists) < at(Control::Previous));
            assert!(at(Control::Previous) < at(Control::Next) && at(Control::Next) < mode_at);
            assert!(ass.0.lines().any(|line| line.ends_with(action)));
            let audio_at = ass
                .0
                .find(Control::AudioTrack.icon(true, mode).path)
                .unwrap();
            assert!(audio_at > mode_at);
            let subtitle_at = ass.0.find(Control::SubtitleTrack.icon(true, mode).path);
            let qr = ass.0.find(Control::Qr.icon(true, mode).path);
            let language_at = ass.0.find(Control::Language.icon(true, mode).path).unwrap();
            let power_at = ass.0.find(Control::Power.icon(true, mode).path).unwrap();
            assert!(language_at < power_at);
            if audio {
                assert!((audio_at..language_at).contains(&qr.unwrap()));
                assert!(subtitle_at.is_none());
            } else {
                assert!((audio_at..language_at).contains(&subtitle_at.unwrap()));
                assert!(qr.is_none());
            }
        }
    }

    fn rendered_button(events: &str, icon: ControlIcon) -> (&str, &str) {
        let mut matches = events
            .lines()
            .zip(events.lines().skip(1))
            .filter(|&(_, glyph)| {
                glyph
                    .split_once(r"\p1}")
                    .is_some_and(|(_, path)| path == icon.path)
            });
        let pair = matches.next().expect("control visible in the composed OSD");
        assert!(matches.next().is_none(), "control drawn on multiple layers");
        pair
    }

    fn drawing_geometry(event: &str) -> (&str, &str) {
        let (style, path) = event.split_once(r"\p1}").unwrap();
        (style.split_once(r"\bord").unwrap().0, path)
    }

    fn drawing_position(tags: &str) -> (i32, i32) {
        let (_, tag) = tags.split_once(r"\pos(").unwrap();
        let (position, _) = tag.split_once(')').unwrap();
        let (x, y) = position.split_once(',').unwrap();
        (x.parse().unwrap(), y.parse().unwrap())
    }

    fn fill_color(event: &str) -> &str {
        let (_, color) = event.split_once(r"\1c").unwrap();
        color.split_once(r"\3c").unwrap().0
    }

    fn glyph_bounds(path: &str) -> (i32, i32, i32, i32) {
        let mut coordinates = path
            .split_ascii_whitespace()
            .filter_map(|word| word.parse::<i32>().ok());
        let (mut left, mut top) = (coordinates.next().unwrap(), coordinates.next().unwrap());
        let (mut right, mut bottom) = (left, top);
        while let (Some(x), Some(y)) = (coordinates.next(), coordinates.next()) {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
        }
        (left, top, right, bottom)
    }

    fn dump_transport_osd(tv: &Tv, name: &str) {
        let Some(dir) = std::env::var_os("LINEUP_TEST_OSD_DIR").map(PathBuf::from) else {
            return;
        };
        // This fixture has no overlay-add bitmaps. Keep mpv's ASS layer order
        // and original PlayRes so libass can rasterize the composed events.
        assert!(tv.images.iter().all(Option::is_none));
        let Canvas(w, h) = tv.ass[BODY_LAYER].1;
        let mut script = format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\n\
             ScaledBorderAndShadow: yes\nWrapStyle: 1\n\
             \n[V4+ Styles]\n\
             Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, \
             BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, \
             BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,sans-serif,30,&H00FFFFFF,&H00FFFFFF,&H00000000,&H00000000,\
             0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\
             \n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
        );
        for (layer, Ass(events, Canvas(x, y))) in tv.ass.iter().enumerate() {
            for event in events.lines() {
                assert_eq!((*x, *y), (w, h));
                writeln!(
                    script,
                    "Dialogue: {layer},0:00:00.00,0:00:01.00,Default,,0,0,0,,{event}"
                )
                .unwrap();
            }
        }
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{name}.ass")), script).unwrap();
    }

    #[tokio::test]
    async fn transport_geometry_survives_start_pause_and_focus_changes() {
        for (dims, theme, yu12) in [
            ((1280, 720), "dark", true),
            ((1280, 720), "light", true),
            ((640, 480), "dark", false),
            ((2560, 1080), "light", false),
        ] {
            for video in [false, true] {
                let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(yu12).await;
                let item = json!({"key":"clip","title":"Test clip","duration":40});
                let active = Active::new(json!({
                    "item":item, "audio":"clip.ogg", "video":video.then_some("clip.mp4")
                }));
                let mut state = json!({
                    "settings":{"tv_theme":theme,"dim_seconds":0,"scenes":"artwork"},
                    "current":"clip", "queue":[item], "player":{"status":"idle"},
                    "tv":{"interacting":true,"focus":-1,"control":"toggle",
                          "mode_target":"audio","power":"on"}
                });
                let case = format!(
                    "{}x{}-{theme}-{}-{}",
                    dims.0,
                    dims.1,
                    if yu12 { "yu12" } else { "separate" },
                    if video { "video" } else { "audio" },
                );
                let composed = |tv: &Tv| {
                    tv.ass
                        .iter()
                        .map(|Ass(events, _)| events.as_str())
                        .collect::<String>()
                };

                tv.update(
                    &state,
                    queue_items(&state),
                    None,
                    idle_playback(),
                    dims.into(),
                    &mut mpv,
                    StreamInfo::default,
                )
                .await
                .unwrap();
                let stopped = composed(&tv);
                assert!(stopped.lines().any(|line| line.ends_with("}Play")));
                dump_transport_osd(&tv, &format!("{case}-stopped"));

                // Track selectors arrive only once the player opens the clip.
                // Audio fallback can also change the mode action from Auto's prediction.
                let mode = if video { Mode::Audio } else { Mode::Video };
                state["tv"]["mode_target"] = json!(if video { "audio" } else { "video" });
                for (status, focus, action) in [
                    ("loading", "toggle", "Pause"),
                    ("playing", "toggle", "Pause"),
                    ("paused", "toggle", "Play"),
                    ("paused", "language", "Language: English · OK"),
                ] {
                    state["player"]["status"] = json!(status);
                    state["tv"]["control"] = json!(focus);
                    state["tv"]["audio_track"] = json!(status != "loading");
                    state["tv"]["subtitle_track"] = json!(video && status != "loading");
                    let play = Playback {
                        status,
                        video: match (video, status) {
                            (true, "loading") => Video::Loading { hint: false },
                            (true, _) => Video::Ready,
                            _ => Video::None,
                        },
                        settled: status == "playing",
                        ..audio_playback()
                    };
                    let display = if video && yu12 && status == "playing" {
                        // An anamorphic frame can change the OSD raster, not
                        // the aspect of the screen where KMS displays it.
                        Display::new((720, 480), Some(f64::from(dims.0) / f64::from(dims.1)))
                    } else {
                        dims.into()
                    };
                    tv.update(
                        &state,
                        queue_items(&state),
                        Some(&active),
                        play,
                        display,
                        &mut mpv,
                        StreamInfo::default,
                    )
                    .await
                    .unwrap();
                    let events = composed(&tv);
                    if video {
                        let canvas = Canvas::for_display(display);
                        let (x, y) = canvas.position(PANEL_X, VIDEO_PANEL_Y);
                        let old = canvas.position(PANEL_X, PANEL_Y).1;
                        let pos = format!(r"{{\an7\pos({x},{y})");
                        let old_pos = format!(r"{{\an7\pos({x},{old})");
                        let mut surfaces = events.lines().filter(|line| line.starts_with(&pos));
                        let (_, path) = drawing_geometry(surfaces.next().unwrap());
                        assert_eq!(
                            glyph_bounds(path),
                            (
                                0,
                                0,
                                PANEL_WIDTH as i32,
                                (PANEL_BOTTOM - VIDEO_PANEL_Y) as i32
                            )
                        );
                        assert!(surfaces.next().is_none());
                        assert!(!events.lines().any(|line| line.starts_with(&old_pos)));
                    }
                    assert!(events.lines().any(|line| {
                        line.rsplit_once('}')
                            .is_some_and(|(_, text)| text == action)
                    }));
                    let playing = status != "paused";
                    for control in Control::TRANSPORT
                        .into_iter()
                        .chain([Control::Language, Control::Power])
                    {
                        let (old_circle, old_icon) =
                            rendered_button(&stopped, control.icon(false, Mode::Audio));
                        let (circle, icon) = rendered_button(&events, control.icon(playing, mode));
                        let shift = if video {
                            (VIDEO_CONTROL_Y - CONTROL_Y) as i32
                        } else {
                            0
                        };
                        let shifted = |(x, y)| (x, y + shift);
                        let (old_shell, old_path) = drawing_geometry(old_circle);
                        let (shell, path) = drawing_geometry(circle);
                        assert_eq!(
                            shifted(drawing_position(old_shell)),
                            drawing_position(shell),
                            "{case} {status} {control:?}"
                        );
                        assert_eq!(
                            old_shell.split_once(r"\pos(").unwrap().0,
                            shell.split_once(r"\pos(").unwrap().0,
                        );
                        assert_eq!(old_path, path);
                        let (old_anchor, old_path) = drawing_geometry(old_icon);
                        let (anchor, path) = drawing_geometry(icon);
                        assert_eq!(
                            old_anchor.split_once(r"\pos(").unwrap().0,
                            anchor.split_once(r"\pos(").unwrap().0,
                        );
                        assert_eq!(
                            shifted(drawing_position(old_anchor)),
                            drawing_position(anchor),
                            "{case} {status} {control:?}"
                        );
                        assert_eq!(
                            glyph_bounds(old_path),
                            glyph_bounds(path),
                            "{case} {status} {control:?}"
                        );
                    }
                    if focus == "language" {
                        let selected =
                            rendered_button(&stopped, Control::Toggle.icon(false, mode)).0;
                        let language =
                            rendered_button(&events, Control::Language.icon(false, mode)).0;
                        let toggle = rendered_button(&events, Control::Toggle.icon(false, mode)).0;
                        assert!(language.contains(r"\bord3") && selected.contains(r"\bord3"));
                        assert!(!toggle.contains(r"\bord3"));
                        assert_eq!(fill_color(toggle), fill_color(selected));
                        assert_ne!(fill_color(language), fill_color(selected));
                    }
                    dump_transport_osd(&tv, &format!("{case}-{status}-{focus}"));
                }
            }
        }
    }

    #[tokio::test]
    async fn compact_video_power_updates_with_the_tv_state_and_displays_wake_failure() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
        let active = Active::new(json!({"video":"test.mp4","item":{"title":"Current video"}}));
        let mut state = json!({
            "tv":{"interacting":true,"focus":-1,"control":"power"}
        });
        let playback = || Playback {
            status: "playing",
            video: Video::Ready,
            duration: 40.0,
            volume: 95.0,
            sample: false,
            gpu: false,
            settled: true,
        };
        let icon = Control::Power.icon(false, Mode::Video).path;
        let failure = "TV did not wake. Use the TV remote or check HDMI-CEC.";
        for theme in ["dark", "light"] {
            state["settings"]["tv_theme"] = json!(theme);
            for (power, label, error) in [
                ("on", "Put TV in standby", None),
                ("sleeping", "Entering standby…", None),
                ("standby", "Wake TV", None),
                ("waking", "Waking TV…", None),
                ("unavailable", failure, Some(failure)),
            ] {
                state["tv"]["power"] = json!(power);
                state["tv"]["power_error"] = json!(error);
                tv.update(
                    &state,
                    queue_items(&state),
                    Some(&active),
                    playback(),
                    (1280, 720).into(),
                    &mut mpv,
                    StreamInfo::default,
                )
                .await
                .unwrap();
                let ass = &tv.ass[0].0;
                assert_eq!(ass.contains(icon), power != "unavailable");
                assert!(ass.lines().any(|line| line.ends_with(label)));
            }
        }
    }

    #[tokio::test]
    async fn translated_setup_and_standby_instructions_are_not_abbreviated() {
        let mut lang = Language::En;
        loop {
            let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(true).await;
            let state = json!({
                "controller_listen":"127.0.0.1:8080",
                "settings":{"tv_language":lang.code()},
                "tv":{"interacting":true,"focus":-1,"control":"power","power":"on"}
            });
            tv.update(
                &state,
                &[],
                None,
                idle_playback(),
                (WIDTH, HEIGHT).into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
            let action = lang.tr("Put TV in standby");
            assert!(
                tv.ass[TRANSPORT_LAYER]
                    .0
                    .lines()
                    .any(|line| line.ends_with(action)),
                "{action}"
            );
            let body = tv.ass[BODY_LAYER]
                .0
                .lines()
                .filter_map(|line| line.split_once('}').map(|(_, text)| text))
                .collect::<Vec<_>>()
                .join(" ");
            assert!(body.contains(lang.tr(PHONE_SETUP)), "{}", lang.name());
            dump_transport_osd(&tv, &format!("standby-{}", lang.code()));
            lang = lang.next();
            if lang == Language::En {
                break;
            }
        }
    }

    #[tokio::test]
    async fn slideshow_drawer_shows_visible_controls_left_to_right() {
        let (_runtime, mut tv, mut mpv, _messages) = tv_with_ipc(false).await;
        let mut state = json!({
            "presentation":{"active":true,"title":"Photo album","paused":true},
            "tv":{"interacting":true,"focus":-1,"control":"power"}
        });
        let playback = || Playback {
            status: "paused",
            video: Video::None,
            duration: 0.0,
            volume: 85.0,
            sample: false,
            gpu: false,
            settled: true,
        };
        for (power, music, interacting, focus, action, expected) in [
            (
                "unavailable",
                false,
                true,
                "photos",
                Some("Resume"),
                &["Photos", "Language"][..],
            ),
            (
                "on",
                false,
                true,
                "language",
                Some("English"),
                &["Photos", "Language", "TV power"][..],
            ),
            (
                "unavailable",
                true,
                true,
                "music",
                Some("Play"),
                &["Photos", "Music", "Language"][..],
            ),
            (
                "on",
                true,
                true,
                "power",
                Some("Standby"),
                &["Photos", "Music", "Language", "TV power"][..],
            ),
            ("on", true, false, "power", None, &[][..]),
        ] {
            state["queue"] = if music {
                json!([{"key":"song"}])
            } else {
                json!([])
            };
            state["tv"]["power"] = json!(power);
            state["tv"]["interacting"] = json!(interacting);
            state["tv"]["control"] = json!(focus);
            tv.update(
                &state,
                queue_items(&state),
                None,
                playback(),
                (1280, 720).into(),
                &mut mpv,
                StreamInfo::default,
            )
            .await
            .unwrap();
            let ass = &tv.ass[0].0;
            let labels: Vec<_> = ass
                .lines()
                .filter_map(|line| line.rsplit_once('}').map(|(_, label)| label))
                .filter(|label| matches!(*label, "Photos" | "Music" | "Language" | "TV power"))
                .collect();
            assert_eq!(labels, expected);
            let has_label = |text| ass.lines().any(|line| line.ends_with(text));
            let actions: Vec<_> = ass
                .lines()
                .filter_map(|line| line.rsplit_once('}').map(|(_, label)| label))
                .filter(|label| matches!(*label, "Standby" | "Resume" | "English" | "Play"))
                .collect();
            assert_eq!(actions, action.as_slice());
            assert_eq!(
                has_label("}← / →  Focus     ↑ / ↓  Change photo     Back  Hide"),
                interacting
            );
        }
    }

    #[test]
    fn a_long_audio_label_does_not_displace_frame_rate_or_subtitles() {
        let streams = StreamInfo {
            resolution: "3840×2160".into(),
            frame_rate: "119.881 fps".into(),
            dynamic_range: "SDR",
            audio: format!("Opus · 48 kHz · {}", "Alternate recording ".repeat(20)),
            subtitles: "English (automatic)".into(),
        };
        let mut ass = Ass::default();
        let tv = json!({"focus": -1, "control": "subtitle_track", "subtitle_track": true});
        let panel = VideoPanel {
            warning: "",
            status: "",
            buttons: Buttons::new(&tv, "playing", ControlRow::Video, Mode::Audio, true, false),
        };
        panel.draw(
            &mut ass,
            &streams,
            Overlay {
                p: Theme::Dark.palette(),
                alpha: 0,
                video: true,
                lang: Language::En,
            },
        );
        let mut labels = ass
            .0
            .lines()
            .filter_map(|line| {
                let (_, label) = line.rsplit_once('}')?;
                (line.starts_with(r"{\an7") && !line.contains(r"\p1}")).then_some(label)
            })
            .skip_while(|label| *label != "3840×2160");
        assert_eq!(labels.next(), Some("3840×2160"));
        assert_eq!(labels.next(), Some("119.881 fps"));
        assert_eq!(labels.next(), Some("SDR"));
        let audio = labels.next().unwrap();
        assert!(audio.starts_with("Opus · 48 kHz"));
        assert!(audio.ends_with('…'));
        assert_eq!(labels.next(), Some("English (automatic)"));

        let streams = StreamInfo {
            subtitles: "French subtitles for the director’s cut ".repeat(20),
            ..streams
        };
        let canvas = Canvas::for_display((640, 480).into());
        let mut ass = Ass::new(canvas);
        let overlay = Overlay {
            p: Theme::Dark.palette(),
            alpha: 0,
            video: true,
            lang: Language::En,
        };
        panel.draw(&mut ass, &streams, overlay);
        panel_clock(&mut ass, PlaybackTime::new(7200.0, 10800.0), overlay);
        let line = |prefix| {
            ass.0
                .lines()
                .find(|line| {
                    line.rsplit_once('}')
                        .is_some_and(|(_, text)| text.starts_with(prefix))
                })
                .unwrap()
        };
        let audio = line("Opus · 48 kHz");
        let subtitles = line("French subtitles");
        assert!(audio.ends_with('…') && subtitles.ends_with('…'));
        assert_video_line(
            [
                line("3840×2160"),
                line("119.881 fps"),
                line("SDR"),
                audio,
                subtitles,
                line("Next subtitle track"),
                line("2:00:00  /  3:00:00"),
            ],
            canvas,
        );
    }

    #[test]
    fn shared_mode_target_can_differ_from_the_visible_playback_during_a_transition() {
        let state = json!({"tv":{"mode_target":"audio"}});
        assert_eq!(Mode::target(&state, false), Mode::Audio);
        assert_eq!(Mode::target(&Value::Null, true), Mode::Audio);
        assert_eq!(Mode::target(&Value::Null, false), Mode::Video);
    }

    #[test]
    fn action_circles_stay_inside_safe_areas_without_stretching() {
        for dims in [(1280, 720), (640, 480), (2560, 1080)] {
            let canvas = Canvas::for_display(dims.into());
            for row in [
                ControlRow::Idle,
                ControlRow::Still,
                ControlRow::Audio,
                ControlRow::Video,
            ] {
                let tracks = [
                    matches!(row, ControlRow::Audio | ControlRow::Video),
                    row == ControlRow::Video,
                ];
                let quality = row == ControlRow::Video;
                let items = row.items(tracks, row == ControlRow::Still, true, quality);
                let mut last_right = 0;
                for (i, control) in items.enumerate() {
                    let button = row.button(i, control, quality);
                    let Rect(x, y, w, h) = button.pixels(canvas, dims);
                    assert!(w.abs_diff(h) <= 1);
                    assert!(x > last_right + 3 && x + w < dims.0 - 20);
                    assert!(y + h < dims.1 - 20);
                    last_right = x + w;
                    let ring = u32::from(CONTROL_RING);
                    if row == ControlRow::Still {
                        assert!(button.1 - ring > STILL_ACTION.1 + STILL_ACTION.3);
                        assert!(button.0 - ring > MARGIN + 370 && button.0 + button.2 + ring < 848);
                    } else {
                        let text_bottom = if row == ControlRow::Video {
                            VIDEO_BASELINE + 8
                        } else {
                            PANEL_STREAM_Y + 27
                        };
                        assert!(button.1 - ring >= text_bottom);
                        assert!(button.1 + button.3 + ring < PANEL_BOTTOM);
                    }
                }
            }
        }
    }

    #[test]
    fn segment_marks_split_full_height_at_the_same_pixel_as_progress() {
        let canvas = Canvas::default();
        let h = PROGRESS_HEIGHT;
        let segments = json!([{"start":10.01,"end":30.01,"category":"sponsor","skip":true}]);
        for (theme, played, future) in [
            (Theme::Dark, [89, 226, 168], [85, 160, 128]),
            (Theme::Light, [0, 117, 83], [36, 100, 82]),
        ] {
            let timeline = Timeline::for_view(theme, Video::Ready, false, 40.0, 72).unwrap();
            let mut marks = Marks::default();
            marks.update_layout(timeline, &segments, canvas.0);
            for (position, rects) in [
                (10.01, &[(Rect(320, 0, 640, h), future)][..]),
                (
                    20.0,
                    &[
                        (Rect(320, 0, 320, h), played),
                        (Rect(640, 0, 320, h), future),
                    ],
                ),
                (30.01, &[(Rect(320, 0, 640, h), played)]),
            ] {
                let view = marks
                    .view(timeline.progress(position, canvas), canvas)
                    .unwrap();
                assert_eq!(view.draw(&marks.spans).0, timeline_rects(canvas, 72, rects));
            }
        }
    }

    #[test]
    fn segment_marks_keep_short_end_segments_and_disabled_colors_inside_the_rail() {
        let timeline = Timeline::for_view(Theme::Dark, Video::Ready, false, 60.0, 0).unwrap();
        let canvas = Canvas::for_display((2560, 1080).into());
        let w = canvas.0;
        let h = PROGRESS_HEIGHT;
        let segments = json!([
            {"start":59.99,"end":65.0,"category":"sponsor","skip":true},
            {"start":0.0,"end":60.0,"category":"intro","skip":true},
            {"start":59.98,"end":60.0,"category":"sponsor","skip":false},
            {"start":60.0,"end":65.0,"category":"hook","skip":true},
            {"start":58.0,"end":58.0,"category":"outro","skip":true},
        ]);
        let mut marks = Marks::default();
        marks.update_layout(timeline, &segments, w);
        let played = marks.view(timeline.progress(60.0, canvas), canvas).unwrap();
        assert_eq!(
            played.draw(&marks.spans).0,
            timeline_rects(
                canvas,
                0,
                &[
                    (Rect(0, 0, w - 4, h), [131, 186, 255]),
                    (Rect(w - 4, 0, 4, h / 3), [89, 172, 149]),
                    (Rect(w - 4, h / 3, 4, h / 3), [89, 226, 168]),
                    (Rect(w - 4, 2 * h / 3, 4, h / 3), [131, 186, 255]),
                ]
            )
        );
    }

    #[test]
    fn mark_view_stays_unchanged_in_gaps_and_tracks_seeks() {
        let timeline = Timeline::for_view(Theme::Dark, Video::Ready, false, 40.0, 0).unwrap();
        let canvas = Canvas::default();
        let segments = json!([
            {"start":5.0,"end":10.0,"category":"sponsor","skip":true},
            {"start":30.0,"end":35.0,"category":"intro","skip":true},
        ]);
        let mut marks = Marks::default();
        marks.update_layout(timeline, &segments, canvas.0);
        let view = |position| marks.view(timeline.progress(position, canvas), canvas);
        assert!(view(0.0) == view(5.0));
        assert!(view(10.0) == view(30.0));
        assert!(view(35.0) == view(40.0));
        assert!(view(10.0) != view(7.0));
        assert!(view(30.0) != view(32.0));
        assert!(view(40.0) != view(0.0));
    }

    #[test]
    fn pairing_uses_the_large_code_and_drops_it_when_the_address_disappears() {
        let url = "http://[2001:db8::1]:8080";
        let p = Theme::Dark.palette();
        let mut cache = ConnectionQr::default();
        let code_width = |ass: &Ass| {
            let code = ass.0.lines().find(|line| line.contains("\\1c&HFFFFFF&"))?;
            let (_, path) = code.split_once('}')?;
            path.split_whitespace().nth(4)?.parse::<u32>().ok()
        };
        let mut welcome_code = Ass::default();
        let state = json!({"base_url": url, "controller_listen": "[2001:db8::1]:8080"});
        let view = View::new(&state, &[], (WIDTH, HEIGHT).into());
        hud::Welcome::new(&view).draw(&mut welcome_code, &mut cache, p, Language::En);

        let mut modal = Ass::default();
        pairing(
            &mut modal,
            &ControllerLink::new(&state),
            &mut cache,
            p,
            Language::En,
        );
        assert!(modal.0.contains(url));
        assert!(modal.0.contains("Back or OK to return"));
        assert!(code_width(&modal).unwrap() >= 2 * code_width(&welcome_code).unwrap());

        let mut missing = Ass::default();
        pairing(
            &mut missing,
            &ControllerLink::default(),
            &mut cache,
            p,
            Language::En,
        );
        assert!(missing.0.contains("Waiting for a network address"));
        assert!(code_width(&missing).is_none());
    }

    #[test]
    fn loopback_never_advertises_the_phone_qr_even_with_a_configured_name() {
        let p = Theme::Dark.palette();
        let mut cache = ConnectionQr::default();
        for (advertised, listen, expected) in [
            (
                "http://player.lan:8080",
                "127.0.1.1:8080",
                "http://127.0.1.1:8080",
            ),
            ("http://player.lan:8080", "[::1]:8080", "http://[::1]:8080"),
            ("http://localhost:8080", "", "http://localhost:8080"),
            (
                "http://[::ffff:127.0.0.1]:8080",
                "",
                "http://[::ffff:127.0.0.1]:8080",
            ),
        ] {
            let state = json!({"base_url": advertised, "controller_listen": listen});
            let view = View::new(&state, &[], (WIDTH, HEIGHT).into());
            let mut welcome = Ass::default();
            hud::Welcome::new(&view).draw(&mut welcome, &mut cache, p, Language::En);
            let mut modal = Ass::default();
            pairing(
                &mut modal,
                &ControllerLink::new(&state),
                &mut cache,
                p,
                Language::En,
            );

            for screen in [welcome, modal] {
                assert!(screen.0.contains("Local access only"));
                assert!(screen.0.contains(expected));
                assert!(!screen.0.contains("Connect your phone"));
                assert!(!screen.0.contains("\\1c&HFFFFFF&"));
            }
        }
    }

    #[test]
    fn pairing_preserves_the_full_manual_address_when_it_cannot_make_a_code() {
        let label = "m".repeat(62);
        let url = format!("http://{label}.{label}.{label}.{label}:65535");
        let p = Theme::Light.palette();
        let state = json!({"base_url": url});
        let view = View::new(&state, &[], (WIDTH, HEIGHT).into());
        let mut cache = ConnectionQr::default();
        let mut welcome = Ass::default();
        hud::Welcome::new(&view).draw(&mut welcome, &mut cache, p, Language::En);
        let mut modal = Ass::default();
        pairing(
            &mut modal,
            &ControllerLink::new(&state),
            &mut cache,
            p,
            Language::En,
        );
        for screen in [welcome, modal] {
            let rendered: String = screen
                .0
                .lines()
                .filter_map(|line| line.split_once('}').map(|(_, text)| text))
                .filter(|text| url.contains(*text))
                .collect();
            assert_eq!(rendered, url);
            assert!(!screen.0.contains("\\1c&HFFFFFF&"));
        }
    }

    #[test]
    fn moving_focus_to_a_scene_does_not_leave_a_transport_button_selected() {
        let mut tv = json!({"focus": -1, "control": "forward"});
        assert_eq!(Control::focused(&tv, true), Some(Control::Forward));
        tv["scene_focus"] = json!(0);
        assert_eq!(Control::focused(&tv, true), None);
        tv["scene_focus"] = Value::Null;
        tv["focus"] = json!(0);
        assert_eq!(Control::focused(&tv, true), None);
    }

    #[test]
    fn yu12_audio_clock_and_rail_step_together_and_fill_at_fractional_eof() {
        let duration = 10.75;
        let canvas = Canvas::default();
        let track = Timeline::for_view(Theme::Dark, Video::None, true, duration, 255).unwrap();
        let view = |position| {
            let at = audio_display_position(position, duration, true, None, None);
            (
                PlaybackTime::new(at, duration).label(Language::En),
                track.progress(at, canvas).filled,
            )
        };
        assert_eq!(view(3.2), view(3.9));
        assert_ne!(view(3.9).0, view(4.0).0);
        assert!(view(3.9).1 < view(4.0).1);
        assert!(view(10.74).1 < canvas.0);
        assert_eq!(view(duration), ("0:10  /  0:10".into(), canvas.0));
        assert_eq!(view(duration + 0.1), view(duration));
    }

    #[test]
    fn yu12_audio_keeps_subsecond_clips_and_seek_feedback_precise() {
        let duration = 0.5;
        let canvas = Canvas::default();
        let track = Timeline::for_view(Theme::Dark, Video::None, true, duration, 255).unwrap();
        let at = audio_display_position(0.25, duration, true, None, None);
        assert_eq!(track.progress(at, canvas).filled, canvas.0 / 2);

        let at = audio_display_position(5.5, 20.0, false, Some(11.0), Some(5.5));
        assert_eq!(at, 5.5);
        assert_eq!(audio_display_position(5.75, 20.0, true, None, Some(at)), at);
        assert_eq!(audio_display_position(5.75, 20.0, true, Some(at), None), at);
        assert_eq!(
            audio_display_position(6.125, 20.0, true, Some(at), Some(at)),
            6.0
        );
    }
}

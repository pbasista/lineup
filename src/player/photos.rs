use std::{
    borrow::Cow,
    io::{Cursor, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};

use bytes::Bytes;
use image::{
    ColorType, DynamicImage, ImageDecoder, ImageReader, Rgba, RgbaImage, imageops,
    metadata::Orientation,
};
use moxcms::{ColorProfile, Layout as ColorLayout, ParsingOptions, TransferCharacteristics};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;

pub(crate) struct Frame {
    pub images: Vec<Bytes>,
    pub layout: String,
    pub transition: String,
    pub caption: String,
    pub interval: Option<Duration>,
}

const MAX_PREVIEW_BYTES: usize = 12 * 1024 * 1024;
const MAX_DECODE_SIDE: u32 = 4096;
const MAX_DECODE_PIXELS: u64 = 4 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 20 * 1024 * 1024;

fn decoder(bytes: &[u8]) -> Option<impl ImageDecoder + '_> {
    if bytes.len() > MAX_PREVIEW_BYTES {
        return None;
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    (w > 0
        && h > 0
        && u64::from(w) * u64::from(h) <= MAX_DECODE_PIXELS
        && decoder.total_bytes() <= MAX_DECODE_BYTES)
        .then_some(decoder)
}

/// The controller may fall back to Immich's smaller thumbnail before fetching more slides.
pub(crate) fn usable(bytes: &Bytes) -> bool {
    decoder(bytes).is_some()
}

fn webp_icc(bytes: &[u8]) -> Option<&[u8]> {
    // Borrow the chunk from the actual RIFF body. The WebP decoder's metadata
    // getter allocates from the declared chunk length before reading any bytes.
    let (header, body) = bytes.split_first_chunk::<12>()?;
    let size = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    let mut chunks = body.get(..size.checked_sub(4)?)?;
    while let Some((header, data)) = chunks.split_first_chunk::<8>() {
        let size = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
        let (chunk, remaining) = data.split_at_checked(size)?;
        match &header[..4] {
            b"ICCP" => return Some(chunk),
            b"VP8 " | b"VP8L" | b"ANIM" => return None,
            _ => chunks = remaining.get(size % 2..)?,
        }
    }
    None
}

// Immich normally supplies an SDR rendition, even for an HDR original. Only
// use the HDR path for an explicitly tagged RGB preview, never a gain-map
// JPEG's SDR base. Convert once, before scaling and uploading the atlas.
fn hdr_to_srgb(
    samples: &mut [u8],
    channels: usize,
    profile: &ColorProfile,
    srgb: &ColorProfile,
    transfer: TransferCharacteristics,
) {
    // PQ is absolute. For HLG, moxcms linearizes with the reference 1.2
    // system gamma for a 1000 cd/m² display. The decoded RGB is full-range.
    let peak = match transfer {
        TransferCharacteristics::Smpte2084 => 10_000.0,
        TransferCharacteristics::Hlg => 1_000.0,
        _ => return,
    };
    if profile.color_space != moxcms::DataColorSpace::Rgb || profile.profile_volume().is_none() {
        return;
    }
    let matrix = profile
        .transform_matrix(srgb)
        .v
        .map(|row| row.map(|v| v as f32));
    let linear: [f32; 256] =
        std::array::from_fn(|i| (peak * transfer.linearize(i as f64 / 255.0)) as f32);
    static ENCODE: LazyLock<[u8; 4097]> = LazyLock::new(|| {
        std::array::from_fn(|i| {
            (TransferCharacteristics::Srgb.gamma(i as f64 / 4096.0) * 255.0).round() as u8
        })
    });
    let encode = &*ENCODE;
    for px in samples.chunks_exact_mut(channels) {
        let [r, g, b] = [px[0], px[1], px[2]].map(|v| linear[v as usize]);
        let rgb = matrix.map(|[a, b1, c]| a * r + b1 * g + c * b);
        let [r, g, b] = rgb;
        let y = (0.2126 * r + 0.7152 * g + 0.0722 * b).max(0.0);

        // Reinhard on linear luminance, with 100 cd/m² as the SDR reference.
        // Pull out-of-gamut colors toward neutral just enough to fit after
        // compression instead of clipping each channel (which shifts hue).
        const WHITE: f32 = 100.0;
        let high = r.max(g).max(b) - y;
        let low = r.min(g).min(b);
        let mut chroma = if high > WHITE { WHITE / high } else { 1.0 };
        if low < 0.0 {
            chroma = chroma.min(y / (y - low));
        }
        let scale = 4096.0 / (y + WHITE);
        for (out, value) in px[..3].iter_mut().zip(rgb) {
            let code = (y + (value - y) * chroma) * scale;
            *out = encode[((code + 0.5) as usize).min(4096)];
        }
    }
}

fn apply_preview_icc(picture: &mut DynamicImage, icc: &[u8]) {
    // mpv's bitmap has no source profile. Convert RGB matrix/curve profiles
    // to sRGB; don't guess a color space for missing or invalid metadata.
    let Ok(profile) = ColorProfile::new_from_slice_with_options(
        icc,
        ParsingOptions {
            max_profile_size: 256 * 1024,
            max_allowed_clut_size: 0,
            max_allowed_trc_size: 4096,
        },
    ) else {
        return;
    };
    if profile.lut_a_to_b_perceptual.is_some()
        || profile.lut_a_to_b_colorimetric.is_some()
        || profile.lut_a_to_b_saturation.is_some()
    {
        return;
    }
    let (layout, samples): (_, &mut [u8]) = match picture {
        DynamicImage::ImageRgb8(rgb) => (ColorLayout::Rgb, rgb.as_mut()),
        DynamicImage::ImageRgba8(rgba) => (ColorLayout::Rgba, rgba.as_mut()),
        _ => return,
    };
    static SRGB: LazyLock<ColorProfile> = LazyLock::new(ColorProfile::new_srgb);
    if let Some(transfer @ (TransferCharacteristics::Smpte2084 | TransferCharacteristics::Hlg)) =
        profile.cicp.map(|tag| tag.transfer_characteristics)
    {
        let channels = if layout == ColorLayout::Rgb { 3 } else { 4 };
        hdr_to_srgb(samples, channels, &profile, &SRGB, transfer);
        return;
    }
    if let Ok(transform) = profile.create_in_place_transform_8bit(
        layout,
        &SRGB,
        moxcms::TransformOptions {
            allow_use_cicp_transfer: false,
            ..Default::default()
        },
    ) {
        let _ = transform.transform(samples);
    }
}

fn scale_alpha(channel: u8, alpha: u8) -> u8 {
    ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8
}

fn decode(bytes: &[u8], mut bounds: (u32, u32)) -> Option<DynamicImage> {
    let mut decoder = decoder(bytes)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let icc = match decoder.color_type() {
        ColorType::Rgb8 | ColorType::Rgba8 if bytes.starts_with(b"RIFF") => {
            webp_icc(bytes).map(Cow::Borrowed)
        }
        ColorType::Rgb8 | ColorType::Rgba8 => decoder.icc_profile().ok().flatten().map(Cow::Owned),
        _ => None,
    };
    if matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    ) {
        bounds = (bounds.1, bounds.0);
    }
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(icc) = icc {
        apply_preview_icc(&mut picture, &icc);
    }
    // Filters sample channels independently. Premultiply after color conversion
    // so transparent RGB cannot bleed into the foreground or the backdrop.
    if picture.has_alpha() {
        let mut rgba = picture.into_rgba8();
        for px in rgba.pixels_mut() {
            let alpha = px[3];
            if alpha != 255 {
                for channel in &mut px.0[..3] {
                    *channel = scale_alpha(*channel, alpha);
                }
            }
        }
        picture = DynamicImage::ImageRgba8(rgba);
    }
    // Downsample before rotation or retaining another tile. The box filter
    // doesn't build the float raster used by the generic resampling path.
    if picture.width() > bounds.0 || picture.height() > bounds.1 {
        picture = picture.thumbnail(bounds.0, bounds.1);
    }
    picture.apply_orientation(orientation);
    Some(picture)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    Auto,
    Pan,
    Fit,
    Pair,
    Mosaic,
    Frame,
    Memories,
    Music,
    Ambient,
}

impl Layout {
    pub(super) fn parse(text: &str) -> Self {
        match text {
            "" | "pan" => Self::Pan,
            "fit" | "camera" => Self::Fit,
            "pair" => Self::Pair,
            "mosaic" => Self::Mosaic,
            "frame" => Self::Frame,
            "memories" => Self::Memories,
            "music" => Self::Music,
            "ambient" => Self::Ambient,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    size: (u32, u32),
    layout: Layout,
    light: bool,
    still_at: Option<u64>,
    drm_pan: bool,
}

impl Target {
    pub(super) fn new(size: (u32, u32), layout: Layout, light: bool, gpu: bool) -> Self {
        let cap = match (layout, gpu) {
            (Layout::Pan, false) => (640, 360),
            (_, false) | (Layout::Pan, true) => (1280, 720),
            (_, true) => (1920, 1080),
        };
        Self {
            size: contained(size, (size.0.min(cap.0), size.1.min(cap.1))),
            layout,
            light,
            still_at: None,
            drm_pan: false,
        }
    }

    pub(super) fn drm_pan(size: (u32, u32), light: bool) -> Self {
        // Keep VC4's scaler active: a 1:1 axis ignores the fractional
        // origin. Leave the existing resolution cap in place.
        let below = |n: u32| (n.saturating_sub(1) & !1).max(2);
        let mut target = Self::new(size, Layout::Pan, light, true);
        let limit = (
            target.size.0.min(below(size.0)),
            target.size.1.min(below(size.1)),
        );
        if target.size != limit {
            target.size = contained(size, limit);
        }
        target.drm_pan = true;
        target
    }

    pub(super) fn still(size: (u32, u32), at: u64) -> Self {
        // Cap at the FFmpeg preview size and let mpv scale to the display.
        Self {
            size: contained(size, (size.0.min(960), size.1.min(540))),
            layout: Layout::Fit,
            light: false,
            still_at: Some(at),
            drm_pan: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Request(u64, Target);

pub(super) struct Surface {
    pub path: tempfile::TempPath,
    pub size: (u32, u32),
    pub layout: Layout,
    pub caption: String,
    pub still_at: Option<u64>,
    pub offset: u32,
    pub stride: u32,
    pan: Option<Pan>,
    drm_pan: bool,
}

impl Surface {
    pub(super) fn drm_atlas(&self) -> Option<(u32, u32)> {
        let pan = self.pan.as_ref().filter(|_| self.drm_pan)?;
        Some((self.size.0 + pan.travel.0, self.size.1 + pan.travel.1))
    }

    pub(super) fn drm_origin(&self, position: PanPosition) -> (u32, u32) {
        let pan = self.pan.as_ref().expect("DRM photo surface");
        let (x, y) = pan.origin(position.elapsed, position.mode == PanMode::Reduced);
        // The load and legacy move commands still require 4:2:0 alignment.
        ((x + 1) & !1, (y + 1) & !1)
    }

    pub(super) fn drm_pan_args(&self, position: PanPosition) -> [u64; 4] {
        let pan = self.pan.as_ref().expect("DRM photo surface");
        if position.mode == PanMode::Reduced {
            return [1, 2, 0, 1];
        }
        let elapsed = position.elapsed.as_millis() as u64;
        let (elapsed, interval) = if let Some(interval) = pan.interval {
            let interval = interval.as_millis() as u64;
            (elapsed.min(interval), interval)
        } else {
            (elapsed % (2 * Pan::MANUAL_TRAVEL.as_millis() as u64), 0)
        };
        [
            elapsed,
            interval,
            u64::from(pan.reverse()),
            u64::from(position.mode == PanMode::Held),
        ]
    }

    pub(super) fn pan_cadence(&self, position: PanPosition, rate: PanRate) -> Option<Duration> {
        if position.mode == PanMode::Playing {
            self.pan.as_ref()?.cadence(position.elapsed, rate)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PanMode {
    Playing,
    Held,
    Reduced,
}

#[derive(Clone, Copy)]
pub(super) struct PanPosition {
    elapsed: Duration,
    pub(super) mode: PanMode,
}

impl PanPosition {
    fn new(elapsed: Duration, held: bool, reduced: bool) -> Self {
        Self {
            elapsed,
            mode: if reduced {
                PanMode::Reduced
            } else if held {
                PanMode::Held
            } else {
                PanMode::Playing
            },
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PanRate {
    Software,
    Gpu,
    Drm,
}

struct Pan {
    travel: (u32, u32),
    serial: u64,
    interval: Option<Duration>,
}

impl Pan {
    const MANUAL_TRAVEL: Duration = Duration::from_secs(20);

    fn reverse(&self) -> bool {
        self.serial % 2 == 0
    }

    fn origin(&self, elapsed: Duration, reduced: bool) -> (u32, u32) {
        let mut phase = if reduced {
            0.5
        } else if let Some(interval) = self.interval {
            (elapsed.as_secs_f64() / interval.as_secs_f64()).min(1.0)
        } else {
            let time = (elapsed.as_secs_f64() / Self::MANUAL_TRAVEL.as_secs_f64()) % 2.0;
            1.0 - (1.0 - time).abs()
        };
        // Ease into/out of each corner, including the turns of an untimed slide.
        phase = phase * phase * (3.0 - 2.0 * phase);
        if self.reverse() {
            phase = 1.0 - phase;
        }
        let x = (f64::from(self.travel.0) * phase).round() as u32;
        let y = (f64::from(self.travel.1) * phase).round() as u32;
        (x, y)
    }

    fn offset(&self, elapsed: Duration, reduced: bool, stride: u32) -> u32 {
        let (x, y) = self.origin(elapsed, reduced);
        x * 4 + y * stride
    }

    fn cadence(&self, elapsed: Duration, rate: PanRate) -> Option<Duration> {
        let until_end = self
            .interval
            .map(|interval| interval.saturating_sub(elapsed));
        if until_end == Some(Duration::ZERO) {
            return None;
        }
        let steps = self.travel.0.max(self.travel.1);
        let (budget, steps) = match rate {
            PanRate::Software => (Duration::from_millis(50), steps),
            PanRate::Gpu => (Duration::from_millis(33), steps),
            PanRate::Drm => (Duration::from_nanos(1_000_000_000 / 60), steps / 2),
        };
        // At long intervals there is no point sampling far more often than
        // the crop can advance by one texel, even through the fastest part.
        let per_texel = self
            .interval
            .unwrap_or(Self::MANUAL_TRAVEL)
            .checked_div(steps * 2)?;
        let period = budget.max(per_texel);
        Some(until_end.map_or(period, |remaining| period.min(remaining)))
    }
}

#[derive(Default)]
struct PanClock {
    elapsed: Duration,
    running: Option<Instant>,
    serial: Option<u64>,
}

impl PanClock {
    fn elapsed(&mut self, now: Instant, held: bool) -> Duration {
        if let Some(since) = self.running.take() {
            self.elapsed += now.saturating_duration_since(since);
        }
        self.running = (!held).then_some(now);
        self.elapsed
    }
}

struct Work {
    request: Request,
    cancel: CancellationToken,
    job: JoinHandle<Option<Surface>>,
}

struct Fade {
    start: Instant,
    next: Option<Surface>,
}

/// At most one compositing job is running. Superseded jobs never get presented,
/// and a rapid remote skip does not leave a queue of expensive decodes behind.
#[derive(Default)]
pub(super) struct Layer {
    frame: Option<Arc<Frame>>,
    serial: u64,
    attempted: Option<Request>,
    work: Option<Work>,
    fade: Option<Fade>,
    pan_clock: PanClock,
    pub front: Option<Surface>,
    pub failed: bool,
}

impl Layer {
    pub(super) fn set(&mut self, frame: Option<Frame>) {
        if frame.is_none() {
            self.front = None;
            self.pan_clock = PanClock::default();
        }
        self.frame = frame.map(Arc::new);
        self.serial = self.serial.wrapping_add(1);
        self.cancel();
    }

    fn cancel(&mut self) {
        if let Some(work) = &self.work {
            work.cancel.cancel();
        }
        self.attempted = None;
        self.fade = None;
        self.failed = false;
    }

    pub(super) fn detach(&mut self) {
        self.cancel();
        self.front = None;
    }

    pub(super) fn layout(&self) -> Option<Layout> {
        self.frame
            .as_ref()
            .map(|frame| Layout::parse(&frame.layout))
    }

    pub(super) fn set_pan_held(&mut self, now: Instant, held: bool) {
        self.pan_clock.elapsed(now, held);
    }

    pub(super) fn pan_position(
        &mut self,
        now: Instant,
        held: bool,
        reduced: bool,
        visible: bool,
    ) -> Option<PanPosition> {
        let pan = self.front.as_ref()?.pan.as_ref()?;
        // The clock belongs to the displayed slide. Keep moving the previous
        // image during composition; do not start a new one until its upload
        // finishes. Reloads of the same slide keep their phase.
        if self.pan_clock.serial != Some(pan.serial) {
            if !visible {
                return Some(PanPosition::new(Duration::ZERO, held, reduced));
            }
            self.pan_clock = PanClock {
                serial: Some(pan.serial),
                ..PanClock::default()
            };
        }
        Some(PanPosition::new(
            self.pan_clock.elapsed(now, held),
            held,
            reduced,
        ))
    }

    pub(super) fn pan(
        &mut self,
        now: Instant,
        held: bool,
        reduced: bool,
        rate: PanRate,
    ) -> Option<Duration> {
        let position = self.pan_position(now, held, reduced, true)?;
        let front = self.front.as_mut()?;
        let pan = front.pan.as_ref()?;
        front.offset = pan.offset(
            position.elapsed,
            position.mode == PanMode::Reduced,
            front.stride,
        );
        front.pan_cadence(position, rate)
    }

    pub(super) async fn update(
        &mut self,
        target: Target,
        runtime: &Path,
        now: Instant,
        motion: bool,
        cpu_room: impl FnOnce() -> bool,
    ) -> Option<usize> {
        let request = Request(self.serial, target);
        if self.attempted.is_some_and(|last| last != request) {
            self.cancel();
        }
        if self
            .work
            .as_ref()
            .is_some_and(|work| work.job.is_finished())
        {
            let work = self.work.take().expect("job is finished");
            let result = work.job.await.ok().flatten();
            if work.request == request && !work.cancel.is_cancelled() {
                self.failed = result.is_none();
                if let Some(next) = result {
                    let fade = motion
                        && self.front.as_ref().is_some_and(|front| {
                            front.layout == next.layout
                                && (front.layout == Layout::Pan || front.size == next.size)
                        })
                        && self
                            .frame
                            .as_ref()
                            .is_some_and(|frame| frame.transition == "fade")
                        && cpu_room();
                    if fade {
                        self.fade = Some(Fade {
                            start: now,
                            next: Some(next),
                        });
                    } else {
                        self.front = Some(next);
                    }
                } else if target.still_at.is_none() {
                    self.front = None;
                }
            }
        }
        if self.work.is_none()
            && self.attempted != Some(request)
            && let Some(frame) = self.frame.clone()
        {
            let runtime = PathBuf::from(runtime);
            let cancel = CancellationToken::new();
            let token = cancel.clone();
            self.work = Some(Work {
                request,
                cancel,
                job: tokio::task::spawn_blocking(move || {
                    compose(&frame, request, &runtime, &token)
                }),
            });
            self.attempted = Some(request);
        }
        let fade = self.fade.as_mut()?;
        let elapsed = now.duration_since(fade.start);
        if !motion || elapsed >= Duration::from_millis(100) {
            if let Some(next) = fade.next.take() {
                self.front = Some(next);
            }
        }
        if !motion || elapsed >= Duration::from_millis(300) {
            self.fade = None;
            None
        } else {
            // Use one small premultiplied veil over the bitmap, not a series
            // of full-frame blends or video frames on the audio playback path.
            Some(if elapsed < Duration::from_millis(200) {
                0
            } else {
                2
            })
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        self.cancel();
    }
}

type Region = (u32, u32, u32, u32);

fn contained((w, h): (u32, u32), (dw, dh): (u32, u32)) -> (u32, u32) {
    if u64::from(w) * u64::from(dh) > u64::from(h) * u64::from(dw) {
        (
            dw,
            (u64::from(h) * u64::from(dw) / u64::from(w)).max(1) as u32,
        )
    } else {
        (
            (u64::from(w) * u64::from(dh) / u64::from(h)).max(1) as u32,
            dh,
        )
    }
}

fn bg(light: bool) -> Rgba<u8> {
    if light {
        Rgba([229, 223, 212, 255])
    } else {
        Rgba([15, 19, 25, 255])
    }
}

fn over_opaque(source: Rgba<u8>, mut base: Rgba<u8>) -> Rgba<u8> {
    let alpha = source[3];
    if alpha == 255 {
        return source;
    }
    if alpha != 0 {
        for c in 0..3 {
            base[c] = source[c] + scale_alpha(base[c], 255 - alpha);
        }
    }
    base
}

fn paste(canvas: &mut RgbaImage, photo: &DynamicImage, (x, y, w, h): Region) {
    let (fw, fh) = contained((photo.width(), photo.height()), (w, h));
    let (x, y) = (x + (w - fw) / 2, y + (h - fh) / 2);
    let scaled;
    let photo = if (photo.width(), photo.height()) == (fw, fh) {
        photo
    } else {
        scaled = photo.resize_exact(fw, fh, imageops::FilterType::Triangle);
        &scaled
    };
    if let Some(rgba) = photo.as_rgba8() {
        for (dest, source) in canvas.rows_mut().skip(y as usize).zip(rgba.rows()) {
            for (dest, source) in dest.skip(x as usize).zip(source) {
                *dest = over_opaque(*source, *dest);
            }
        }
    } else {
        imageops::overlay(canvas, photo, i64::from(x), i64::from(y));
    }
}

fn backdrop(photo: &DynamicImage, target: Target) -> RgbaImage {
    let (w, h) = target.size;
    let (bw, bh) = contained((w, h), (64, 40));
    let tiny = photo
        .resize_to_fill(bw, bh, imageops::FilterType::Triangle)
        .into_rgba8();
    let mut wash = imageops::blur(&tiny, 4.0);
    let base = bg(target.light);
    for px in wash.pixels_mut() {
        *px = over_opaque(*px, base);
        for c in 0..3 {
            px[c] = ((2 * u16::from(px[c]) + 3 * u16::from(base[c])) / 5) as u8;
        }
    }
    imageops::resize(&wash, w, h, imageops::FilterType::Triangle)
}

fn fill(canvas: &mut RgbaImage, (x, y, w, h): Region, color: Rgba<u8>) {
    for row in canvas.rows_mut().skip(y as usize).take(h as usize) {
        for pixel in row.skip(x as usize).take(w as usize) {
            *pixel = color;
        }
    }
}

fn photo_mat(canvas: &mut RgbaImage, (x, y, w, h): Region, light: bool) {
    let (edge, paper) = if light {
        (Rgba([109, 93, 73, 255]), Rgba([249, 246, 239, 255]))
    } else {
        (Rgba([88, 79, 70, 255]), Rgba([41, 38, 36, 255]))
    };
    fill(canvas, (x, y, w, h), edge);
    fill(canvas, (x + 1, y + 1, w - 2, h - 2), paper);
}

fn pair(canvas: &mut RgbaImage, first: &DynamicImage, second: &DynamicImage, gap: u32) {
    let (w, h) = canvas.dimensions();
    let (tile_w, tile_h) = ((w - 3 * gap) / 2, h - 2 * gap);
    let widths = [first, second].map(|im| contained((im.width(), im.height()), (tile_w, tile_h)).0);
    let start = (w - widths[0] - gap - widths[1]) / 2;
    paste(canvas, first, (start, gap, widths[0], tile_h));
    paste(
        canvas,
        second,
        (start + widths[0] + gap, gap, widths[1], tile_h),
    );
}

fn pan_atlas(photo: DynamicImage, target: Target) -> (RgbaImage, (u32, u32)) {
    let (pw, ph) = (photo.width(), photo.height());
    let (w, h) = (f64::from(target.size.0), f64::from(target.size.1));
    let cover = 1.10 * (w / f64::from(pw)).max(h / f64::from(ph));
    let full = (f64::from(pw) * cover, f64::from(ph) * cover);
    // Keep both opposing corners, including the head and feet of a portrait.
    // Reduce atlas and viewport together rather than discarding distant edges
    // or allocating an unbounded overscan surface for a mismatched aspect.
    let downscale = 1.0_f64
        .min(2048.0 / full.0.max(full.1))
        .min((2.5 * w * h / (full.0 * full.1)).sqrt());
    let pixels = |extent: f64| {
        let scaled = extent * downscale;
        if target.drm_pan {
            2 * (scaled / 2.0).round().max(1.0) as u32
        } else {
            scaled.max(1.0) as u32
        }
    };
    let (aw, ah) = (pixels(full.0), pixels(full.1));
    let atlas = if (aw, ah) == (pw, ph) {
        photo.into_rgba8()
    } else {
        photo
            .resize_exact(aw, ah, imageops::FilterType::Triangle)
            .into_rgba8()
    };
    (atlas, (pixels(w).min(aw), pixels(h).min(ah)))
}

fn compose(
    frame: &Frame,
    Request(serial, target): Request,
    runtime: &Path,
    cancel: &CancellationToken,
) -> Option<Surface> {
    if cancel.is_cancelled() {
        return None;
    }
    let (w, h) = target.size;
    let layout = target.layout;
    let gap = (w.min(h) / 38).max(1);
    let mut photos = frame.images.iter().take(4);
    let primary = photos.next()?;
    let framed = w >= 32 && h >= 32 && matches!(layout, Layout::Frame | Layout::Ambient);
    let mosaic = w >= 32 && h >= 32 && layout == Layout::Mosaic && photos.len() > 0;
    let margin = gap * 2;
    let mat = (w.min(h) / 24).max(3);
    let lead = w * 3 / 5;
    let bounds = if layout == Layout::Pan {
        // Keep enough pixels for a cover crop even when the photo and screen
        // have opposite orientations. The preview decoder already bounds RAM.
        (MAX_DECODE_SIDE, MAX_DECODE_SIDE)
    } else if framed {
        (w - 2 * (margin + mat), h - 2 * (margin + mat))
    } else if mosaic {
        (lead - 2 * gap, h - 2 * gap)
    } else {
        target.size
    };
    let first = if frame.layout == "camera" {
        crate::live::still::decode_jpeg(primary, bounds)?
    } else {
        decode(primary, bounds)?
    };
    let second = if w >= 32
        && h >= 32
        && (layout == Layout::Pair || (layout == Layout::Auto && first.height() > first.width()))
        && !cancel.is_cancelled()
    {
        photos
            .next()
            .and_then(|bytes| decode(bytes, ((w - 3 * gap) / 2, h - 2 * gap)))
            .filter(|photo| layout == Layout::Pair || photo.height() > photo.width())
    } else {
        None
    };
    let mut pan = None;
    let mut size = target.size;
    let mut canvas = if layout == Layout::Pan {
        let (atlas, viewport) = pan_atlas(first, target);
        size = viewport;
        pan = Some(Pan {
            travel: (atlas.width() - viewport.0, atlas.height() - viewport.1),
            serial,
            interval: frame.interval,
        });
        atlas
    } else if !framed
        && !mosaic
        && second.is_none()
        && (first.width(), first.height()) == target.size
        && !first.color().has_alpha()
    {
        first.into_rgba8()
    } else {
        let (fw, fh) = contained((first.width(), first.height()), (w, h));
        let blur = matches!(
            layout,
            Layout::Auto | Layout::Pair | Layout::Memories | Layout::Music
        ) && (second.is_some() || fw * fh < w * h * 9 / 10);
        let mut canvas = if blur {
            backdrop(&first, target)
        } else {
            let fill = if target.still_at.is_some() {
                Rgba([0, 0, 0, 255])
            } else {
                bg(target.light)
            };
            RgbaImage::from_pixel(w, h, fill)
        };
        if framed {
            photo_mat(
                &mut canvas,
                (margin, margin, w - 2 * margin, h - 2 * margin),
                target.light,
            );
            paste(
                &mut canvas,
                &first,
                (margin + mat, margin + mat, bounds.0, bounds.1),
            );
        } else if mosaic {
            paste(&mut canvas, &first, (gap, gap, bounds.0, bounds.1));
            drop(first);
            let count = photos.len() as u32;
            let stack_h = h - (count + 1) * gap;
            let tile = (w - lead - gap, stack_h / count);
            for (i, bytes) in photos.enumerate() {
                if cancel.is_cancelled() {
                    return None;
                }
                if let Some(photo) = decode(bytes, tile) {
                    let y = gap + i as u32 * (tile.1 + gap);
                    paste(&mut canvas, &photo, (lead, y, tile.0, tile.1));
                }
            }
        } else if let Some(second) = second {
            pair(&mut canvas, &first, &second, gap);
        } else {
            paste(&mut canvas, &first, (0, 0, w, h));
        }
        canvas
    };
    if cancel.is_cancelled() {
        return None;
    }
    // Runtime-only, owner-readable storage. mpv imports premultiplied BGRA.
    // Other layouts already composite over a mat; Pan still has source alpha.
    let base = bg(target.light);
    for px in canvas.pixels_mut() {
        if px[3] != 255 {
            *px = over_opaque(*px, base);
        }
        px.0.swap(0, 2);
    }
    let mut file = tempfile::Builder::new()
        .prefix("photo-")
        .tempfile_in(runtime)
        .ok()?;
    let stride = canvas.width() * 4;
    file.write_all(canvas.as_raw()).ok()?;
    if let Some(pan) = &pan {
        // Keep the far-right viewport readable by overlay-add; the native
        // converter also needs a few addressable bytes past the full atlas.
        let pad = (pan.travel.0 * 4).max(if target.drm_pan { 64 } else { 0 });
        if pad != 0 {
            file.as_file()
                .set_len(canvas.as_raw().len() as u64 + u64::from(pad))
                .ok()?;
        }
    }
    (!cancel.is_cancelled()).then(|| Surface {
        path: file.into_temp_path(),
        size,
        layout,
        caption: frame.caption.clone(),
        still_at: target.still_at,
        offset: 0,
        stride,
        pan,
        drm_pan: target.drm_pan,
    })
}

#[cfg(test)]
mod tests {
    use image::{ExtendedColorType, ImageEncoder as _, codecs::webp::WebPEncoder};

    use super::*;

    fn fixture(w: u32, h: u32, color: Rgba<u8>) -> Bytes {
        let mut bytes = Cursor::new(Vec::new());
        RgbaImage::from_pixel(w, h, color)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner().into()
    }

    fn composed_pixels(bytes: Bytes, size: (u32, u32), layout: Layout) -> Vec<u8> {
        let runtime = tempfile::tempdir().unwrap();
        let surface = compose(
            &Frame {
                images: vec![bytes],
                layout: String::new(),
                transition: String::new(),
                caption: String::new(),
                interval: None,
            },
            Request(1, Target::new(size, layout, false, false)),
            runtime.path(),
            &CancellationToken::new(),
        )
        .unwrap();
        std::fs::read(&surface.path).unwrap()
    }

    #[test]
    fn webp_profile_is_converted_to_overlay_srgb_without_changing_alpha() {
        let pixels = |icc: Option<Vec<u8>>| {
            let mut webp = Vec::new();
            let mut encoder = WebPEncoder::new_lossless(&mut webp);
            if let Some(icc) = icc {
                encoder.set_icc_profile(icc).unwrap();
            }
            encoder
                .encode(
                    &[170, 80, 40, 255, 170, 80, 40, 128],
                    2,
                    1,
                    ExtendedColorType::Rgba8,
                )
                .unwrap();
            composed_pixels(webp.into(), (2, 1), Layout::Fit)
        };

        // Display P3 [170, 80, 40] maps to sRGB [183, 73, 24]. The second
        // patch shows the same color at half opacity over the dark mat.
        let tagged: [u8; 8] = pixels(Some(ColorProfile::new_display_p3().encode().unwrap()))
            .try_into()
            .unwrap();
        for (got, expected) in tagged.into_iter().zip([24, 73, 183, 255, 24, 46, 99, 255]) {
            assert!(got.abs_diff(expected) <= 1, "wrong BGRA paint: {tagged:?}");
        }
        let untagged = [40, 80, 170, 255, 32, 49, 92, 255];
        assert_eq!(pixels(None), untagged);
        assert_eq!(pixels(Some(b"invalid ICC".to_vec())), untagged);
    }

    #[test]
    fn hdr_previews_map_reference_white_and_highlights_to_sdr_before_compositing() {
        // PQ code 148 and HLG code 191 both represent about 203 cd/m².
        // They should display as the same neutral, with room for highlights.
        for (profile, white, peak) in [
            (ColorProfile::new_bt2020_pq(), 148, 254),
            (ColorProfile::new_bt2020_hlg(), 191, 245),
        ] {
            let mut webp = Vec::new();
            let mut encoder = WebPEncoder::new_lossless(&mut webp);
            encoder.set_icc_profile(profile.encode().unwrap()).unwrap();
            encoder
                .encode(
                    &[
                        0, 0, 0, 255, white, white, white, 255, 255, 255, 255, 255, white, white,
                        white, 128, white, 0, 0, 255,
                    ],
                    5,
                    1,
                    ExtendedColorType::Rgba8,
                )
                .unwrap();
            let pixels = composed_pixels(webp.into(), (5, 1), Layout::Fit);
            assert_eq!(pixels[..4], [0, 0, 0, 255]);
            for (p, value) in [(&pixels[4..7], 214), (&pixels[8..11], peak)] {
                assert!(p.iter().all(|c| c.abs_diff(value) <= 2), "{pixels:?}");
            }
            assert!(pixels[12].abs_diff(120) <= 2 && pixels[15] == 255);
            // Rec.2020 reference red has Y=0.2627, above the 0.2126
            // maximum of pure sRGB red. Preserve luminance and hue by
            // reducing saturation, not by clipping to [255, 0, 0].
            for (got, expected) in pixels[16..19].iter().zip([128, 114, 255]) {
                assert!(got.abs_diff(expected) <= 4, "{pixels:?}");
            }
        }
    }

    #[test]
    fn resizing_does_not_bleed_fully_transparent_rgb_into_a_photo() {
        let image = RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 0]).unwrap();
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        assert_eq!(
            composed_pixels(png.into_inner().into(), (1, 1), Layout::Fit),
            [12, 9, 135, 255]
        );
    }

    #[test]
    fn blurred_backdrop_does_not_reveal_fully_transparent_rgb() {
        let raw = composed_pixels(
            fixture(1, 16, Rgba([255, 0, 255, 0])),
            (32, 16),
            Layout::Auto,
        );
        assert!(raw.chunks_exact(4).all(|px| px == [25, 19, 15, 255]));
    }

    #[test]
    fn photo_pan_covers_the_screen_and_exposes_a_diagonal_crop_of_a_portrait() {
        let runtime = tempfile::tempdir().unwrap();
        let portrait =
            image::RgbImage::from_fn(64, 128, |x, y| image::Rgb([x as u8 * 2, y as u8 * 2, 100]));
        let mut png = Cursor::new(Vec::new());
        portrait
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let interval = Duration::from_secs(8);
        let mut layer = Layer::default();
        let frame = Frame {
            images: vec![png.into_inner().into()],
            layout: "pan".into(),
            transition: "cut".into(),
            caption: String::new(),
            interval: Some(interval),
        };
        let request = Request(1, Target::new((96, 54), Layout::Pan, false, false));
        layer.front = compose(&frame, request, runtime.path(), &CancellationToken::new());
        layer.serial = 1;
        let now = Instant::now();
        layer.pan(now, false, false, PanRate::Software);
        let surface = layer.front.as_ref().unwrap();
        let original = surface.offset;
        let size = surface.size;
        let stride = surface.stride as usize;
        let raw = std::fs::read(&surface.path).unwrap();
        let center = |offset: u32| {
            let at = offset as usize + stride * (size.1 / 2) as usize + (size.0 / 2 * 4) as usize;
            &raw[at..at + 4]
        };

        // Hold partway through the slide, then resume without skipping ahead.
        let paused = now + Duration::from_secs(2);
        assert!(layer.pan(paused, true, false, PanRate::Software).is_none());
        let held = layer.front.as_ref().unwrap().offset;
        assert!(held > original);
        let resume = now + Duration::from_secs(30);
        layer.pan(resume, false, false, PanRate::Software);
        assert_eq!(layer.front.as_ref().unwrap().offset, held);
        assert!(
            layer
                .pan(
                    resume + interval - (paused - now),
                    false,
                    false,
                    PanRate::Software
                )
                .is_none()
        );
        let far = layer.front.as_ref().unwrap().offset;
        assert!(far > held);
        assert!(far as usize + size.1 as usize * stride <= raw.len());
        // Both axes move and samples at the edges are photo pixels, not bars.
        let (start, end) = (center(original), center(far));
        assert!(end[1] > start[1] && end[2] > start[2]);
        assert!(raw[original as usize + 1] <= 2);
        let bottom_right =
            far as usize + (size.1 - 1) as usize * stride + (size.0 - 1) as usize * 4;
        assert!(raw[bottom_right + 1] >= 250);
        for offset in [original, held, far] {
            for y in [0, size.1 - 1] {
                for x in [0, size.0 - 1] {
                    let at = offset as usize + y as usize * stride + (x * 4) as usize;
                    assert_eq!((raw[at], raw[at + 3]), (100, 255));
                }
            }
        }
        // A square motion in screen pixels follows the same source scale on
        // both axes; a stretched portrait would fail this gradient check.
        let difference = |index: usize, delta: usize| {
            let at = original as usize + 8 * stride + 8 * 4 + index;
            raw[at + delta].abs_diff(raw[at])
        };
        assert!(difference(1, 16 * stride).abs_diff(difference(2, 16 * 4)) <= 2);
    }

    #[test]
    fn photo_pan_extreme_aspects_stay_within_the_atlas_budget() {
        let photo = DynamicImage::ImageRgb8(image::RgbImage::from_fn(1600, 40, |x, _| {
            image::Rgb([(x / 8) as u8, 0, 0])
        }));
        let target = Target::new((1080, 1920), Layout::Pan, false, false);
        let (atlas, (w, h)) = pan_atlas(photo, target);
        assert!(atlas.width() <= 2048);
        assert!(atlas.width() * atlas.height() * 2 <= target.size.0 * target.size.1 * 5);
        assert!(atlas.width() > w && atlas.height() > h);
        assert!(atlas.get_pixel(0, 0)[0] <= 2);
        assert!(atlas.get_pixel(atlas.width() - 1, atlas.height() - 1)[0] >= 197);
    }

    #[test]
    fn photo_pan_manual_turns_smoothly_and_reduced_motion_centers() {
        let pan = Pan {
            travel: (32, 16),
            serial: 1,
            interval: None,
        };
        let stride = 256;
        let start = pan.offset(Duration::ZERO, false, stride);
        let opposite = pan.offset(Pan::MANUAL_TRAVEL, false, stride);
        let center = pan.offset(Pan::MANUAL_TRAVEL / 2, false, stride);
        assert!(start < center && center < opposite);
        assert_eq!(center, pan.offset(Duration::ZERO, true, stride));
        assert_eq!(
            center,
            pan.offset(Pan::MANUAL_TRAVEL * 3 / 2, false, stride)
        );
        assert_eq!(start, pan.offset(Pan::MANUAL_TRAVEL * 2, false, stride));
        assert_eq!(
            opposite,
            Pan { serial: 2, ..pan }.offset(Duration::ZERO, false, stride)
        );
    }

    #[test]
    fn drm_pan_keeps_legacy_origins_aligned_and_preserves_the_atlas_budget() {
        let runtime = tempfile::tempdir().unwrap();
        let compose_pan = |target| {
            compose(
                &Frame {
                    images: vec![fixture(270, 480, Rgba([180, 90, 45, 255]))],
                    layout: "pan".into(),
                    transition: "cut".into(),
                    caption: String::new(),
                    interval: Some(Duration::from_secs(8)),
                },
                Request(1, target),
                runtime.path(),
                &CancellationToken::new(),
            )
            .unwrap()
        };
        let raster = (1920, 1080);
        let generic = compose_pan(Target::new(raster, Layout::Pan, false, false));
        let photo = compose_pan(Target::drm_pan(raster, false));
        let atlas = photo.drm_atlas().unwrap();
        let origin = |elapsed| photo.drm_origin(PanPosition::new(elapsed, false, false));
        assert_eq!(origin(Duration::ZERO), (0, 0));
        assert!(photo.size.0 >= generic.size.0 && photo.size.1 >= generic.size.1);
        assert!(atlas.0 <= 2048 && atlas.1 <= 2048);
        let pan = photo.pan.as_ref().unwrap();
        assert!(
            pan.cadence(Duration::from_secs(4), PanRate::Drm).unwrap()
                < pan
                    .cadence(Duration::from_secs(4), PanRate::Software)
                    .unwrap()
        );
        let (x, y) = origin(Duration::from_secs(3));
        assert_eq!((x | y | photo.size.0 | photo.size.1) & 1, 0);
        assert!(x > 0 && y > 0 && x + photo.size.0 < atlas.0 && y + photo.size.1 < atlas.1);
        let (x, y) = origin(Duration::from_secs(8));
        assert_eq!((x + photo.size.0, y + photo.size.1), atlas);
    }

    #[test]
    fn drm_pan_enables_fractional_scaling_on_both_axes_without_a_large_crop_reduction() {
        for (w, h) in [(640, 480), (1280, 720), (1279, 719)] {
            let photo = DynamicImage::new_rgb8(160, 90);
            let (_, (crop_w, crop_h)) = pan_atlas(photo, Target::drm_pan((w, h), false));
            assert!((w - 4..w).contains(&crop_w));
            assert!((h - 4..h).contains(&crop_h));
            assert_eq!((crop_w | crop_h) & 1, 0);
        }
    }

    #[test]
    fn pan_starts_after_upload_and_continues_while_the_next_slide_is_prepared() {
        let runtime = tempfile::tempdir().unwrap();
        let mut layer = Layer::default();
        let frame = Frame {
            images: vec![fixture(30, 48, Rgba([180, 90, 45, 255]))],
            layout: "pan".into(),
            transition: "cut".into(),
            caption: String::new(),
            interval: Some(Duration::from_secs(12)),
        };
        let request = Request(1, Target::drm_pan((64, 36), false));
        layer.serial = 1;
        layer.front = compose(&frame, request, runtime.path(), &CancellationToken::new());
        let now = Instant::now();
        layer.set_pan_held(now, false);
        let sample = |layer: &mut Layer, seconds, visible| {
            let pos = layer
                .pan_position(now + Duration::from_secs(seconds), false, false, visible)
                .unwrap();
            let surface = layer.front.as_ref().unwrap();
            (surface.drm_origin(pos), surface.drm_pan_args(pos))
        };
        assert_eq!(sample(&mut layer, 2, false).0, (0, 0));
        assert_eq!(sample(&mut layer, 3, true), ((0, 0), [0, 12000, 0, 0]));
        assert_eq!(sample(&mut layer, 6, false).1, [3000, 12000, 0, 0]);
        assert_eq!(sample(&mut layer, 7, true).1, [4000, 12000, 0, 0]);
        layer.set(Some(frame));
        assert_eq!(sample(&mut layer, 13, true).1, [10000, 12000, 0, 0]);
        let ((x, y), _) = sample(&mut layer, 15, true);
        let surface = layer.front.as_ref().unwrap();
        assert_eq!(
            Some((x + surface.size.0, y + surface.size.1)),
            surface.drm_atlas()
        );
    }

    #[test]
    fn drm_pan_keeps_the_reversed_ping_pong_phase_after_many_turns() {
        let runtime = tempfile::tempdir().unwrap();
        let surface = compose(
            &Frame {
                images: vec![fixture(32, 18, Rgba([15, 20, 25, 255]))],
                layout: "pan".into(),
                transition: String::new(),
                caption: String::new(),
                interval: None,
            },
            Request(2, Target::drm_pan((64, 36), false)),
            runtime.path(),
            &CancellationToken::new(),
        )
        .unwrap();
        let resumed = PanPosition::new(Duration::from_millis(106_789), false, false);
        assert_eq!(surface.drm_pan_args(resumed), [26_789, 0, 1, 0]);
    }

    #[test]
    fn fit_keeps_a_portrait_uncropped_without_filling_side_bars() {
        let runtime = tempfile::tempdir().unwrap();
        let frame = Frame {
            images: vec![fixture(20, 40, Rgba([200, 80, 60, 255]))],
            layout: "fit".into(),
            transition: "cut".into(),
            caption: String::new(),
            interval: None,
        };
        let surface = compose(
            &frame,
            Request(1, Target::new((80, 40), Layout::Fit, false, false)),
            runtime.path(),
            &CancellationToken::new(),
        )
        .unwrap();
        let raw = std::fs::read(&surface.path).unwrap();
        let row = &raw[..80 * 4];
        assert_eq!(&row[29 * 4..30 * 4], &[25, 19, 15, 255]);
        assert_eq!(&row[30 * 4..31 * 4], &[60, 80, 200, 255]);
        assert_eq!(&row[49 * 4..50 * 4], &[60, 80, 200, 255]);
        assert_eq!(&row[50 * 4..51 * 4], &[25, 19, 15, 255]);
    }

    #[tokio::test]
    async fn still_replacement_keeps_the_last_displayable_frame_and_its_time() {
        let runtime = tempfile::tempdir().unwrap();
        let mut layer = Layer::default();
        for (at, image, expected) in [
            (1000, fixture(32, 18, Rgba([20, 120, 200, 255])), 1000),
            (2000, Bytes::from_static(b"bad"), 1000),
            (3000, fixture(32, 18, Rgba([200, 80, 60, 255])), 3000),
        ] {
            layer.set(Some(Frame {
                images: vec![image],
                layout: "fit".into(),
                transition: String::new(),
                caption: String::new(),
                interval: None,
            }));
            let target = Target::still((64, 36), at);
            layer
                .update(target, runtime.path(), Instant::now(), false, || false)
                .await;
            tokio::time::timeout(Duration::from_secs(2), async {
                let mut tick = tokio::time::interval(Duration::from_millis(1));
                while layer
                    .work
                    .as_ref()
                    .is_some_and(|work| !work.job.is_finished())
                {
                    tick.tick().await;
                }
            })
            .await
            .unwrap();
            layer
                .update(target, runtime.path(), Instant::now(), false, || false)
                .await;
            let surface = layer.front.as_ref().unwrap();
            assert_eq!(surface.still_at, Some(expected));
            let pixels = std::fs::read(&surface.path).unwrap();
            let bgra = if expected == 1000 {
                [200, 120, 20, 255]
            } else {
                [60, 80, 200, 255]
            };
            assert_eq!(pixels[..4], bgra);
            assert_eq!(pixels[pixels.len() - 4..], bgra);
        }
    }

    #[test]
    fn portrait_pair_preserves_distinct_photos_at_the_same_height() {
        let runtime = tempfile::tempdir().unwrap();
        let frame = Frame {
            images: vec![
                fixture(24, 48, Rgba([200, 80, 60, 255])),
                fixture(24, 48, Rgba([20, 120, 200, 255])),
            ],
            layout: "pair".into(),
            transition: "cut".into(),
            caption: String::new(),
            interval: None,
        };
        let surface = compose(
            &frame,
            Request(1, Target::new((96, 48), Layout::Pair, false, false)),
            runtime.path(),
            &CancellationToken::new(),
        )
        .unwrap();
        let raw = std::fs::read(&surface.path).unwrap();
        let pixel = |x: usize, y: usize| &raw[(y * 96 + x) * 4..][..4];
        assert_eq!(pixel(36, 1), &[60, 80, 200, 255]);
        assert_eq!(pixel(59, 1), &[200, 120, 20, 255]);
        assert_eq!(pixel(36, 46), &[60, 80, 200, 255]);
        assert_eq!(pixel(59, 46), &[200, 120, 20, 255]);
        assert_ne!(pixel(47, 24), pixel(36, 24));
        assert_ne!(pixel(47, 24), pixel(59, 24));
    }

    #[test]
    fn preview_probe_rejects_an_oversized_canvas_before_raster_decode() {
        assert!(usable(&fixture(64, 32, Rgba([0, 0, 0, 255]))));
        assert!(!usable(&fixture(
            MAX_DECODE_SIDE + 1,
            1,
            Rgba([0, 0, 0, 255])
        )));
    }
}

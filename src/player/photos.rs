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

fn apply_preview_icc(picture: &mut DynamicImage, icc: &[u8]) {
    // The mpv bitmap has no source profile and is interpreted as sRGB. Limit
    // conversion to SDR RGB matrix/curve profiles; don't guess a color space
    // for missing, invalid, or unsupported metadata.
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
        || profile.cicp.is_some_and(|cicp| {
            matches!(
                cicp.transfer_characteristics,
                TransferCharacteristics::Smpte2084 | TransferCharacteristics::Hlg
            )
        })
    {
        return;
    }
    let (layout, samples): (_, &mut [u8]) = match picture {
        DynamicImage::ImageRgb8(rgb) => (ColorLayout::Rgb, rgb.as_mut()),
        DynamicImage::ImageRgba8(rgba) => (ColorLayout::Rgba, rgba.as_mut()),
        _ => return,
    };
    static SRGB: LazyLock<ColorProfile> = LazyLock::new(ColorProfile::new_srgb);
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
}

impl Target {
    pub(super) fn new(size: (u32, u32), layout: Layout, light: bool, gpu: bool) -> Self {
        let cap = if gpu { (1920, 1080) } else { (1280, 720) };
        Self {
            size: contained(size, (size.0.min(cap.0), size.1.min(cap.1))),
            layout,
            light,
            still_at: None,
        }
    }

    pub(super) fn still(size: (u32, u32), at: u64) -> Self {
        // Cap at the FFmpeg preview size and let mpv scale to the display.
        Self {
            size: contained(size, (size.0.min(960), size.1.min(540))),
            layout: Layout::Fit,
            light: false,
            still_at: Some(at),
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
    pub front: Option<Surface>,
    pub failed: bool,
}

impl Layer {
    pub(super) fn set(&mut self, frame: Option<Frame>) {
        self.frame = frame.map(Arc::new);
        self.serial = self.serial.wrapping_add(1);
        self.cancel();
        if self.frame.is_none() {
            self.front = None;
        }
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
                            front.layout == next.layout && front.size == next.size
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
                job: tokio::task::spawn_blocking(move || compose(&frame, target, &runtime, &token)),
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

fn compose(
    frame: &Frame,
    target: Target,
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
    let bounds = if framed {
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
    let mut canvas = if !framed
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
    // Runtime-only, owner-readable storage. mpv imports premultiplied BGRA;
    // scenes are already opaque so only the channel order needs to change.
    for px in canvas.pixels_mut() {
        px.0.swap(0, 2);
    }
    let mut file = tempfile::Builder::new()
        .prefix("photo-")
        .tempfile_in(runtime)
        .ok()?;
    file.write_all(canvas.as_raw()).ok()?;
    (!cancel.is_cancelled()).then(|| Surface {
        path: file.into_temp_path(),
        size: target.size,
        layout,
        caption: frame.caption.clone(),
        still_at: target.still_at,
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
            },
            Target::new(size, layout, false, false),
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
    fn fit_keeps_a_portrait_uncropped_without_filling_side_bars() {
        let runtime = tempfile::tempdir().unwrap();
        let frame = Frame {
            images: vec![fixture(20, 40, Rgba([200, 80, 60, 255]))],
            layout: "fit".into(),
            transition: "cut".into(),
            caption: String::new(),
        };
        let surface = compose(
            &frame,
            Target::new((80, 40), Layout::Fit, false, false),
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
        };
        let surface = compose(
            &frame,
            Target::new((96, 48), Layout::Pair, false, false),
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

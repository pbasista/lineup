use std::{mem::MaybeUninit, thread, time::Duration};

use anyhow::{Result, bail, ensure};
use image::RgbImage;

use super::{Layout, MAX_PIXELS, Overlay, OverlaySnapshot, Pixels, Plane};

type Byte = MaybeUninit<u8>;

pub(super) fn compose(
    layout: Layout,
    snapshot: &[u8],
    size: (u32, u32),
    osd: Vec<OverlaySnapshot>,
    retained: bool,
    preview: bool,
) -> Result<RgbImage> {
    let (sw, sh) = (size.0 as usize, size.1 as usize);
    ensure!(
        sw > 0 && sh > 0 && sw.checked_mul(sh).is_some_and(|n| n <= MAX_PIXELS),
        "invalid DRM display size"
    );
    let (width, height) = if preview {
        preview_size(size)
    } else {
        (sw, sh)
    };
    let source = Source::new(layout, snapshot);
    let len = width * height * 3;
    let mut rgb = Vec::with_capacity(len);
    let mut pace = Pace::new(retained && sw * sh >= 1920 * 1080);
    source.render(
        &mut rgb.spare_capacity_mut()[..len],
        width,
        height,
        &mut pace,
    );
    // render writes every visible RGB byte, with no row padding.
    unsafe { rgb.set_len(len) };
    let mut rgb =
        RgbImage::from_raw(width as u32, height as u32, rgb).expect("packed RGB image dimensions");
    for OverlaySnapshot {
        rect,
        pixels,
        raw,
        sampled_rows,
    } in osd
    {
        blend_with_pace(rect, &mut rgb, size, pixels, &raw, sampled_rows, &mut pace)?;
    }
    Ok(rgb)
}

// Fit automatic previews within 960x540 before compositing or encoding.
pub(super) fn preview_size((w, h): (u32, u32)) -> (usize, usize) {
    let (w, h) = (u64::from(w), u64::from(h));
    const W: u64 = 960;
    const H: u64 = 540;
    let (w, h) = if w <= W && h <= H {
        (w, h)
    } else if h * W <= w * H {
        (W, (h * W / w).max(1))
    } else {
        ((w * H / h).max(1), H)
    };
    (w as usize, h as usize)
}

pub(super) fn source_pixel(out: usize, source: usize, dest: usize) -> usize {
    (((2 * out as u64 + 1) * source as u64) / (2 * dest as u64)) as usize
}

// First output sample whose center falls at or after this source coordinate.
fn output_edge(src: usize, source: usize, dest: usize) -> usize {
    ((2 * src as u64 * dest as u64).div_ceil(source as u64) / 2) as usize
}

#[derive(Default)]
struct Pace(Option<usize>);

impl Pace {
    // Limit sustained memory traffic on the capture worker, not on the VO.
    // Share the same budget across conversion and all overlay bands.
    const BURST_PIXELS: usize = 1920 * 32;

    fn new(enabled: bool) -> Self {
        Self(enabled.then_some(Self::BURST_PIXELS))
    }

    fn before(&mut self, pixels: usize) {
        if let Some(remaining) = &mut self.0 {
            if *remaining == 0 {
                thread::sleep(Duration::from_millis(1));
                *remaining = Self::BURST_PIXELS;
            }
            *remaining = remaining.saturating_sub(pixels);
        }
    }
}

struct Source<'a> {
    width: usize,
    height: usize,
    raw: &'a [u8],
    pixels: SourcePixels<'a>,
}

#[derive(Clone, Copy)]
enum SourcePixels<'a> {
    Bgra {
        pitch: usize,
        tiled: bool,
    },
    Argb4444(Plane),
    Yuv420 {
        u: &'a [u8],
        v: &'a [u8],
        half_yuv_rows: bool,
    },
}

impl<'a> Source<'a> {
    fn new(layout: Layout, raw: &'a [u8]) -> Self {
        let (width, height) = (layout.width, layout.height);
        let (pixels, raw) = match layout.pixels {
            Pixels::Rgb { plane, tiled } => (
                SourcePixels::Bgra {
                    pitch: plane.pitch,
                    tiled,
                },
                raw,
            ),
            Pixels::Argb4444(plane) => (SourcePixels::Argb4444(plane), raw),
            Pixels::Yuv420(_) => {
                let (y, uv) = raw.split_at(width * height);
                let half_yuv_rows = layout.half_yuv_rows;
                let chroma_rows = if half_yuv_rows {
                    height
                } else {
                    height.div_ceil(2)
                };
                let (u, v) = uv.split_at(width.div_ceil(2) * chroma_rows);
                (
                    SourcePixels::Yuv420 {
                        u,
                        v,
                        half_yuv_rows,
                    },
                    y,
                )
            }
        };
        Self {
            width,
            height,
            raw,
            pixels,
        }
    }

    fn render(&self, rgb: &mut [Byte], width: usize, height: usize, pace: &mut Pace) {
        let stride = width * 3;
        if (width, height) != (self.width, self.height) {
            self.resize(rgb, width, height, pace);
        } else if let SourcePixels::Yuv420 {
            u,
            v,
            half_yuv_rows: false,
        } = self.pixels
        {
            let cw = width.div_ceil(2);
            for (i, dst) in rgb.chunks_mut(2 * stride).enumerate() {
                pace.before(dst.len() / 3);
                let y = &self.raw[2 * i * width..];
                let u = &u[i * cw..][..cw];
                let v = &v[i * cw..][..cw];
                if dst.len() == 2 * stride {
                    let (first, second) = dst.split_at_mut(stride);
                    yuv_rows::<2, false>(
                        [&y[..width], &y[width..][..width]],
                        u,
                        v,
                        [first, second],
                    );
                } else {
                    yuv_rows::<1, false>([&y[..width]], u, v, [dst]);
                }
            }
        } else {
            for (y, dst) in rgb.chunks_exact_mut(stride).enumerate() {
                pace.before(width);
                self.row::<false>(y, dst);
            }
        }
    }

    fn resize(&self, rgb: &mut [Byte], width: usize, height: usize, pace: &mut Pace) {
        // In a 2:1 YUV resize every chroma sample already matches one output
        // pixel horizontally. Convert only the corresponding odd luma sample.
        let half_yuv =
            width * 2 == self.width && matches!(self.pixels, SourcePixels::Yuv420 { .. });
        let mut scratch = Vec::<u8>::with_capacity(if width == self.width || half_yuv {
            0
        } else {
            self.width * 3
        });
        let stride = width * 3;
        let mut previous = None;
        for out_y in 0..height {
            let y = if self.height == height {
                out_y
            } else {
                source_pixel(out_y, self.height, height)
            };
            let repeated = previous == Some(y);
            pace.before(if repeated {
                width
            } else {
                width.max(self.width)
            });
            let (done, rest) = rgb.split_at_mut(out_y * stride);
            let dst = &mut rest[..stride];
            if repeated {
                dst.copy_from_slice(&done[done.len() - stride..]);
            } else if half_yuv {
                self.row::<true>(y, dst);
            } else if width == self.width {
                self.row::<false>(y, dst);
            } else {
                let row = &mut scratch.spare_capacity_mut()[..self.width * 3];
                self.row::<false>(y, row);
                resize_row(row, self.width, dst, width);
            }
            previous = Some(y);
        }
    }

    fn row<const HALF_YUV: bool>(&self, y: usize, dst: &mut [Byte]) {
        let width = self.width;
        let raw = self.raw;
        match self.pixels {
            SourcePixels::Bgra { pitch, tiled: true } => tiled_row(raw, pitch, y, dst),
            SourcePixels::Bgra {
                pitch,
                tiled: false,
            } => {
                bgra_row(&raw[y * pitch..][..width * 4], dst);
            }
            SourcePixels::Argb4444(plane) => {
                let src = &raw[y * plane.pitch..][..width * 2];
                for (p, rgb) in src.chunks_exact(2).zip(dst.chunks_exact_mut(3)) {
                    write_rgb(rgb, ar12_rgb(p));
                }
            }
            SourcePixels::Yuv420 {
                u,
                v,
                half_yuv_rows,
            } => {
                let cw = width.div_ceil(2);
                let chroma = if half_yuv_rows { y } else { y / 2 } * cw;
                yuv_rows::<1, HALF_YUV>(
                    [&raw[y * width..][..width]],
                    &u[chroma..][..cw],
                    &v[chroma..][..cw],
                    [dst],
                );
            }
        }
    }
}

fn sample_pixels(source: usize, dest: usize, start: usize) -> impl Iterator<Item = usize> + Clone {
    // Track quotient and remainder to avoid a divide or lookup table per pixel.
    let den = 2 * dest;
    let step = (2 * source) / den;
    let step_r = (2 * source) % den;
    let first = (2 * start as u64 + 1) * source as u64;
    let mut x = (first / den as u64) as usize;
    let mut r = (first % den as u64) as usize;
    std::iter::from_fn(move || {
        let sample = x;
        x += step;
        r += step_r;
        if r >= den {
            x += 1;
            r -= den;
        }
        Some(sample)
    })
}

fn resize_row(src: &[Byte], src_width: usize, dst: &mut [Byte], dst_width: usize) {
    for (pixel, x) in dst
        .chunks_exact_mut(3)
        .zip(sample_pixels(src_width, dst_width, 0))
    {
        pixel.copy_from_slice(&src[x * 3..][..3]);
    }
}

fn tiled_row(src: &[u8], pitch: usize, y: usize, dst: &mut [Byte]) {
    // Mesa vc4_tiling.c: 32x32 serpentine tiles, 16x16 subtiles
    // in parity-specific order, raster 4x4 utiles within each.
    let tiles_per_row = pitch / 128;
    let tile_y = y / 32;
    let odd = tile_y % 2 != 0;
    let map = if odd { [2, 1, 3, 0] } else { [0, 3, 1, 2] };
    let row_base = tile_y * tiles_per_row;
    let y = y % 32;
    for (i, dst) in dst.chunks_mut(16 * 3).enumerate() {
        let tile_x = i / 2;
        let memory_x = if odd {
            tiles_per_row - 1 - tile_x
        } else {
            tile_x
        };
        let tile_base = (row_base + memory_x) * 4096;
        let subtile = map[(y / 16) * 2 + i % 2];
        let start = tile_base + subtile * 1024 + (y / 4 % 4) * 256 + (y % 4) * 16;
        for (utile, dst) in dst.chunks_mut(12).enumerate() {
            let at = start + utile * 64;
            bgra_scalar(&src[at..][..dst.len() / 3 * 4], dst);
        }
    }
}

fn bgra_row(src: &[u8], dst: &mut [Byte]) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    let (src, dst) = {
        use std::arch::aarch64::{uint8x16x3_t, vld4q_u8, vst3q_u8};

        let blocks = src.len() / 64;
        for (src, dst) in src.chunks_exact(64).zip(dst.chunks_exact_mut(48)) {
            // Exactly 16 source and destination pixels per block.
            unsafe {
                let bgra = vld4q_u8(src.as_ptr());
                vst3q_u8(
                    dst.as_mut_ptr().cast(),
                    uint8x16x3_t(bgra.2, bgra.1, bgra.0),
                );
            }
        }
        (&src[blocks * 64..], &mut dst[blocks * 48..])
    };
    bgra_scalar(src, dst);
}

fn bgra_scalar(src: &[u8], dst: &mut [Byte]) {
    for (bgra, rgb) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
        write_rgb(rgb, [bgra[2], bgra[1], bgra[0]]);
    }
}

#[inline]
fn write_rgb(rgb: &mut [Byte], channels: [u8; 3]) {
    rgb.copy_from_slice(&channels.map(Byte::new));
}

// VC4's plane defaults to limited-range BT.709. The coefficients are scaled
// by 2^14; round before clamping to RGB8 (including out-of-range samples).
const Y: i32 = 19077;
const CR_R: i32 = 29372;
const CB_G: i32 = -3494;
const CR_G: i32 = -8731;
const CB_B: i32 = 34610;

fn yuv_rows<const ROWS: usize, const HALF: bool>(
    y: [&[u8]; ROWS],
    u: &[u8],
    v: &[u8],
    mut dst: [&mut [Byte]; ROWS],
) {
    let width = y[0].len();
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    let mut at = 0;
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    let mut at = {
        let blocks = width / 16;
        let bytes = if HALF { 24 } else { 48 };
        for i in 0..blocks {
            // Every row has at least (i+1)*16 pixels and U/V have at least
            // (i+1)*8 samples. Stores cover 8 or 16 packed RGB pixels.
            unsafe {
                neon::yuv16::<ROWS, HALF>(
                    y.map(|row| row.as_ptr().add(i * 16)),
                    u.as_ptr().add(i * 8),
                    v.as_ptr().add(i * 8),
                    dst.each_mut()
                        .map(|row| row.as_mut_ptr().cast::<u8>().add(i * bytes)),
                );
            }
        }
        blocks * 16
    };
    for (&u, &v) in u[at / 2..].iter().zip(&v[at / 2..]) {
        let (cb, cr) = (i32::from(u) - 128, i32::from(v) - 128);
        let chroma = [CR_R * cr, CB_G * cb + CR_G * cr, CB_B * cb];
        let end = (at + 2).min(width);
        let (first, start, stop) = if HALF {
            (at + 1, at / 2, end / 2)
        } else {
            (at, at, end)
        };
        for (luma, rgb) in y.iter().zip(&mut dst) {
            for (&y, rgb) in luma[first..end]
                .iter()
                .zip(rgb[start * 3..stop * 3].chunks_exact_mut(3))
            {
                let luma = Y * (i32::from(y) - 16) + 8192;
                write_rgb(rgb, chroma.map(|c| ((luma + c) >> 14).clamp(0, 255) as u8));
            }
        }
        at = end;
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use std::arch::aarch64::*;

    use super::{CB_B, CB_G, CR_G, CR_R, Y};

    #[inline]
    #[target_feature(enable = "neon")]
    fn widen_sub(samples: uint8x8_t, offset: u8) -> int16x8_t {
        vreinterpretq_s16_u16(vsubl_u8(samples, vdup_n_u8(offset)))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn mul(samples: int16x8_t, scale: i16) -> [int32x4_t; 2] {
        [
            vmull_n_s16(vget_low_s16(samples), scale),
            vmull_high_n_s16(samples, scale),
        ]
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn channel(luma: [int32x4_t; 2], chroma: [int32x4_t; 2]) -> uint8x8_t {
        let lo = vqrshrun_n_s32::<14>(vaddq_s32(luma[0], chroma[0]));
        let hi = vqrshrun_n_s32::<14>(vaddq_s32(luma[1], chroma[1]));
        vqmovn_u16(vcombine_u16(lo, hi))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn pair(even: [int32x4_t; 2], odd: [int32x4_t; 2], chroma: [int32x4_t; 2]) -> uint8x16_t {
        let (lo, hi) = (channel(even, chroma), channel(odd, chroma));
        vcombine_u8(vzip1_u8(lo, hi), vzip2_u8(lo, hi))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    pub(super) unsafe fn yuv16<const ROWS: usize, const HALF: bool>(
        y: [*const u8; ROWS],
        u: *const u8,
        v: *const u8,
        dst: [*mut u8; ROWS],
    ) {
        // Keep one set of eight chroma contributions for two columns and
        // both luma rows. In B, 34610 = 2^15 + 1842 (not a signed i16).
        let cb = widen_sub(unsafe { vld1_u8(u) }, 128);
        let cr = widen_sub(unsafe { vld1_u8(v) }, 128);
        let r = mul(cr, CR_R as i16);
        let g = mul(cb, CB_G as i16);
        let g = [
            vmlal_n_s16(g[0], vget_low_s16(cr), CR_G as i16),
            vmlal_high_n_s16(g[1], cr, CR_G as i16),
        ];
        let b = [
            vmlal_n_s16(
                vshll_n_s16::<15>(vget_low_s16(cb)),
                vget_low_s16(cb),
                (CB_B - 32768) as i16,
            ),
            vmlal_high_n_s16(vshll_high_n_s16::<15>(cb), cb, (CB_B - 32768) as i16),
        ];
        for (src, dst) in y.into_iter().zip(dst) {
            let y = unsafe { vld1q_u8(src) };
            let odd = mul(widen_sub(vget_low_u8(vuzp2q_u8(y, y)), 16), Y as i16);
            if HALF {
                let rgb = uint8x8x3_t(channel(odd, r), channel(odd, g), channel(odd, b));
                unsafe { vst3_u8(dst, rgb) };
            } else {
                let even = mul(widen_sub(vget_low_u8(vuzp1q_u8(y, y)), 16), Y as i16);
                let rgb = uint8x16x3_t(pair(even, odd, r), pair(even, odd, g), pair(even, odd, b));
                unsafe { vst3q_u8(dst, rgb) };
            }
        }
    }
}

#[inline]
fn ar12_rgb(p: &[u8]) -> [u8; 3] {
    [(p[1] & 15) * 17, (p[0] >> 4) * 17, (p[0] & 15) * 17]
}

#[cfg(test)]
pub(super) fn blend(
    rect: Overlay,
    image: &mut RgbImage,
    layout: Pixels,
    pixels: &[u8],
) -> Result<()> {
    let size = image.dimensions();
    blend_with_pace(
        rect,
        image,
        size,
        layout,
        pixels,
        false,
        &mut Pace::default(),
    )
}

fn blend_with_pace(
    rect: Overlay,
    image: &mut RgbImage,
    size: (u32, u32),
    layout: Pixels,
    pixels: &[u8],
    sampled_rows: bool,
    pace: &mut Pace,
) -> Result<()> {
    ensure!(
        rect.x.checked_add(rect.width).is_some_and(|x| x <= size.0)
            && rect.y.checked_add(rect.height).is_some_and(|y| y <= size.1),
        "DRM overlay outside display"
    );
    if size != image.dimensions() {
        match layout {
            Pixels::Rgb {
                plane,
                tiled: false,
            } => blend_scaled::<4>(pixels, plane.pitch, rect, size, image, sampled_rows, pace),
            Pixels::Argb4444(plane) => {
                blend_scaled::<2>(pixels, plane.pitch, rect, size, image, sampled_rows, pace)
            }
            _ => bail!("unsupported overlay layout"),
        }
        return Ok(());
    }
    let stride = image.width() as usize * 3;
    let start = rect.y as usize * stride;
    let end = start + rect.height as usize * stride;
    let rgb = &mut image.as_mut()[start..end];
    let x = rect.x as usize * 3;
    let width = rect.width as usize;
    match layout {
        Pixels::Rgb {
            plane,
            tiled: false,
        } => blend_band::<4>(pixels, plane.pitch, rgb, stride, x, width, pace),
        Pixels::Argb4444(plane) => {
            blend_band::<2>(pixels, plane.pitch, rgb, stride, x, width, pace)
        }
        _ => bail!("unsupported overlay layout"),
    }
    Ok(())
}

fn blend_band<const BPP: usize>(
    pixels: &[u8],
    pitch: usize,
    rgb: &mut [u8],
    stride: usize,
    x: usize,
    width: usize,
    pace: &mut Pace,
) {
    for (src, dst) in pixels.chunks(pitch).zip(rgb.chunks_exact_mut(stride)) {
        pace.before(width);
        let src = &src[..width * BPP];
        let dst = &mut dst[x..][..width * 3];
        let mut blocks = src.chunks_exact(8 * BPP);
        let (rgb_blocks, rgb_tail) = dst.split_at_mut(width / 8 * 24);
        for (src, dst) in blocks.by_ref().zip(rgb_blocks.chunks_exact_mut(24)) {
            // Most pixels in a VC4 OSD band are transparent. Check only
            // their alpha bits, eight pixels at a time, before touching RGB.
            let alpha_mask = if BPP == 2 {
                0xf000_f000_f000_f000
            } else {
                0xff00_0000_ff00_0000
            };
            let (words, _) = src.as_chunks::<8>();
            let mask = words
                .iter()
                .fold(0, |acc, &word| acc | u64::from_le_bytes(word));
            if mask & alpha_mask != 0 {
                blend_pixels::<BPP>(src, dst);
            }
        }
        blend_pixels::<BPP>(blocks.remainder(), rgb_tail);
    }
}

fn blend_pixels<const BPP: usize>(src: &[u8], rgb: &mut [u8]) {
    for (p, rgb) in src.chunks_exact(BPP).zip(rgb.chunks_exact_mut(3)) {
        blend_pixel::<BPP>(p, rgb);
    }
}

fn blend_scaled<const BPP: usize>(
    pixels: &[u8],
    pitch: usize,
    rect: Overlay,
    size: (u32, u32),
    image: &mut RgbImage,
    sampled_rows: bool,
    pace: &mut Pace,
) {
    let (x, y) = (rect.x as usize, rect.y as usize);
    let (sw, sh) = (size.0 as usize, size.1 as usize);
    let (w, h) = (image.width() as usize, image.height() as usize);
    let left = output_edge(x, sw, w);
    let right = output_edge(x + rect.width as usize, sw, w);
    let top = output_edge(y, sh, h);
    let bottom = output_edge(y + rect.height as usize, sh, h);
    if left == right || top == bottom {
        return;
    }
    let stride = w * 3;
    let dest = &mut image.as_mut()[top * stride..bottom * stride];
    let columns = sample_pixels(sw, w, left);
    let mut rows = sample_pixels(sh, h, top);
    for (i, dst) in dest.chunks_exact_mut(stride).enumerate() {
        pace.before(right - left);
        let row = if sampled_rows {
            i
        } else {
            rows.next().unwrap() - y
        } * pitch;
        for (rgb, sx) in dst[left * 3..right * 3]
            .chunks_exact_mut(3)
            .zip(columns.clone())
        {
            let at = row + (sx - x) * BPP;
            blend_pixel::<BPP>(&pixels[at..at + BPP], rgb);
        }
    }
}

#[inline]
fn blend_pixel<const BPP: usize>(p: &[u8], rgb: &mut [u8]) {
    // DRM stores premultiplied BGRA, low bits first. Transparent pixels
    // (the bulk of a band) need no RGB reads or writes.
    let alpha = if BPP == 2 { (p[1] >> 4) * 17 } else { p[3] };
    if alpha == 0 {
        return;
    }
    let color = if BPP == 2 {
        ar12_rgb(p)
    } else {
        [p[2], p[1], p[0]]
    };
    if alpha == 255 {
        rgb.copy_from_slice(&color);
    } else {
        let inv = 255 - u16::from(alpha);
        for (channel, color) in rgb.iter_mut().zip(color) {
            *channel = color.saturating_add(((u16::from(*channel) * inv + 127) / 255) as u8);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanout::{AR12, AR24, Fb, ReadRows, XR24, YU12};

    #[test]
    fn preview_preserves_composed_band_edges_and_transparency_at_smaller_size() {
        let (w, h) = (1729, 13);
        let lab = || packed_yu12(w, h);
        let raw: Vec<u8> = (0..lab().map_len).map(|i| (i * 13 + 19) as u8).collect();
        let rect = Overlay {
            fb: 1,
            x: 701,
            y: 1,
            width: 7,
            height: 11,
        };
        let band = || {
            vec![OverlaySnapshot {
                rect,
                pixels: Pixels::Argb4444(Plane {
                    offset: 0,
                    pitch: 16,
                    end: 176,
                }),
                raw: vec![0x34, 0x85, 0, 0, 0x71, 0xf0, 0x34, 0x85].repeat(22),
                sampled_rows: false,
            }]
        };
        let full = compose(lab(), &raw, (w, h), band(), false, false).unwrap();
        let preview = compose(lab(), &raw, (w, h), band(), false, true).unwrap();
        assert_eq!(preview.dimensions(), (960, 7));
        for (x, y, pixel) in preview.enumerate_pixels() {
            let sx = (2 * x + 1) * w / (2 * preview.width());
            let sy = (2 * y + 1) * h / (2 * preview.height());
            assert_eq!(pixel, full.get_pixel(sx, sy), "preview pixel ({x}, {y})");
        }
    }

    #[test]
    fn half_size_readback_matches_full_yuv_and_both_overlay_formats() {
        // A narrow display still exercises the 2:1 preview fit and leaves a
        // scalar tail after the vector blocks. Bands have opposite row parity.
        let (w, h) = (66, 1080);
        let mut half_layout = packed_yu12(w, h);
        let yuv: Vec<u8> = (0..half_layout.map_len)
            .map(|i| (i * 193 + i / 15) as u8)
            .collect();
        let mut half_yuv = Vec::new();
        unsafe { half_layout.snapshot(yuv.as_ptr(), &mut half_yuv, ReadRows::HalfYuv) };
        let mut full_osd = Vec::new();
        let mut half_osd = Vec::new();
        for (format, bpp, y) in [(AR12, 2, 1), (AR24, 4, 6)] {
            let rect = Overlay {
                fb: 1,
                x: 7,
                y,
                width: 9,
                height: 5,
            };
            let layout = || {
                Layout::from_fb(&Fb {
                    width: rect.width,
                    height: rect.height,
                    format,
                    pitches: [rect.width * bpp + 7, 0, 0, 0],
                    offsets: [13, 0, 0, 0],
                    handles: [1, 0, 0, 0],
                    ..Fb::default()
                })
                .unwrap()
            };
            let mut half_layout = layout();
            let dma: Vec<u8> = (0..half_layout.map_len)
                .map(|i| (i * 73 + i / 11) as u8)
                .collect();
            let mut full = Vec::new();
            let mut half = Vec::new();
            let first = 1 - y as usize % 2;
            unsafe {
                half_layout.snapshot(
                    dma.as_ptr(),
                    &mut half,
                    ReadRows::Overlay { first, step: 2 },
                )
            };
            half_osd.push(OverlaySnapshot {
                rect,
                pixels: half_layout.pixels,
                raw: half,
                sampled_rows: true,
            });
            let mut packed = layout();
            unsafe {
                packed.snapshot(
                    dma.as_ptr(),
                    &mut full,
                    ReadRows::Overlay { first: 0, step: 1 },
                )
            };
            full_osd.push(OverlaySnapshot {
                rect,
                pixels: packed.pixels,
                raw: full,
                sampled_rows: false,
            });
        }
        let full = compose(packed_yu12(w, h), &yuv, (w, h), full_osd, false, false).unwrap();
        let preview = compose(half_layout, &half_yuv, (w, h), half_osd, false, true).unwrap();
        assert_eq!(preview.dimensions(), (w / 2, h / 2));
        for (x, y, pixel) in preview.enumerate_pixels() {
            assert_eq!(
                pixel,
                full.get_pixel(x * 2 + 1, y * 2 + 1),
                "pixel ({x},{y})"
            );
        }
    }

    fn packed_yu12(width: u32, height: u32) -> Layout {
        let cw = width.div_ceil(2);
        let luma = width * height;
        Layout::from_fb(&Fb {
            width,
            height,
            format: YU12,
            pitches: [width, cw, cw, 0],
            offsets: [0, luma, luma + cw * height.div_ceil(2), 0],
            handles: [1, 1, 1, 0],
            ..Fb::default()
        })
        .unwrap()
    }

    #[test]
    fn yu12_vector_blocks_tails_and_odd_luma_row_match_bt709() {
        let (w, h) = (35, 5);
        let layout = packed_yu12(w, h);
        let raw: Vec<u8> = (0..layout.map_len).map(|i| (i * 197 + 31) as u8).collect();
        let rgb = compose(layout, &raw, (w, h), vec![], false, false).unwrap();
        let (w, h) = (w as usize, h as usize);
        for (i, pixel) in rgb.pixels().enumerate() {
            let c = (i / w / 2) * w.div_ceil(2) + (i % w / 2);
            let y = 19077 * (i32::from(raw[i]) - 16) + 8192;
            let u = i32::from(raw[w * h + c]) - 128;
            let v = i32::from(raw[w * h + w.div_ceil(2) * h.div_ceil(2) + c]) - 128;
            assert_eq!(
                pixel.0,
                [y + 29372 * v, y - 3494 * u - 8731 * v, y + 34610 * u]
                    .map(|c| (c >> 14).clamp(0, 255) as u8),
                "pixel {i}"
            );
        }
    }

    #[test]
    fn padded_bgra_vector_block_and_tail_drop_the_alpha_byte() {
        let (w, h) = (19, 2);
        let pitch = w * 4 + 8;
        let layout = Layout::from_fb(&Fb {
            width: w,
            height: h,
            format: XR24,
            pitches: [pitch, 0, 0, 0],
            handles: [1, 0, 0, 0],
            ..Fb::default()
        })
        .unwrap();
        let mut raw = vec![255; layout.map_len];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let at = y * pitch as usize + x * 4;
                raw[at..at + 4].copy_from_slice(&[42, y as u8, x as u8, 77]);
            }
        }
        let rgb = compose(layout, &raw, (w, h), vec![], false, false).unwrap();
        for (x, y, p) in rgb.enumerate_pixels() {
            assert_eq!(p.0, [x as u8, y as u8, 42]);
        }
    }

    #[test]
    fn both_overlay_formats_use_display_coordinates_after_scaling() {
        let rect = Overlay {
            fb: 1,
            x: 2,
            y: 0,
            width: 1,
            height: 1,
        };
        let plane = Plane {
            pitch: 4,
            offset: 0,
            end: 4,
        };
        let osd = vec![
            OverlaySnapshot {
                rect,
                pixels: Pixels::Rgb {
                    plane,
                    tiled: false,
                },
                raw: vec![0, 25, 50, 128],
                sampled_rows: false,
            },
            OverlaySnapshot {
                rect: Overlay { y: 2, ..rect },
                pixels: Pixels::Argb4444(Plane {
                    pitch: 2,
                    end: 2,
                    ..plane
                }),
                raw: vec![0x21, 0x84],
                sampled_rows: false,
            },
        ];
        let rgb = compose(
            packed_yu12(1, 1),
            &[126, 128, 128],
            (3, 3),
            osd,
            false,
            false,
        )
        .unwrap();
        assert_eq!(rgb.get_pixel(2, 0).0, [114, 89, 64]);
        assert_eq!(rgb.get_pixel(2, 2).0, [128, 94, 77]);
        assert_eq!(rgb.get_pixel(1, 2).0, [128; 3]);
    }

    #[test]
    fn scales_smaller_scanout_to_the_display_even_without_osd() {
        let raw = [16, 235, 126, 16, 128, 128];
        let rgb = compose(packed_yu12(2, 2), &raw, (5, 3), vec![], false, false).unwrap();
        assert_eq!(rgb.dimensions(), (5, 3));
        let samples: Vec<_> = rgb.pixels().map(|p| p.0).collect();
        assert_eq!(
            samples,
            [0, 0, 255, 255, 255, 128, 128, 0, 0, 0, 128, 128, 0, 0, 0].map(|p| [p; 3])
        );
    }
}

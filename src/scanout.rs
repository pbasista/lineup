//! Capture the primary and premultiplied OSD planes of LineUp's DRM mpv child.

mod lease;
mod render;

use std::{
    fmt,
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use crate::hardware::linux::Crtc;
use anyhow::{Context, Result, bail, ensure};
use image::RgbImage;

const READ_WRITE: u32 = 3;
const WRITE: u32 = 1;
const AR24: u32 = u32::from_le_bytes(*b"AR24");
const AR12: u32 = u32::from_le_bytes(*b"AR12");
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const YU12: u32 = u32::from_le_bytes(*b"YU12");
const VC4_T: u64 = 0x0700_0000_0000_0001;
const MAX_MAP: usize = 64 * 1024 * 1024;
const MAX_PIXELS: usize = 4096 * 2160;

fn ioctl<T>(fd: &File, dir: u32, kind: u8, nr: u8, data: &mut T) -> io::Result<()> {
    // Linux asm-generic ioctl encoding (including x86_64, aarch64 and arm).
    let cmd =
        ((dir << 30) | ((size_of::<T>() as u32) << 16) | (u32::from(kind) << 8) | u32::from(nr))
            as _;
    // All call sites supply the matching initialized UAPI structure.
    if unsafe { libc::ioctl(fd.as_raw_fd(), cmd, data as *mut T) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn drm<T>(fd: &File, nr: u8, data: &mut T) -> io::Result<()> {
    ioctl(fd, READ_WRITE, b'd', nr, data)
}

fn syscall_file(ret: libc::c_long) -> io::Result<File> {
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    // Successful pidfd syscalls return a fresh descriptor with CLOEXEC set.
    Ok(unsafe { File::from_raw_fd(ret as RawFd) })
}

#[repr(C)]
#[derive(Default)]
struct Lessees {
    count: u32,
    pad: u32,
    ids_ptr: u64,
}

fn master(fd: &File) -> io::Result<Lessees> {
    // LIST_LESSEES is a read-only DRM_MASTER ioctl. Do not set or drop master
    // (or use libdrm's AUTH_MAGIC probe, which also accepts unrelated errors).
    let mut leases = Lessees::default();
    drm(fd, 0xc7, &mut leases)?;
    Ok(leases)
}

pub(crate) fn check_master(fd: &File) -> Result<()> {
    let leases = master(fd).context("mpv no longer owns DRM master")?;
    ensure!(leases.count == 0, "DRM device has active leases");
    Ok(())
}

pub(crate) fn child_card(pid: u32, device: &Path) -> Result<(File, File)> {
    let dev = fs::metadata(device).context("identifying the LineUp DRM device")?;
    let rdev = dev.rdev();
    ensure!(
        dev.file_type().is_char_device() && libc::major(rdev) == 226 && libc::minor(rdev) < 64,
        "LineUp DRM device is not a DRM primary node"
    );
    let pid = libc::pid_t::try_from(pid).context("invalid mpv PID")?;
    let pidfd = syscall_file(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) })
        .context("obtaining a pidfd for LineUp's mpv")?;
    let proc = Path::new("/proc").join(pid.to_string());
    let exe = fs::read_link(proc.join("exe")).context("identifying LineUp's mpv executable")?;
    let status = fs::read_to_string(proc.join("status")).context("identifying LineUp's mpv")?;
    let ppid = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:")?.trim().parse::<u32>().ok());
    ensure!(
        exe.file_name()
            .is_some_and(|name| name == "mpv" || name == "mpv-lineup-yu12")
            && ppid == Some(std::process::id()),
        "DRM capture requires LineUp's direct mpv child"
    );

    let mut candidates = Vec::new();
    for entry in fs::read_dir(proc.join("fd")).context("listing mpv's DRM descriptors")? {
        let entry = entry?;
        let Ok(raw) = entry.file_name().to_string_lossy().parse::<RawFd>() else {
            continue;
        };
        if fs::metadata(entry.path())
            .is_ok_and(|m| m.file_type().is_char_device() && m.rdev() == rdev)
        {
            candidates.push(raw);
        }
    }
    // mpv opens the KMS descriptor before GBM creates additional descriptors.
    candidates.sort_unstable();
    for raw in candidates {
        let ret = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), raw, 0u32) };
        let fd = match syscall_file(ret) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::EBADF) => continue, // mpv closed it
            Err(e) => return Err(e).context("duplicating mpv's DRM descriptor (pidfd_getfd)"),
        };
        // The child's descriptor could have changed since we looked in procfs.
        let meta = fd.metadata()?;
        if !meta.file_type().is_char_device() || meta.rdev() != rdev {
            continue;
        }
        match master(&fd) {
            Ok(leases) => {
                ensure!(leases.count == 0, "DRM device has active leases");
                return Ok((pidfd, fd));
            }
            Err(e) if e.raw_os_error() == Some(libc::EACCES) => continue,
            Err(e) => return Err(e).context("verifying mpv's DRM master"),
        }
    }
    bail!("mpv has no DRM master descriptor for the LineUp DRM device")
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct Resources {
    pub(crate) fb_ptr: u64,
    pub(crate) crtc_ptr: u64,
    pub(crate) connector_ptr: u64,
    pub(crate) encoder_ptr: u64,
    pub(crate) fb_count: u32,
    pub(crate) crtc_count: u32,
    pub(crate) connector_count: u32,
    pub(crate) encoder_count: u32,
    pub(crate) min_width: u32,
    pub(crate) max_width: u32,
    pub(crate) min_height: u32,
    pub(crate) max_height: u32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct Sequence {
    pub(crate) id: u32,
    pub(crate) active: u32,
    pub(crate) sequence: u64,
    pub(crate) timestamp_ns: i64,
}

#[repr(C)]
#[derive(Default)]
struct PlaneResources {
    ids: u64,
    count: u32,
}

#[repr(C)]
#[derive(Default)]
struct KmsPlane {
    id: u32,
    crtc: u32,
    fb: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    format_count: u32,
    formats: u64,
}

#[repr(C)]
struct Properties {
    ids: u64,
    values: u64,
    count: u32,
    object: u32,
    kind: u32,
}

#[repr(C)]
#[derive(Default)]
struct Property {
    values: u64,
    enums: u64,
    id: u32,
    flags: u32,
    name: [u8; 32],
    count: u32,
    enum_count: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Overlay {
    fb: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, Default)]
struct Viewport {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

enum Layer {
    Primary(Option<Viewport>),
    Overlay(Overlay),
}

// KMS pans the primary at 16.16 precision. A screenshot copies whole YU12
// samples: use the nearest chroma-aligned origin, not a resampled atlas.
// Overlays still have to start at (0, 0) in their own framebuffer.
fn capture_origin(value: u64, primary: bool) -> Result<usize> {
    ensure!(primary || value == 0, "panned DRM overlay");
    ensure!(value <= u32::MAX as u64, "invalid DRM source coordinate");
    Ok((((value + 0x10000) >> 17) * 2) as usize)
}

impl Layer {
    fn read(fd: &File, plane: &KmsPlane, primary: u32) -> Result<Option<Self>> {
        let mut ids = [0u32; 64];
        let mut values = [0u64; 64];
        let mut props = Properties {
            ids: ids.as_mut_ptr() as u64,
            values: values.as_mut_ptr() as u64,
            count: ids.len() as u32,
            object: plane.id,
            kind: 0xeeee_eeee, // DRM_MODE_OBJECT_PLANE
        };
        drm(fd, 0xb9, &mut props).context("reading DRM plane properties")?;
        ensure!(
            props.count as usize <= ids.len(),
            "too many DRM plane properties"
        );
        let mut rect = Overlay {
            fb: plane.fb,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        let mut src = Viewport::default();
        let mut kind = None;
        for (&id, value) in ids[..props.count as usize].iter().zip(values) {
            let mut property = Property {
                id,
                ..Default::default()
            };
            drm(fd, 0xaa, &mut property).context("identifying DRM plane property")?;
            match property.name.split(|&v| v == 0).next().unwrap() {
                // A flip between GETCRTC and GETPLANE can change the primary.
                b"type" if value > 1 || (value == 1) != (plane.fb == primary) => return Ok(None),
                b"type" => kind = Some(value),
                b"CRTC_X" => rect.x = value.try_into()?,
                b"CRTC_Y" => rect.y = value.try_into()?,
                b"CRTC_W" => rect.width = value.try_into()?,
                b"CRTC_H" => rect.height = value.try_into()?,
                b"SRC_W" | b"SRC_H" if value & 0xffff != 0 => {
                    bail!("fractional DRM source dimensions")
                }
                b"SRC_X" => src.x = capture_origin(value, plane.fb == primary)?,
                b"SRC_Y" => src.y = capture_origin(value, plane.fb == primary)?,
                b"SRC_W" => src.width = (value >> 16).try_into()?,
                b"SRC_H" => src.height = (value >> 16).try_into()?,
                b"FB_ID" if value != u64::from(plane.fb) => return Err(FrameChanged.into()),
                _ => {}
            }
        }
        if plane.fb == primary {
            // Non-atomic drivers need not expose the source rectangle.
            let viewport = (kind == Some(1) && src.width > 0 && src.height > 0).then_some(src);
            return Ok(Some(Self::Primary(viewport)));
        }
        ensure!(
            kind == Some(0)
                && rect.width > 0
                && rect.height > 0
                && src.width == rect.width as usize
                && src.height == rect.height as usize,
            "unsupported DRM overlay geometry"
        );
        Ok(Some(Self::Overlay(rect)))
    }
}

fn active_planes(
    fd: &File,
    crtc: u32,
    primary: u32,
    owned: &[u32],
) -> Result<(Option<Viewport>, Vec<Overlay>)> {
    let mut ids = [0u32; 64];
    let mut planes = PlaneResources {
        ids: ids.as_mut_ptr() as u64,
        count: ids.len() as u32,
    };
    drm(fd, 0xb5, &mut planes).context("enumerating DRM planes")?;
    ensure!(planes.count as usize <= ids.len(), "too many DRM planes");
    let mut viewport = None;
    let mut overlays = Vec::new();
    for &id in &ids[..planes.count as usize] {
        let mut plane = KmsPlane {
            id,
            ..Default::default()
        };
        drm(fd, 0xb6, &mut plane).context("reading DRM plane")?;
        // Never export unrelated planes (e.g. a cursor or a different client).
        if plane.crtc == crtc
            && plane.fb != 0
            && owned.contains(&plane.fb)
            && let Some(layer) = Layer::read(fd, &plane, primary)?
        {
            match layer {
                Layer::Primary(src) => viewport = src,
                // The VC4 renderer splits controls into non-overlapping bands.
                Layer::Overlay(rect) => overlays.push(rect),
            }
        }
    }
    Ok((viewport, overlays))
}

struct Output {
    crtc: u32,
    primary: u32,
    viewport: Option<Viewport>,
    size: (u32, u32),
    overlays: Vec<Overlay>,
}

impl Output {
    fn same_scene(&self, other: &Self) -> bool {
        self.crtc == other.crtc && self.size == other.size && self.overlays == other.overlays
    }

    fn check_primary(&self, crtc: &Crtc) -> Result<()> {
        if crtc.mode_valid == 0
            || crtc.fb_id != self.primary
            || (self.viewport.is_none() && (crtc.x != 0 || crtc.y != 0))
            || output_size(crtc) != self.size
        {
            return Err(FrameChanged.into());
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct FrameChanged;

impl fmt::Display for FrameChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DRM framebuffer changed during capture")
    }
}

impl std::error::Error for FrameChanged {}

fn resource_ids(fd: &File, fbs: &mut [u32], crtcs: &mut [u32]) -> Result<(usize, usize)> {
    let mut res = Resources {
        fb_count: fbs.len() as u32,
        crtc_count: crtcs.len() as u32,
        fb_ptr: fbs.as_mut_ptr() as u64,
        crtc_ptr: crtcs.as_mut_ptr() as u64,
        ..Resources::default()
    };
    drm(fd, 0xa0, &mut res).context("reading DRM resources")?;
    ensure!(
        res.fb_count as usize <= fbs.len() && res.crtc_count as usize <= crtcs.len(),
        "too many DRM resources"
    );
    Ok((res.fb_count as usize, res.crtc_count as usize))
}

fn scanning_crtc(fd: &File, id: u32) -> Result<Option<Crtc>> {
    let mut crtc = Crtc::default();
    crtc.id = id;
    // GETCRTC reads the CRTC's primary plane, with no change to the
    // universal-plane or atomic flags on mpv's shared file description.
    drm(fd, 0xa1, &mut crtc).context("reading DRM primary plane")?;
    if crtc.mode_valid == 0 || crtc.fb_id == 0 {
        return Ok(None);
    }
    let mut sequence = Sequence {
        id,
        ..Sequence::default()
    };
    drm(fd, 0x3b, &mut sequence).context("checking DRM scanout activity")?;
    Ok((sequence.active != 0).then_some(crtc))
}

fn output_size(crtc: &Crtc) -> (u32, u32) {
    (u32::from(crtc.mode.width), u32::from(crtc.mode.height))
}

fn active_output(fd: &File) -> Result<Output> {
    let mut fbs = [0u32; 1024];
    let mut crtcs = [0u32; 32];
    let (fb_count, crtc_count) = resource_ids(fd, &mut fbs, &mut crtcs)?;
    // GETRESOURCES lists only FBs belonging to this exact DRM file.
    let owned = &fbs[..fb_count];
    let mut selected = None;
    for &id in &crtcs[..crtc_count] {
        let Some(mut crtc) = scanning_crtc(fd, id)? else {
            continue;
        };
        ensure!(selected.is_none(), "more than one active DRM primary plane");
        let primary = crtc.fb_id;
        let (viewport, overlays) = active_planes(fd, id, primary, owned)?;
        // Plane/property queries can span a 60 Hz flip on a busy board.
        // Sample the primary last to maximize the window for DMA readback.
        drm(fd, 0xa1, &mut crtc).context("refreshing DRM primary plane")?;
        if crtc.mode_valid == 0
            || crtc.fb_id == 0
            || (crtc.fb_id != primary && !owned.contains(&crtc.fb_id))
        {
            return Err(FrameChanged.into());
        }
        // A source rectangle belongs to the FB_ID in the same property
        // snapshot. An immutable atlas may move again without changing ID.
        let viewport = viewport.filter(|_| crtc.fb_id == primary);
        if viewport.is_none() && (crtc.x != 0 || crtc.y != 0) {
            return Err(FrameChanged.into());
        }
        ensure!(
            owned.contains(&crtc.fb_id),
            "active framebuffer does not belong to mpv"
        );
        selected = Some(Output {
            crtc: id,
            primary: crtc.fb_id,
            viewport,
            size: output_size(&crtc),
            overlays,
        });
    }
    selected.context("no active DRM primary-plane framebuffer")
}

#[repr(C)]
#[derive(Default)]
struct Fb {
    id: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifiers: [u64; 4],
}

struct FbHandles<'a> {
    drm: &'a File,
    handles: [u32; 4],
}

impl Drop for FbHandles<'_> {
    fn drop(&mut self) {
        // GETFB2 explicitly returns fresh handles, except when planes in the
        // same reply alias one GEM object. Never close an existing mpv handle.
        for (i, &handle) in self.handles.iter().enumerate() {
            if handle != 0 && !self.handles[..i].contains(&handle) {
                let mut gem_close = [handle, 0u32];
                let _ = ioctl(self.drm, WRITE, b'd', 0x09, &mut gem_close);
            }
        }
    }
}

#[repr(C)]
struct Prime {
    handle: u32,
    flags: u32,
    fd: i32,
}

fn framebuffer(fd: &File, fb_id: u32, crop: Option<Overlay>) -> Result<(Layout, FbHandles<'_>)> {
    let mut fb = Fb {
        id: fb_id,
        ..Fb::default()
    };
    drm(fd, 0xce, &mut fb).context("reading DRM framebuffer with GETFB2")?;
    let handles = FbHandles {
        drm: fd,
        handles: fb.handles,
    };
    if let Some(osd) = crop {
        ensure!(
            matches!(fb.format, AR24 | AR12)
                && fb.modifiers[0] == 0
                && osd.width <= fb.width
                && osd.height <= fb.height,
            "invalid DRM overlay framebuffer"
        );
        // The allocated buffer may be larger than the current visible crop.
        fb.width = osd.width;
        fb.height = osd.height;
    }
    Ok((Layout::from_fb(&fb)?, handles))
}

impl FbHandles<'_> {
    fn export(self) -> Result<File> {
        let mut prime = Prime {
            handle: self.handles[0],
            flags: libc::O_CLOEXEC as u32,
            fd: -1,
        };
        // PRIME pins the VC4 BO. A direct VC4 GEM map can SIGBUS if mpv releases
        // and purges the buffer during a flip or during player reconfiguration.
        drm(self.drm, 0x2d, &mut prime).context("exporting a read-only DRM DMA buffer")?;
        ensure!(prime.fd >= 0, "PRIME returned no DMA buffer descriptor");
        // The new descriptor's lifetime is independent of the temporary GEM
        // handle, which is closed immediately.
        Ok(unsafe { File::from_raw_fd(prime.fd) })
    }
}

#[derive(Clone, Copy)]
struct Plane {
    offset: usize,
    pitch: usize,
    end: usize,
}

impl Plane {
    fn from_fb(fb: &Fb, index: usize, row_bytes: usize, rows: usize, tiled: bool) -> Result<Self> {
        let (pitch, offset) = (fb.pitches[index] as usize, fb.offsets[index] as usize);
        ensure!(
            pitch >= row_bytes && (!tiled || pitch % 128 == 0),
            "invalid DRM framebuffer pitch for plane {index}"
        );
        let length = if tiled {
            pitch.checked_mul(rows.next_multiple_of(32))
        } else {
            // The final visible row need not be followed by pitch padding.
            pitch
                .checked_mul(rows - 1)
                .and_then(|n| n.checked_add(row_bytes))
        };
        let end = length
            .and_then(|n| offset.checked_add(n))
            .filter(|&n| n <= MAX_MAP)
            .context("DRM framebuffer extent is out of range")?;
        Ok(Self { offset, pitch, end })
    }
}

#[derive(Clone, Copy)]
enum Pixels {
    Rgb { plane: Plane, tiled: bool },
    Argb4444(Plane),
    Yuv420([Plane; 3]),
}

struct Layout {
    width: usize,
    height: usize,
    map_len: usize,
    pixels: Pixels,
    half_yuv_rows: bool,
}

#[derive(Clone, Copy)]
enum ReadRows {
    All,
    LinearPreview(usize),
    HalfYuv,
    Overlay { first: usize, step: usize },
}

impl Layout {
    // Limit DMA copies to the visible window. Validate against the original
    // extent before changing the starting addresses used by copy_snapshot.
    fn crop(&mut self, src: Viewport) -> Result<()> {
        let Viewport {
            x,
            y,
            width,
            height,
        } = src;
        if x == 0 && y == 0 && width == self.width && height == self.height {
            return Ok(());
        }
        let Pixels::Yuv420(planes) = &mut self.pixels else {
            bail!("cropped primary requires YU12");
        };
        ensure!(
            width != 0
                && height != 0
                && x % 2 == 0
                && y % 2 == 0
                && x.checked_add(width).is_some_and(|end| end <= self.width)
                && y.checked_add(height).is_some_and(|end| end <= self.height),
            "invalid YU12 viewport"
        );
        for (i, plane) in planes.iter_mut().enumerate() {
            let subsample = usize::from(i != 0);
            plane.offset += (y >> subsample) * plane.pitch + (x >> subsample);
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    fn from_fb(fb: &Fb) -> Result<Self> {
        let (width, height) = (fb.width as usize, fb.height as usize);
        ensure!(
            width > 0 && height > 0 && width.checked_mul(height).is_some_and(|n| n <= MAX_PIXELS),
            "DRM framebuffer dimensions are out of range"
        );
        let handle = fb.handles[0];
        ensure!(handle != 0, "GETFB2 returned no framebuffer handle");
        let (pixels, map_len) = match fb.format {
            AR24 | XR24 => {
                ensure!(
                    fb.handles[1..] == [0; 3],
                    "DRM framebuffer is not single-plane"
                );
                let tiled = match fb.modifiers[0] {
                    0 => false,
                    VC4_T if fb.format == AR24 => true,
                    modifier => bail!("unsupported DRM framebuffer modifier 0x{modifier:016x}"),
                };
                let plane = Plane::from_fb(fb, 0, width * 4, height, tiled)?;
                (Pixels::Rgb { plane, tiled }, plane.end)
            }
            AR12 => {
                ensure!(
                    fb.handles[1..] == [0; 3] && fb.modifiers[0] == 0,
                    "AR12 requires one linear plane"
                );
                let plane = Plane::from_fb(fb, 0, width * 2, height, false)?;
                (Pixels::Argb4444(plane), plane.end)
            }
            YU12 => {
                ensure!(
                    fb.handles == [handle, handle, handle, 0],
                    "YU12 requires three DRM planes in one GEM buffer"
                );
                ensure!(fb.modifiers == [0; 4], "YU12 requires linear DRM planes");
                ensure!(
                    fb.pitches[3] == 0 && fb.offsets[3] == 0,
                    "YU12 has an unexpected fourth DRM plane"
                );
                let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
                let planes = [
                    Plane::from_fb(fb, 0, width, height, false)?,
                    Plane::from_fb(fb, 1, cw, ch, false)?,
                    Plane::from_fb(fb, 2, cw, ch, false)?,
                ];
                for (i, plane) in planes.iter().enumerate() {
                    ensure!(
                        planes[..i].iter().all(|other| {
                            plane.end <= other.offset || other.end <= plane.offset
                        }),
                        "YU12 DRM plane extents overlap"
                    );
                }
                let [y, u, v] = planes;
                (Pixels::Yuv420(planes), y.end.max(u.end).max(v.end))
            }
            format => bail!("unsupported DRM framebuffer format 0x{format:08x}"),
        };
        Ok(Self {
            width,
            height,
            map_len,
            pixels,
            half_yuv_rows: false,
        })
    }

    #[cfg(test)]
    // `base` must point to a readable mapping of at least `self.map_len` bytes.
    unsafe fn snapshot(&mut self, base: *const u8, raw: &mut Vec<u8>, rows: ReadRows) {
        unsafe {
            self.copy_snapshot(raw, rows, |offset, dst, len| {
                std::ptr::copy_nonoverlapping(base.add(offset), dst, len);
                Ok::<_, std::convert::Infallible>(())
            })
        }
        .unwrap();
    }

    // Every successful `copy` must initialize all `len` bytes at `dst`.
    unsafe fn copy_snapshot<E>(
        &mut self,
        raw: &mut Vec<u8>,
        select: ReadRows,
        mut copy: impl FnMut(usize, *mut u8, usize) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        raw.clear();
        let (w, h) = (self.width, self.height);
        if let (
            Pixels::Rgb {
                plane,
                tiled: false,
            },
            ReadRows::LinearPreview(rows),
        ) = (&mut self.pixels, select)
            && rows < h
        {
            let pitch = w * 4;
            let len = pitch * rows;
            raw.reserve(len);
            for y in 0..rows {
                let from = render::source_pixel(y, h, rows);
                copy(
                    plane.offset + from * plane.pitch,
                    unsafe { raw.as_mut_ptr().add(y * pitch) },
                    pitch,
                )?;
            }
            unsafe { raw.set_len(len) };
            self.height = rows;
            *plane = Plane {
                offset: 0,
                pitch,
                end: len,
            };
            return Ok(());
        }
        let mut copy_rows = |plane: Plane,
                             row_bytes: usize,
                             rows: usize,
                             first: usize,
                             step: usize,
                             dst: *mut u8| {
            if step == 1 && plane.pitch == row_bytes && rows != 0 {
                copy(plane.offset + first * plane.pitch, dst, row_bytes * rows)
            } else {
                for row in 0..rows {
                    copy(
                        plane.offset + (first + row * step) * plane.pitch,
                        unsafe { dst.add(row * row_bytes) },
                        row_bytes,
                    )?;
                }
                Ok(())
            }
        };
        let bpp = if matches!(self.pixels, Pixels::Argb4444(_)) {
            2
        } else {
            4
        };
        match &mut self.pixels {
            Pixels::Yuv420([y, u, v]) => {
                // At exactly half height, nearest-center sampling takes the
                // second luma row of every YUV420 pair and keeps all chroma rows.
                let half = matches!(select, ReadRows::HalfYuv);
                let rows = if half { h / 2 } else { h };
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                let (y_len, c_len) = (w * rows, cw * ch);
                raw.reserve(y_len + 2 * c_len);
                let dst = raw.as_mut_ptr();
                copy_rows(*y, w, rows, usize::from(half), 1 + usize::from(half), dst)?;
                copy_rows(*u, cw, ch, 0, 1, unsafe { dst.add(y_len) })?;
                copy_rows(*v, cw, ch, 0, 1, unsafe { dst.add(y_len + c_len) })?;
                unsafe { raw.set_len(y_len + 2 * c_len) };
                if half {
                    self.height = rows;
                    self.half_yuv_rows = true;
                }
            }
            Pixels::Rgb { plane, .. } | Pixels::Argb4444(plane) => {
                if let ReadRows::Overlay { first, step } = select {
                    let rows = (h - first).div_ceil(step);
                    let pitch = w * bpp;
                    let len = pitch * rows;
                    raw.reserve(len);
                    copy_rows(*plane, pitch, rows, first, step, raw.as_mut_ptr())?;
                    unsafe { raw.set_len(len) };
                    *plane = Plane {
                        offset: 0,
                        pitch,
                        end: len,
                    };
                } else {
                    let len = plane.end - plane.offset;
                    raw.reserve(len);
                    copy(plane.offset, raw.as_mut_ptr(), len)?;
                    unsafe { raw.set_len(len) };
                }
            }
        }
        Ok(())
    }
}

struct Mapping {
    addr: *mut libc::c_void,
    length: usize,
}

impl Mapping {
    fn new(fd: &File, length: usize) -> Result<Self> {
        // For DMA-BUF SEEK_END returns the exporter-provided object size.
        let size = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
        if size < 0 {
            return Err(io::Error::last_os_error()).context("reading DRM DMA buffer size");
        }
        ensure!(
            size as u64 >= length as u64,
            "DRM framebuffer exceeds its DMA buffer"
        );
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("mapping DRM DMA buffer read-only");
        }
        Ok(Self { addr, length })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.addr, self.length) };
    }
}

fn dma_sync(fd: &File, end: bool) -> io::Result<()> {
    let mut flags = if end { 5u64 } else { 1u64 }; // DMA_BUF_SYNC_READ | START/END
    ioctl(fd, WRITE, b'b', 0x00, &mut flags)
}

fn poll_in(fd: &File, timeout_ms: i32) -> io::Result<i16> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut poll, 1, timeout_ms) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(poll.revents)
}

struct Pacing<'a> {
    reservation: &'a lease::Reservation<'a>,
    remaining: usize,
}

impl Pacing<'_> {
    // Limit readback to at most 32 MiB/s on top of the decoder, primary
    // copy and live scanout. Never introduce these pauses on an unheld FB.
    const SLICE: usize = 64 * 1024;
    const PAUSE: Duration = Duration::from_millis(2);

    // Both pointers must be valid for `len` nonoverlapping bytes.
    unsafe fn copy(&mut self, src: *const u8, dst: *mut u8, len: usize) -> Result<()> {
        let mut at = 0;
        while at < len {
            if self.remaining == 0 {
                self.reservation.check()?;
                thread::sleep(Self::PAUSE);
                self.reservation.check()?;
                self.remaining = Self::SLICE;
            }
            let n = (len - at).min(self.remaining);
            unsafe { std::ptr::copy_nonoverlapping(src.add(at), dst.add(at), n) };
            self.remaining -= n;
            at += n;
        }
        Ok(())
    }
}

fn read_dma(
    mut layout: Layout,
    dma: File,
    raw: &mut Vec<u8>,
    mut pacing: Option<&mut Pacing<'_>>,
    rows: ReadRows,
    check: impl Fn() -> Result<()>,
) -> Result<Layout> {
    let map = Mapping::new(&dma, layout.map_len)?;
    // A retained scanout has completed its flip. Don't wait for a producer
    // fence while holding it; the unretained path keeps its original timeout.
    let timeout = if pacing.is_some() { 0 } else { 150 };
    if poll_in(&dma, timeout)? != libc::POLLIN {
        check()?;
        bail!("DRM framebuffer is not ready to read");
    }
    dma_sync(&dma, false).context("starting a DRM DMA buffer read")?;
    let copied = (|| {
        check()?;
        let base: *const u8 = map.addr.cast();
        if let Some(pacing) = &pacing {
            pacing.reservation.check()?;
        }
        unsafe {
            layout.copy_snapshot(raw, rows, |offset, dst, len| {
                if let Some(pacing) = &mut pacing {
                    pacing.copy(base.add(offset), dst, len)
                } else {
                    std::ptr::copy_nonoverlapping(base.add(offset), dst, len);
                    Ok(())
                }
            })?;
        }
        check()
    })();
    dma_sync(&dma, true).context("ending a DRM DMA buffer read")?;
    copied?;
    Ok(layout)
}

fn readback(
    fd: &File,
    fb: u32,
    layer: Layer,
    raw: &mut Vec<u8>,
    preview_rows: Option<usize>,
    check: impl Fn() -> Result<()>,
) -> Result<Layout> {
    let (overlay, viewport) = match layer {
        Layer::Overlay(rect) => (Some(rect), None),
        Layer::Primary(src) => (None, src),
    };
    let frame = framebuffer(fd, fb, overlay);
    // As with the retained path, GETFB2 can resolve a global ID. The
    // framebuffer must still belong to this child's DRM file before export.
    let mut fbs = [0u32; 1024];
    let mut crtcs = [0u32; 32];
    let (count, _) = resource_ids(fd, &mut fbs, &mut crtcs)?;
    if !fbs[..count].contains(&fb) {
        return Err(FrameChanged.into());
    }
    let (mut layout, handles) = frame?;
    if let Some(src) = viewport {
        layout.crop(src)?;
    }
    check_master(fd)?;
    let rows = preview_rows.map_or(ReadRows::All, ReadRows::LinearPreview);
    read_dma(layout, handles.export()?, raw, None, rows, check)
}

pub(crate) fn prepare_lease(dir: &Path) -> Result<PathBuf> {
    lease::prepare(dir)
}

struct OverlaySnapshot {
    rect: Overlay,
    pixels: Pixels,
    raw: Vec<u8>,
    sampled_rows: bool,
}

struct Snapshot {
    layout: Layout,
    size: (u32, u32),
    osd: Vec<OverlaySnapshot>,
}

fn retained(
    fd: &File,
    pidfd: &File,
    dir: &Path,
    snapshot: &mut Vec<u8>,
    preview: bool,
) -> Result<Snapshot> {
    let lease = lease::Lease::open(dir)?;
    let reservation = lease.request()?;
    let frame = reservation.frame()?;

    let mut fbs = [0u32; 1024];
    let mut crtcs = [0u32; 32];
    let (fb_count, crtc_count) = resource_ids(fd, &mut fbs, &mut crtcs)?;
    let verify_owned = |owned: &[u32]| {
        ensure!(
            owned.contains(&frame.primary)
                && frame.overlays().iter().all(|rect| owned.contains(&rect.fb)),
            "retained DRM framebuffer does not belong to mpv"
        );
        Ok(())
    };
    verify_owned(&fbs[..fb_count])?;
    let mut active = false;
    for &id in &crtcs[..crtc_count] {
        if let Some(crtc) = scanning_crtc(fd, id)? {
            ensure!(
                !active
                    && crtc.x == 0
                    && crtc.y == 0
                    && fbs[..fb_count].contains(&crtc.fb_id)
                    && output_size(&crtc) == frame.size,
                "retained DRM frame does not match the active display"
            );
            active = true;
        }
    }
    ensure!(active, "no active DRM output for the retained frame");
    check_master(fd)?;
    ensure!(poll_in(pidfd, 0)? == 0, "mpv exited before DRM capture");
    reservation.check()?;

    let (layout, primary) = framebuffer(fd, frame.primary, None)?;
    ensure!(
        matches!(layout.pixels, Pixels::Yuv420(_))
            && layout.width <= frame.size.0 as usize
            && layout.height <= frame.size.1 as usize,
        "invalid retained DRM primary framebuffer"
    );
    let mut overlays = [const { None }; 2];
    for (&rect, slot) in frame.overlays().iter().zip(&mut overlays) {
        let (layout, handles) = framebuffer(fd, rect.fb, Some(rect))?;
        *slot = Some((rect, layout, handles));
    }
    // GETFB2 can look up global IDs, so bracket those lookups with ownership
    // checks on the child's DRM file. Only then export the referenced GEM BOs.
    let (fb_count, _) = resource_ids(fd, &mut fbs, &mut crtcs)?;
    verify_owned(&fbs[..fb_count])?;
    check_master(fd)?;
    reservation.check()?;

    let mut pacing = Pacing {
        reservation: &reservation,
        remaining: Pacing::SLICE,
    };
    let preview_rows = preview.then(|| render::preview_size(frame.size).1);
    let primary_rows = if preview_rows.is_some_and(|rows| rows * 2 == layout.height) {
        ReadRows::HalfYuv
    } else {
        ReadRows::All
    };
    let layout = read_dma(
        layout,
        primary.export()?,
        snapshot,
        Some(&mut pacing),
        primary_rows,
        || Ok(()),
    )?;
    let mut osd = Vec::with_capacity(frame.overlays().len());
    let sampled_rows = preview_rows.is_some_and(|rows| rows * 2 == frame.size.1 as usize);
    for (rect, layout, handles) in overlays.into_iter().flatten() {
        reservation.check()?;
        let mut raw = Vec::new();
        // In display coordinates a half-height preview takes the odd rows.
        // Adjust for the band's origin before copying from its framebuffer.
        let rows = if sampled_rows {
            ReadRows::Overlay {
                first: 1 - rect.y as usize % 2,
                step: 2,
            }
        } else {
            ReadRows::Overlay { first: 0, step: 1 }
        };
        let layout = read_dma(
            layout,
            handles.export()?,
            &mut raw,
            Some(&mut pacing),
            rows,
            || Ok(()),
        )?;
        osd.push(OverlaySnapshot {
            rect,
            pixels: layout.pixels,
            raw,
            sampled_rows,
        });
    }
    reservation.finish()?;
    check_master(fd)?;
    ensure!(poll_in(pidfd, 0)? == 0, "mpv exited during DRM capture");
    Ok(Snapshot {
        layout,
        size: frame.size,
        osd,
    })
}

fn unretained(fd: &File, pidfd: &File, snapshot: &mut Vec<u8>, preview: bool) -> Result<Snapshot> {
    ensure!(poll_in(pidfd, 0)? == 0, "mpv exited before DRM capture");
    let mut active = active_output(fd)?;
    // Prepare overlays outside the short primary readback window.
    let mut osd = Vec::with_capacity(active.overlays.len());
    for &rect in &active.overlays {
        let mut raw = Vec::new();
        let layout = readback(fd, rect.fb, Layer::Overlay(rect), &mut raw, None, || Ok(()))?;
        osd.push(OverlaySnapshot {
            rect,
            pixels: layout.pixels,
            raw,
            sampled_rows: false,
        });
    }
    if !osd.is_empty() {
        let after = active_output(fd)?;
        if !active.same_scene(&after) {
            return Err(FrameChanged.into());
        }
        active = after;
    }
    let rows = preview.then(|| render::preview_size(active.size).1);
    let layout = readback(
        fd,
        active.primary,
        Layer::Primary(active.viewport),
        snapshot,
        rows,
        || {
            // Check immediately around the actual copy, after mapping and fence
            // waits. A different primary at either boundary invalidates the copy.
            let mut crtc = Crtc::default();
            crtc.id = active.crtc;
            drm(fd, 0xa1, &mut crtc).context("checking captured DRM frame")?;
            active.check_primary(&crtc)
        },
    )?;
    if !active.same_scene(&active_output(fd)?) {
        return Err(FrameChanged.into());
    }
    check_master(fd)?;
    ensure!(poll_in(pidfd, 0)? == 0, "mpv exited during DRM capture");
    Ok(Snapshot {
        layout,
        size: active.size,
        osd,
    })
}

pub(crate) fn capture(pid: u32, device: &Path, dir: &Path, preview: bool) -> Result<RgbImage> {
    let start = crate::startup::enabled().then(Instant::now);
    let (pidfd, fd) = child_card(pid, device)?;
    let mut snapshot = Vec::new();
    let (frame, held) = if let Ok(frame) = retained(&fd, &pidfd, dir, &mut snapshot, preview) {
        (frame, true)
    } else {
        // Retry only observed framebuffer transitions, not permission,
        // format or device errors. Keep automatic previews brief.
        let mut backoff = [12, 40].into_iter().take(if preview { 1 } else { 2 });
        loop {
            match unretained(&fd, &pidfd, &mut snapshot, preview) {
                Ok(frame) => break (frame, false),
                Err(error) if error.is::<FrameChanged>() => match backoff.next() {
                    Some(ms) => thread::sleep(Duration::from_millis(ms)),
                    None => return Err(error),
                },
                Err(error) => return Err(error),
            }
        }
    };
    // Rendering needs only the validated CPU copies, not mpv's pinned
    // buffers or a duplicate of its DRM master descriptor.
    drop(fd);
    let readback = start.map(|t| t.elapsed());
    let image = render::compose(
        frame.layout,
        &snapshot,
        frame.size,
        frame.osd,
        held,
        preview,
    )?;
    if let Some((t, readback)) = start.zip(readback) {
        eprintln!(
            "lineup_profile scanout preview={preview} retained={held} dma_us={} render_us={}",
            readback.as_micros(),
            (t.elapsed() - readback).as_micros()
        );
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_check_rejects_replaced_panned_or_disabled_scanout() {
        let active = Output {
            crtc: 1,
            primary: 41,
            viewport: None,
            size: (1920, 1080),
            overlays: Vec::new(),
        };
        let mut current = Crtc::default();
        current.id = active.crtc;
        current.mode_valid = 1;
        current.mode.width = 1920;
        current.mode.height = 1080;
        current.fb_id = 42;
        assert!(
            active
                .check_primary(&current)
                .unwrap_err()
                .is::<FrameChanged>()
        );
        current.fb_id = active.primary;
        current.x = 1;
        assert!(
            active
                .check_primary(&current)
                .unwrap_err()
                .is::<FrameChanged>()
        );
        current.x = 0;
        current.mode_valid = 0;
        assert!(
            active
                .check_primary(&current)
                .unwrap_err()
                .is::<FrameChanged>()
        );
        current.mode_valid = 1;
        current.mode.height = 720;
        assert!(
            active
                .check_primary(&current)
                .unwrap_err()
                .is::<FrameChanged>()
        );
        current.mode.height = 1080;
        assert!(active.check_primary(&current).is_ok());
    }

    #[test]
    fn overlay_respects_premultiplied_alpha_placement_and_padded_rows() {
        let mut image = RgbImage::from_pixel(4, 3, image::Rgb([200, 80, 10]));
        let rect = Overlay {
            fb: 1,
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        let pixels = [
            0, 0, 0, 0, 10, 20, 30, 128, 255, 255, 255, 255, 250, 12, 3, 255, 0, 0, 0, 255,
        ];
        let layout = Pixels::Rgb {
            plane: Plane {
                offset: 0,
                pitch: 12,
                end: pixels.len(),
            },
            tiled: false,
        };
        render::blend(rect, &mut image, layout, &pixels).unwrap();
        assert_eq!(image.get_pixel(1, 1).0, [200, 80, 10]);
        assert_eq!(image.get_pixel(2, 1).0, [130, 60, 15]);
        assert_eq!(image.get_pixel(1, 2).0, [3, 12, 250]);
        assert_eq!(image.get_pixel(2, 2).0, [0, 0, 0]);
        assert_eq!(image.get_pixel(3, 1).0, [200, 80, 10]);
        assert!(render::blend(Overlay { x: 3, ..rect }, &mut image, layout, &pixels).is_err());
    }

    #[test]
    fn packed_overlay_expands_argb_nibbles_and_preserves_video_under_transparency() {
        let layout = Layout::from_fb(&Fb {
            format: AR12,
            width: 2,
            height: 2,
            pitches: [6, 0, 0, 0],
            handles: [1, 0, 0, 0],
            ..Default::default()
        })
        .unwrap();
        let mut image = RgbImage::from_pixel(2, 2, image::Rgb([30, 60, 90]));
        let rect = Overlay {
            fb: 1,
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let pixels = [0, 0, 0x12, 0xf3, 0xff, 0xff, 0x32, 0x81, 0, 0xf0];
        render::blend(rect, &mut image, layout.pixels, &pixels).unwrap();
        assert_eq!(
            image.as_raw(),
            &[30, 60, 90, 51, 17, 34, 31, 79, 76, 0, 0, 0]
        );
    }

    #[test]
    fn vc4_t_uses_parity_subtiles_and_padded_pitch() {
        let layout = Layout::from_fb(&Fb {
            width: 35,
            height: 49,
            format: AR24,
            handles: [1, 0, 0, 0],
            pitches: [384, 0, 0, 0], // 3 tiles, only 2 visible
            modifiers: [VC4_T, 0, 0, 0],
            ..Fb::default()
        })
        .unwrap();
        let mut raw = vec![0; 6 * 4096];
        let samples = [
            (0, 0, 0),
            (16, 0, 3072),
            (0, 16, 1024),
            (16, 16, 2048),
            (34, 3, 4096 + 56),
            (0, 32, 5 * 4096 + 2048),
            (16, 32, 5 * 4096 + 1024),
            (0, 48, 5 * 4096 + 3072),
            (16, 48, 5 * 4096),
            (5, 37, 5 * 4096 + 2048 + 256 + 64 + 16 + 4),
            (34, 48, 4 * 4096 + 3072 + 8),
        ];
        for (i, &(_, _, offset)) in samples.iter().enumerate() {
            raw[offset..offset + 4].copy_from_slice(&[11, 42, i as u8 + 1, 0]);
        }
        let rgb = render::compose(layout, &raw, (35, 49), vec![], false, false).unwrap();
        for (i, &(x, y, _)) in samples.iter().enumerate() {
            assert_eq!(
                rgb.get_pixel(x, y).0,
                [i as u8 + 1, 42, 11],
                "pixel {x},{y}"
            );
        }
    }

    #[test]
    fn preview_reads_only_sampled_rows_of_padded_linear_framebuffer() {
        let mut layout = Layout::from_fb(&Fb {
            format: XR24,
            width: 2,
            height: 7,
            pitches: [12, 0, 0, 0],
            offsets: [4, 0, 0, 0],
            handles: [1, 0, 0, 0],
            ..Default::default()
        })
        .unwrap();
        let data: Vec<u8> = (0..layout.map_len as u8).collect();
        let mut raw = Vec::new();
        unsafe { layout.snapshot(data.as_ptr(), &mut raw, ReadRows::LinearPreview(3)) };
        let image = render::compose(layout, &raw, (2, 3), vec![], false, false).unwrap();
        assert_eq!(
            image.into_raw(),
            [
                18, 17, 16, 22, 21, 20, 42, 41, 40, 46, 45, 44, 66, 65, 64, 70, 69, 68
            ]
        );
    }

    #[test]
    fn linear_xrgb_uses_pitch_without_requiring_last_row_padding() {
        let layout = Layout::from_fb(&Fb {
            width: 2,
            height: 2,
            format: XR24,
            handles: [1, 0, 0, 0],
            pitches: [12, 0, 0, 0],
            ..Fb::default()
        })
        .unwrap();
        let raw = [
            1, 2, 3, 99, 4, 5, 6, 99, 0, 0, 0, 0, 7, 8, 9, 99, 10, 11, 12, 99,
        ];
        let rgb = render::compose(layout, &raw, (2, 2), vec![], false, false).unwrap();
        assert_eq!(rgb.into_raw(), [3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);
    }

    fn padded_yu12() -> Fb {
        Fb {
            width: 3,
            height: 3,
            format: YU12,
            handles: [7, 7, 7, 0],
            pitches: [5, 4, 2, 0],
            offsets: [4, 24, 17, 0], // V precedes U in memory.
            ..Fb::default()
        }
    }

    #[test]
    fn pan_preview_reads_only_the_visible_luma_and_chroma() {
        assert!(capture_origin(1, false).is_err());
        assert!(capture_origin(u64::MAX, true).is_err());
        assert_eq!(capture_origin(0xffff, true).unwrap(), 0);
        let mut layout = Layout::from_fb(&padded_yu12()).unwrap();
        let src = Viewport {
            x: capture_origin(0x14000, true).unwrap(),
            y: capture_origin(0x1ffff, true).unwrap(),
            width: 1,
            height: 1,
        };
        for bad in [
            Viewport { x: 1, ..src },
            Viewport { height: 2, ..src },
            Viewport {
                width: usize::MAX,
                ..src
            },
        ] {
            assert!(layout.crop(bad).is_err());
        }
        layout.crop(src).unwrap();
        let dma: [u8; 30] = std::array::from_fn(|i| i as u8);
        let mut raw = Vec::new();
        unsafe { layout.snapshot(dma.as_ptr(), &mut raw, ReadRows::All) };
        assert_eq!(raw, [16, 29, 20]);
    }

    #[test]
    fn padded_yu12_captures_visible_limited_bt709_pixels() {
        let mut layout = Layout::from_fb(&padded_yu12()).unwrap();
        let mut dma = [u8::MAX; 30]; // No padding after the final U row.
        dma[4..7].copy_from_slice(&[16, 235, 81]);
        dma[9..12].copy_from_slice(&[126, 0, 145]);
        dma[14..17].copy_from_slice(&[128, 235, 41]);
        dma[24..26].copy_from_slice(&[128, 90]);
        dma[28..30].copy_from_slice(&[150, 240]);
        dma[17..19].copy_from_slice(&[128, 240]);
        dma[19..21].copy_from_slice(&[100, 110]);

        assert_eq!(layout.map_len, dma.len());
        let mut snapshot = Vec::new();
        unsafe { layout.snapshot(dma.as_ptr(), &mut snapshot, ReadRows::All) };
        let rgb = render::compose(layout, &snapshot, (3, 3), vec![], false, false).unwrap();
        assert_eq!(
            rgb.pixels().map(|pixel| pixel.0).collect::<Vec<_>>(),
            [
                [0, 0, 0],
                [255, 255, 255],
                [255, 24, 0],
                [128, 128, 128],
                [0, 0, 0],
                [255, 99, 70],
                [80, 141, 177],
                [205, 255, 255],
                [0, 15, 255],
            ]
        );
    }

    #[test]
    fn retained_overlay_copies_visible_rows_and_discards_interrupted_copies() {
        let mut layout = Layout::from_fb(&Fb {
            format: AR12,
            width: 2,
            height: 2,
            pitches: [6, 0, 0, 0],
            offsets: [1, 0, 0, 0],
            handles: [1, 0, 0, 0],
            ..Default::default()
        })
        .unwrap();
        let dma = [99, 1, 2, 3, 4, 99, 99, 5, 6, 7, 8];
        let mut raw = Vec::new();
        let mut copy = |raw: &mut Vec<u8>, interrupt_at| unsafe {
            layout.copy_snapshot(
                raw,
                ReadRows::Overlay { first: 0, step: 1 },
                |offset, dst, len| {
                    if offset == interrupt_at {
                        return Err(());
                    }
                    std::ptr::copy_nonoverlapping(dma[offset..][..len].as_ptr(), dst, len);
                    Ok(())
                },
            )
        };
        assert_eq!(copy(&mut raw, 7), Err(()));
        assert!(raw.is_empty());
        copy(&mut raw, usize::MAX).unwrap();
        assert_eq!(raw, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn yu12_rejects_mismatched_or_corrupt_planes() {
        for handles in [[0; 4], [7, 0, 7, 0], [7, 8, 7, 0], [7, 7, 7, 7]] {
            let fb = Fb {
                handles,
                ..padded_yu12()
            };
            assert!(
                Layout::from_fb(&fb).is_err(),
                "accepted handles {handles:?}"
            );
        }
        for fb in [
            Fb {
                modifiers: [0, VC4_T, 0, 0],
                ..padded_yu12()
            },
            Fb {
                pitches: [5, 1, 2, 0], // Odd luma width still needs two chroma samples.
                ..padded_yu12()
            },
            Fb {
                pitches: [5, 4, 2, 1],
                ..padded_yu12()
            },
            Fb {
                offsets: [4, 20, 17, 0], // U overlaps the last visible byte of V.
                ..padded_yu12()
            },
            Fb {
                offsets: [4, 24, u32::MAX, 0],
                ..padded_yu12()
            },
            Fb {
                pitches: [u32::MAX, 4, 2, 0],
                ..padded_yu12()
            },
        ] {
            assert!(Layout::from_fb(&fb).is_err());
        }
    }
}

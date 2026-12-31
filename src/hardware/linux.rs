use std::{
    env,
    ffi::{CStr, OsString, c_char, c_int, c_void},
    fs, io,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::FileTypeExt},
    },
    path::{Path, PathBuf},
};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Codec, node_status, open_node};

// Linux asm-generic ioctl encoding (also used by x86_64, aarch64 and arm).
pub(super) const WRITE: u32 = 1;
pub(super) const READ: u32 = 2;

pub(super) fn ioctl<T>(fd: &fs::File, dir: u32, kind: u8, nr: u8, data: &mut T) -> io::Result<()> {
    let request =
        ((dir << 30) | ((size_of::<T>() as u32) << 16) | ((kind as u32) << 8) | nr as u32) as _;
    // The UAPI structs used here are repr(C), initialized, and match the request size.
    if unsafe { libc::ioctl(fd.as_raw_fd(), request, data as *mut T) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn text(path: impl AsRef<Path>) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let s = s.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!s.is_empty()).then(|| s.to_owned())
}

pub(super) fn c_string(s: &[u8]) -> String {
    String::from_utf8_lossy(&s[..s.iter().position(|&b| b == 0).unwrap_or(s.len())]).into_owned()
}

pub(super) fn numbered(dir: &str, prefix: &str) -> Vec<PathBuf> {
    let mut list: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let index = name.to_str()?.strip_prefix(prefix)?.parse::<u32>().ok()?;
            Some((index, entry.path()))
        })
        .collect();
    list.sort_unstable_by_key(|(index, _)| *index);
    list.into_iter().map(|(_, p)| p).collect()
}

pub(super) fn model() -> String {
    [
        "/sys/firmware/devicetree/base/model",
        "/sys/class/dmi/id/product_name",
    ]
    .into_iter()
    .find_map(text)
    .unwrap_or_else(|| format!("Linux {}", env::consts::ARCH))
}

fn access(path: &Path, mode: libc::c_int) -> io::Result<()> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // Check credentials of this service, not the owner/group bits in isolation.
    if unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), mode, libc::AT_EACCESS) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn device_access(path: &Path) -> io::Result<()> {
    if !fs::metadata(path)?.file_type().is_char_device() {
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    }
    access(path, libc::R_OK | libc::W_OK)
}

fn executable(path: &Path) -> bool {
    path.is_file() && access(path, libc::X_OK).is_ok()
}

fn default_mpv(pi3: bool, desktop: bool, candidate: &Path) -> OsString {
    if pi3 && !desktop && executable(candidate) {
        // A rolling upgrade can leave a locally installed binary without one
        // of its shared libraries. Never make that break the stock player.
        if std::process::Command::new(candidate)
            .args(["--no-config", "--version"])
            .stdout(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            return candidate.into();
        }
        eprintln!(
            "LineUp: {} could not start; using system mpv",
            candidate.display()
        );
    }
    "mpv".into()
}

// Use one choice for playback, previews, probes and the benchmark fingerprint.
pub(crate) fn mpv_command() -> OsString {
    static COMMAND: std::sync::LazyLock<OsString> = std::sync::LazyLock::new(|| {
        env::var_os("LINEUP_MPV").unwrap_or_else(|| {
            default_mpv(
                super::pi3_host(),
                !matches!(session(), Session::Drm),
                Path::new("/usr/bin/mpv-drm-yu12"),
            )
        })
    });
    COMMAND.clone()
}

pub(super) fn mpv() -> Option<PathBuf> {
    let name = PathBuf::from(mpv_command());
    if name.as_os_str().as_bytes().contains(&b'/') {
        return executable(&name)
            .then(|| name.canonicalize().ok())
            .flatten();
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(&name))
        .find(|path| executable(path))
        .and_then(|path| path.canonicalize().ok())
}

fn socket(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.file_type().is_socket()) && access(path, libc::W_OK).is_ok()
}

fn local_wayland() -> bool {
    // libwayland otherwise defaults to wayland-0 even with no graphical session.
    let Some(name) = env::var_os("WAYLAND_DISPLAY").filter(|name| !name.is_empty()) else {
        return false;
    };
    let path = PathBuf::from(name);
    if path.is_absolute() {
        return socket(&path);
    }
    env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| socket(&Path::new(&dir).join(path)))
}

fn local_x11() -> bool {
    env::var("DISPLAY")
        .ok()
        .and_then(|name| {
            name.strip_prefix(':')
                .or_else(|| name.strip_prefix("unix:"))?
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        })
        .is_some_and(|index| socket(&PathBuf::from(format!("/tmp/.X11-unix/X{index}"))))
}

#[derive(Default, Debug, Serialize)]
pub(super) struct Display {
    pub usable: bool,
    pub connector: String,
    pub mode: String,
    pub status: String,
    pub output: &'static str,
    pub height: u32,
    pub hz: Option<f64>,
    pub card: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drm_mode: Option<String>,
    #[serde(skip)]
    pub bcm2835_hdmi: bool,
    edid: Option<String>,
    driver: Option<PathBuf>,
    other_connectors: Vec<(String, Option<String>, Option<String>)>,
}

impl Display {
    pub fn drm_connector(&self) -> Option<&str> {
        self.card.as_ref()?;
        self.connector
            .split_once('-')
            .map(|(_, connector)| connector)
    }
}

#[repr(C)]
#[derive(Copy, Clone, Default, PartialEq, Eq)]
pub(crate) struct Mode {
    pub(crate) clock: u32,
    pub(crate) width: u16,
    hsync_start: u16,
    hsync_end: u16,
    pub(crate) htotal: u16,
    hskew: u16,
    pub(crate) height: u16,
    vsync_start: u16,
    vsync_end: u16,
    pub(crate) vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

const MODE_PREFERRED: u32 = 1 << 3;
const MODE_INTERLACE: u32 = 1 << 4;
const MODE_DOUBLESCAN: u32 = 1 << 5;
pub(crate) const CONNECTOR_HDMI_A: u32 = 11;
pub(crate) const CONNECTOR_HDMI_B: u32 = 12;

impl Mode {
    fn hz(self) -> Option<f64> {
        let totals = f64::from(self.htotal) * f64::from(self.vtotal);
        if self.clock == 0 || totals == 0.0 {
            return (self.vrefresh > 0).then_some(f64::from(self.vrefresh));
        }
        let scan = f64::from(self.vscan.max(1))
            * if self.flags & MODE_DOUBLESCAN != 0 {
                2.0
            } else {
                1.0
            };
        Some(f64::from(self.clock) * 1000.0 * self.interlace_factor() / (totals * scan))
    }

    fn interlace_factor(self) -> f64 {
        if self.flags & MODE_INTERLACE != 0 {
            2.0
        } else {
            1.0
        }
    }

    pub(crate) fn progressive(self) -> bool {
        self.flags & (MODE_INTERLACE | MODE_DOUBLESCAN) == 0 && self.vscan <= 1
    }

    pub(crate) fn mpv_refresh_hundredths(self) -> u32 {
        // mpv calculates and rounds the timings, not the kernel's integer vrefresh.
        let hz = f64::from(self.clock) * 1000.0 / f64::from(self.htotal) / f64::from(self.vtotal)
            * self.interlace_factor();
        (hz * 100.0).round() as u32
    }
}

struct ModeChoice {
    timing: Mode,
    provenance: &'static str,
    drm_mode: Option<String>,
}

fn sixty_hz_mode(modes: &[Mode], preferred: Mode) -> Option<(Mode, &'static str)> {
    let mut saw_60 = false;
    let mut first_5994 = None;
    for &mode in modes {
        if (mode.width, mode.height) != (preferred.width, preferred.height) {
            continue;
        }
        // mpv takes the first numeric match even if it is interlaced. Do not
        // ask for a rate whose first match is not a normal progressive scan.
        match mode.mpv_refresh_hundredths() {
            6000 if !saw_60 => {
                if mode.progressive() {
                    return Some((mode, "60"));
                }
                saw_60 = true;
            }
            5994 if first_5994.is_none() => first_5994 = Some(mode),
            _ => {}
        }
    }
    first_5994
        .filter(|mode| mode.progressive())
        .map(|mode| (mode, "59.94"))
}

fn advertised_mode(modes: &[Mode], prefer_sixty: bool) -> Option<ModeChoice> {
    let &preferred = modes
        .iter()
        .find(|mode| mode.kind & MODE_PREFERRED != 0)
        .or(modes.first())
        .filter(|mode| mode.height != 0)?;
    if prefer_sixty && let Some((timing, refresh)) = sixty_hz_mode(modes, preferred) {
        return Some(ModeChoice {
            timing,
            provenance: "selected for DRM",
            drm_mode: Some(format!("{}x{}@{refresh}", timing.width, timing.height)),
        });
    }
    Some(ModeChoice {
        timing: preferred,
        provenance: "advertised",
        drm_mode: None,
    })
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct Connector {
    encoders_ptr: u64,
    pub(crate) modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    pub(crate) count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    pub(crate) encoder_id: u32,
    pub(crate) connector_id: u32,
    pub(crate) connector_type: u32,
    pub(crate) connector_type_id: u32,
    pub(crate) connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct Encoder {
    pub(crate) id: u32,
    kind: u32,
    pub(crate) crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct Crtc {
    pub(crate) connectors_ptr: u64,
    pub(crate) count_connectors: u32,
    pub(crate) id: u32,
    pub(crate) fb_id: u32,
    pub(crate) x: u32,
    pub(crate) y: u32,
    gamma_size: u32,
    pub(crate) mode_valid: u32,
    pub(crate) mode: Mode,
}

fn connector_output(
    fd: &fs::File,
    id: u32,
    desktop: bool,
    vc4_bcm2835: bool,
) -> Option<(Option<ModeChoice>, bool)> {
    let mut one = Mode::default();
    let mut connector = Connector {
        connector_id: id,
        count_modes: 1,
        modes_ptr: &mut one as *mut Mode as u64,
        ..Default::default()
    };
    // Nonzero count avoids triggering a forced connector reprobe or modeset.
    ioctl(fd, READ | WRITE, b'd', 0xa7, &mut connector).ok()?;
    let bcm2835_hdmi = vc4_bcm2835
        && matches!(
            connector.connector_type,
            CONNECTOR_HDMI_A | CONNECTOR_HDMI_B
        );
    let mode = connector_mode(fd, connector, one, desktop, bcm2835_hdmi);
    Some((mode, bcm2835_hdmi))
}

fn connector_mode(
    fd: &fs::File,
    mut connector: Connector,
    one: Mode,
    desktop: bool,
    prefer_sixty: bool,
) -> Option<ModeChoice> {
    if desktop && connector.encoder_id != 0 {
        let mut encoder = Encoder {
            id: connector.encoder_id,
            ..Default::default()
        };
        if ioctl(fd, READ | WRITE, b'd', 0xa6, &mut encoder).is_ok() && encoder.crtc_id != 0 {
            let mut crtc = Crtc {
                id: encoder.crtc_id,
                ..Default::default()
            };
            if ioctl(fd, READ | WRITE, b'd', 0xa1, &mut crtc).is_ok() && crtc.mode_valid != 0 {
                return Some(ModeChoice {
                    timing: crtc.mode,
                    provenance: "active",
                    drm_mode: None,
                });
            }
        }
    }
    if connector.count_modes == 1 {
        return advertised_mode(std::slice::from_ref(&one), prefer_sixty);
    }
    if !(2..=512).contains(&connector.count_modes) {
        return None;
    }
    let mut modes = vec![Mode::default(); connector.count_modes as usize];
    connector.modes_ptr = modes.as_mut_ptr() as u64;
    connector.count_props = 0;
    connector.count_encoders = 0;
    ioctl(fd, READ | WRITE, b'd', 0xa7, &mut connector).ok()?;
    if connector.count_modes as usize > modes.len() {
        // The list grew during a hotplug. DRM did not write the undersized buffer.
        return None;
    }
    advertised_mode(&modes[..connector.count_modes as usize], prefer_sixty)
}

const DRM_SYSFS: &str = "/sys/class/drm";
const DRI_DEVICES: &str = "/dev/dri";

enum Session {
    Desktop(&'static str),
    Inaccessible,
    Drm,
}

fn session() -> Session {
    let wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty());
    let x11 = env::var_os("DISPLAY").is_some_and(|s| !s.is_empty());
    if wayland && local_wayland() {
        Session::Desktop("wayland")
    } else if !wayland && x11 && local_x11() {
        Session::Desktop("x11")
    } else if wayland || x11 {
        Session::Inaccessible
    } else {
        Session::Drm
    }
}

pub(super) fn display(bcm2835_h264: bool) -> Display {
    display_at(
        Path::new(DRM_SYSFS),
        Path::new(DRI_DEVICES),
        session(),
        bcm2835_h264,
        open_node,
    )
}

fn display_at(
    sysfs: &Path,
    devices: &Path,
    session: Session,
    bcm2835_h264: bool,
    mut open_card: impl FnMut(&Path) -> io::Result<fs::File>,
) -> Display {
    let desktop = matches!(session, Session::Desktop(_));
    let mut d = Display {
        usable: desktop,
        output: match session {
            Session::Desktop(name) => name,
            _ => "headless",
        },
        status: if desktop {
            "session available (mode not verified)"
        } else {
            "missing"
        }
        .into(),
        ..Default::default()
    };
    let mut connectors: Vec<_> = fs::read_dir(sysfs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let (card, connector) = name.split_once('-')?;
            let n = card.strip_prefix("card")?.parse::<u32>().ok()?;
            // Writeback targets memory, not a display.
            if connector.starts_with("Writeback-") {
                return None;
            }
            Some((n, name, e.path()))
        })
        .collect();
    connectors.sort_unstable();
    let mut chosen = false;
    for (n, name, path) in connectors {
        if text(path.join("status")).as_deref() != Some("connected") {
            continue;
        }
        let modes = text(path.join("modes"));
        let edid = fs::read(path.join("edid"))
            .ok()
            .filter(|edid| !edid.is_empty())
            .map(|edid| format!("{:x}", Sha256::digest(edid)));
        d.other_connectors
            .push((name.clone(), modes.clone(), edid.clone()));
        let Some(modes) = modes else { continue };
        if chosen {
            continue;
        }
        if matches!(session, Session::Inaccessible) {
            d.status = "graphical session inaccessible".into();
            continue;
        }
        let card_name = format!("card{n}");
        let card = devices.join(&card_name);
        let id = text(path.join("connector_id")).and_then(|id| id.parse().ok());
        // Only open a primary node when there is a connector to query.
        let fd = if id.is_some() {
            open_card(&card).map(Some)
        } else {
            device_access(&card).map(|()| None)
        };
        if !desktop && let Err(e) = &fd {
            d.status = node_status(e).into();
            continue;
        }
        let driver = fs::read_link(sysfs.join(card_name).join("device/driver")).ok();
        let vc4_bcm2835 = !desktop
            && bcm2835_h264
            && driver
                .as_deref()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "vc4-drm");
        let (mode, bcm2835_hdmi) = fd
            .ok()
            .flatten()
            .zip(id)
            .and_then(|(fd, id)| connector_output(&fd, id, desktop, vc4_bcm2835))
            .unwrap_or_default();
        d.bcm2835_hdmi = bcm2835_hdmi;
        d.connector = name;
        d.edid = edid;
        d.driver = driver;
        d.usable = true;
        if !desktop {
            d.output = "drm";
            d.card = Some(card);
        }
        if let Some(ModeChoice {
            timing: m,
            provenance,
            drm_mode,
        }) = mode
        {
            d.height = m.height.into();
            d.hz = m.hz();
            d.drm_mode = drm_mode;
            d.mode = format!(
                "{}x{}{} ({provenance})",
                m.width,
                m.height,
                d.hz.map(|hz| format!(" @ {hz:.2} Hz")).unwrap_or_default()
            );
            d.status = "available".into();
        } else {
            let first = modes.lines().next().unwrap_or_default();
            d.height = first
                .split_once('x')
                .and_then(|(_, h)| h.parse().ok())
                .unwrap_or_default();
            d.mode = format!("{first} (advertised; refresh unknown)");
            d.status = "available (output not tested)".into();
        }
        chosen = true;
    }
    d
}

#[derive(Debug, PartialEq, Eq)]
struct PlaybackPcm<'a> {
    card: u32,
    device: u32,
    label: &'a str,
    name: &'a str,
    subdevices: u32,
}

fn playback_pcm(line: &str) -> Option<PlaybackPcm<'_>> {
    let (indices, rest) = line.split_once(':')?;
    let (card, id) = indices.split_once('-')?;
    let mut fields = rest.split(':').map(str::trim);
    let label = fields.next()?;
    let name = fields.next()?;
    let subdevices = fields
        .find_map(|field| field.strip_prefix("playback "))?
        .parse()
        .ok()?;
    Some(PlaybackPcm {
        card: card.trim().parse().ok()?,
        device: id.trim().parse().ok()?,
        label,
        name,
        subdevices,
    })
}

fn sound_card(line: &str) -> Option<(u32, &str)> {
    let (index, rest) = line.split_once('[')?;
    let (id, _) = rest.split_once(']')?;
    let id = id.trim();
    if id.is_empty()
        // ALSA can interpret numeric IDs as card indices.
        || id.bytes().all(|b| b.is_ascii_digit())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return None;
    }
    Some((index.trim().parse().ok()?, id))
}

struct AlsaHint {
    name: String,
    description: String,
}

type GetHint = unsafe extern "C" fn(*const c_void, *const c_char) -> *mut c_char;

fn hint_value<T>(
    get: GetHint,
    hint: *const c_void,
    key: &CStr,
    map: impl FnOnce(&CStr) -> T,
) -> Option<T> {
    let ptr = unsafe { get(hint, key.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    let value = map(unsafe { CStr::from_ptr(ptr) });
    unsafe { libc::free(ptr.cast()) };
    Some(value)
}

fn alsa_hints(pcms: &[PlaybackPcm<'_>], cards: &[(u32, &str)]) -> Vec<AlsaHint> {
    use crate::native::{Library, symbol};
    let Some(lib) = Library::open(c"libasound.so.2") else {
        return Vec::new();
    };
    // These functions only query configured PCM names and read control information.
    let Some((list, get, free)) = (|| {
        Some((
            symbol!(
                lib,
                c"snd_device_name_hint",
                unsafe extern "C" fn(c_int, *const c_char, *mut *mut *mut c_void) -> c_int
            ),
            symbol!(lib, c"snd_device_name_get_hint", GetHint),
            symbol!(
                lib,
                c"snd_device_name_free_hint",
                unsafe extern "C" fn(*mut *mut c_void) -> c_int
            ),
        ))
    })() else {
        return Vec::new();
    };
    let mut output = Vec::new();
    for card in cards.iter().filter_map(|&(index, _)| {
        if pcms.iter().any(|pcm| pcm.card == index) {
            c_int::try_from(index).ok()
        } else {
            None
        }
    }) {
        let mut hints = std::ptr::null_mut();
        // Query each card independently so an inaccessible control device
        // does not hide the routes on other cards.
        if unsafe { list(card, c"pcm".as_ptr(), &mut hints) } < 0 {
            continue;
        }
        // snd_device_name_hint returns a null-terminated array on success.
        for i in 0.. {
            let hint = unsafe { *hints.add(i) };
            if hint.is_null() {
                break;
            }
            if hint_value(get, hint, c"IOID", |io| io != c"Output") == Some(true) {
                continue;
            }
            let name = hint_value(get, hint, c"NAME", |name| {
                let name = name.to_str().ok()?;
                let (plugin, _) = name.split_once(":CARD=")?;
                matches!(plugin, "hdmi" | "default" | "plughw").then(|| name.to_owned())
            });
            if let Some(Some(name)) = name {
                let description = hint_value(get, hint, c"DESC", |desc| {
                    desc.to_str()
                        .unwrap_or_default()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned()
                })
                .unwrap_or_default();
                output.push(AlsaHint { name, description });
            }
        }
        unsafe { free(hints) };
    }
    output
}

fn alsa_route<'a>(
    hints: &'a [AlsaHint],
    card: &str,
    pcm: &PlaybackPcm<'_>,
    single_pcm: bool,
    unique_name: bool,
) -> Option<&'a str> {
    let matches = hints.iter().filter_map(|hint| {
        let (plugin, args) = hint.name.split_once(":CARD=")?;
        let (hint_card, index) = if let Some((id, index)) = args.split_once(",DEV=") {
            (id, Some(index.parse::<u32>().ok()?))
        } else {
            (args, None)
        };
        if hint_card != card {
            return None;
        }
        let named_pcm = unique_name
            && hint
                .description
                .strip_suffix(pcm.name)
                .is_some_and(|s| s.ends_with(", "));
        // HDMI DEV is an ALSA configuration index, not the kernel PCM
        // device number. Match its hint by PCM name, not by DEV.
        let priority = match plugin {
            "hdmi" if index.is_some() && named_pcm => 0,
            "hdmi" if index.is_some() && single_pcm => 1,
            "default" if index.is_none() && (single_pcm || named_pcm) => 2,
            "plughw" if index == Some(pcm.device) => 3,
            _ => return None,
        };
        Some((priority, hint.name.as_str()))
    });
    for priority in 0..=3 {
        let mut routes = matches
            .clone()
            .filter_map(|(rank, name)| (rank == priority).then_some(name));
        if let Some(route) = routes.next() {
            // Conflicting hints are not a reason to use a less specific
            // plugin. pcm_output can address this PCM directly.
            return routes.all(|other| other == route).then_some(route);
        }
    }
    None
}

fn pcm_output(
    snd: &Path,
    pcm: &PlaybackPcm<'_>,
    card_id: Option<&str>,
    hint: Option<&str>,
) -> (PathBuf, io::Result<String>) {
    let (card, device) = (pcm.card, pcm.device);
    let node = snd.join(format!("pcmC{card}D{device}p"));
    let id = device_access(&node).and_then(|()| {
        // The standard ALSA routes also open the card's control device.
        device_access(&snd.join(format!("controlC{card}")))?;
        if let Some(hint) = hint {
            return Ok(format!("alsa/{hint}"));
        }
        // Static musl cannot load libasound for its hints, but the external
        // mpv can open the kernel PCM through ALSA's standard plughw route.
        Ok(match card_id {
            Some(id) => format!("alsa/plughw:CARD={id},DEV={device}"),
            None => format!("alsa/plughw:CARD={card},DEV={device}"),
        })
    });
    (node, id)
}

#[derive(Debug, PartialEq, Eq)]
enum Eld {
    Missing,
    Unknown,
    Disconnected,
    Hdmi(Option<String>),
    DisplayPort(Option<String>),
}

impl Eld {
    fn from_proc(text: &str) -> Self {
        let (mut connection, mut monitor, mut valid) = (None, None, None);
        for line in text.lines() {
            let Some((field, value)) = line.trim_start().split_once(char::is_whitespace) else {
                continue;
            };
            let value = value.trim();
            match field {
                "monitor_present" if value == "0" => return Self::Disconnected,
                "eld_valid" => valid = Some(value == "1"),
                "connection_type" => connection = Some(value),
                "monitor_name" if !value.is_empty() => monitor = Some(value),
                _ => (),
            }
        }
        // SoC codecs can omit the HDA presence/validity flags. A named sink
        // is positive evidence there; an empty record can still say HDMI.
        if !valid.unwrap_or(monitor.is_some()) {
            return Self::Unknown;
        }
        match connection {
            Some("HDMI") => Self::Hdmi(monitor.map(str::to_owned)),
            Some("DisplayPort") => Self::DisplayPort(monitor.map(str::to_owned)),
            _ => Self::Unknown,
        }
    }

    fn from_control(data: &[u8; 512]) -> Self {
        // The HD-audio and SoC ELD controls return an all-zero buffer if
        // there is no usable ELD. This is not a missing control.
        let name_len = usize::from(data[4] & 0x1f);
        let sad_count = usize::from(data[5] >> 4);
        let len = 4 + 4 * usize::from(data[2]);
        if !matches!(data[0] >> 3, 2 | 31)
            || name_len > 16
            || 20 + name_len + 3 * sad_count > len
            || len > data.len()
        {
            return Self::Unknown;
        }
        let monitor = std::str::from_utf8(&data[20..20 + name_len])
            .ok()
            .map(|s| s.trim_matches(|c: char| c.is_whitespace() || c == '\0'))
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        match (data[5] >> 2) & 3 {
            0 => Self::Hdmi(monitor),
            1 => Self::DisplayPort(monitor),
            _ => Self::Unknown,
        }
    }

    fn label(&self) -> Option<String> {
        match self {
            Self::Hdmi(Some(monitor)) => Some(format!("HDMI · {monitor}")),
            Self::DisplayPort(Some(monitor)) => Some(format!("DisplayPort · {monitor}")),
            _ => None,
        }
    }
}

// ALSA's snd_ctl_elem_value UAPI. ELD is a PCM control keyed by the
// kernel device number, unlike HDA's eld#<codec>.<pin> proc filenames.
#[repr(C)]
struct ControlId {
    numid: u32,
    iface: c_int,
    device: u32,
    subdevice: u32,
    name: [u8; 44],
    index: u32,
}

#[repr(C)]
union ControlData {
    bytes: [u8; 512],
    longs: [libc::c_long; 128],
    long_longs: [i64; 64],
}

#[repr(C)]
struct ControlValue {
    id: ControlId,
    indirect: u32,
    data: ControlData,
    reserved: [u8; 128],
}

fn control_eld(control: &Path, device: u32) -> Eld {
    let Ok(fd) = fs::File::open(control) else {
        return Eld::Unknown;
    };
    let mut value = ControlValue {
        id: ControlId {
            numid: 0,
            iface: 3, // SNDRV_CTL_ELEM_IFACE_PCM
            device,
            subdevice: 0,
            name: [0; 44],
            index: 0,
        },
        indirect: 0,
        data: ControlData { longs: [0; 128] },
        reserved: [0; 128],
    };
    value.id.name[..3].copy_from_slice(b"ELD");
    match ioctl(&fd, READ | WRITE, b'U', 0x12, &mut value) {
        Ok(()) => Eld::from_control(unsafe { &value.data.bytes }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Eld::Missing,
        Err(_) => Eld::Unknown,
    }
}

fn card_eld(asound: &Path, card: u32) -> Eld {
    let entries = match fs::read_dir(asound.join(format!("card{card}"))) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Eld::Missing,
        Err(_) => return Eld::Unknown,
    };
    let mut path = None;
    for entry in entries {
        let Ok(entry) = entry else {
            return Eld::Unknown;
        };
        if entry.file_name().as_bytes().starts_with(b"eld#") {
            if path.is_some() {
                return Eld::Unknown;
            }
            path = Some(entry.path());
        }
    }
    match path {
        Some(path) => text(path).map_or(Eld::Unknown, |eld| Eld::from_proc(&eld)),
        None => Eld::Missing,
    }
}

fn pcm_eld(asound: &Path, snd: &Path, pcm: &PlaybackPcm<'_>, single_pcm: bool) -> Eld {
    // A card-wide record only identifies a PCM if there is exactly one of each.
    let card = if single_pcm {
        card_eld(asound, pcm.card)
    } else {
        Eld::Missing
    };
    if !matches!(card, Eld::Missing | Eld::Unknown) {
        return card;
    }
    match control_eld(&snd.join(format!("controlC{}", pcm.card)), pcm.device) {
        Eld::Missing => card,
        eld => eld,
    }
}

fn same_av_device(audio: &Path, video: &Path) -> bool {
    if audio == video {
        return true;
    }
    // A GPU's HDMI audio can be a separate PCI function on the same slot.
    fn pci_slot(path: &Path) -> Option<&str> {
        path.file_name()?
            .to_str()?
            .rsplit_once('.')
            .map(|(slot, _)| slot)
    }
    audio.parent() == video.parent()
        && fs::read_link(audio.join("subsystem"))
            .is_ok_and(|bus| bus.file_name().is_some_and(|name| name == "pci"))
        && pci_slot(audio).is_some_and(|slot| pci_slot(video) == Some(slot))
}

fn edid_has_pcm_audio(edid: &[u8]) -> bool {
    let mut blocks = edid.chunks_exact(128);
    let Some(base) = blocks.next() else {
        return false;
    };
    if !base.starts_with(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]) {
        return false;
    }
    blocks.take(usize::from(base[126])).any(|block| {
        if block[0] != 2 || block.iter().copied().fold(0u8, u8::wrapping_add) != 0 {
            return false;
        }
        if block[3] & 0x40 != 0 {
            return true; // CTA Basic Audio includes stereo LPCM.
        }
        let Some(mut data) = block[..127].get(4..usize::from(block[2])) else {
            return false;
        };
        while let Some((&header, payload)) = data.split_first() {
            let Some((entry, rest)) = payload.split_at_checked(usize::from(header & 31)) else {
                break;
            };
            if header >> 5 == 1 && entry.chunks_exact(3).any(|sad| (sad[0] >> 3) & 15 == 1) {
                return true;
            }
            data = rest;
        }
        false
    })
}

fn active_hdmi(sysfs: &Path, card: u32) -> bool {
    let Ok(audio) = sysfs
        .join(format!("sound/card{card}/device"))
        .canonicalize()
    else {
        return false;
    };
    let drm = sysfs.join("drm");
    let Ok(connectors) = fs::read_dir(&drm) else {
        return false;
    };
    let mut hdmi = None;
    for entry in connectors {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        let Some((gpu, connector)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        let Some((kind, _)) = connector.rsplit_once('-') else {
            continue;
        };
        if !matches!(
            kind,
            "HDMI-A" | "HDMI-B" | "DP" | "eDP" | "DVI-I" | "DVI-D" | "USB"
        ) {
            continue;
        }
        let Ok(video) = drm.join(gpu).join("device").canonicalize() else {
            continue;
        };
        if !same_av_device(&audio, &video) {
            continue;
        }
        // Even a disconnected second digital connector could be this PCM's
        // real endpoint. Without ELD, require an unambiguous relationship.
        if !matches!(kind, "HDMI-A" | "HDMI-B") || hdmi.is_some() {
            return false;
        }
        hdmi = Some(entry.path());
    }
    hdmi.is_some_and(|path| {
        text(path.join("status")).as_deref() == Some("connected")
            && text(path.join("enabled")).as_deref() == Some("enabled")
            && fs::read(path.join("edid")).is_ok_and(|edid| edid_has_pcm_audio(&edid))
    })
}

const PCM_AVAILABLE: &str = "available (not opened)";

pub(crate) fn preferred_hdmi(device: &Value) -> Option<&str> {
    let entries = device["audio_devices"].as_array()?;
    for state in ["connected", "active_display"] {
        let mut ids = entries
            .iter()
            .filter(|entry| entry["hdmi_state"] == state && entry["status"] == PCM_AVAILABLE)
            .filter_map(|entry| entry["id"].as_str().filter(|id| id.starts_with("alsa/")));
        if let Some(id) = ids.next() {
            return ids.next().is_none().then_some(id);
        }
    }
    None
}

pub(super) fn audio() -> (Vec<String>, Vec<Value>) {
    let (mut output, mut devices) = (Vec::new(), Vec::new());
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        for (name, server, id) in [
            ("PipeWire", "pipewire-0", "pipewire"),
            ("PulseAudio", "pulse/native", "pulse"),
        ] {
            let path = Path::new(&runtime).join(server);
            if socket(&path) {
                output.push(name.into());
                devices.push(json!({
                    "name": name, "id": id, "node": path, "status": "server available",
                }));
            }
        }
    }
    let first_alsa = devices.len();
    scan_alsa(&mut devices, true);
    output.extend(
        devices[first_alsa..]
            .iter()
            .filter(|device| device["status"] == PCM_AVAILABLE)
            .filter_map(|device| device["name"].as_str())
            .map(str::to_owned),
    );
    (output, devices)
}

pub(super) fn passive_audio() -> Vec<Value> {
    let mut devices = Vec::new();
    // Do not load ALSA configuration or query plugins, even for name hints.
    scan_alsa(&mut devices, false);
    devices
}

fn scan_alsa(devices: &mut Vec<Value>, load_hints: bool) {
    alsa_outputs(
        Path::new("/proc/asound"),
        Path::new("/sys/class"),
        Path::new("/dev/snd"),
        |pcms, cards| {
            if load_hints {
                alsa_hints(pcms, cards)
            } else {
                Vec::new()
            }
        },
        devices,
    );
}

fn alsa_outputs(
    asound: &Path,
    sysfs: &Path,
    snd: &Path,
    hints: impl FnOnce(&[PlaybackPcm<'_>], &[(u32, &str)]) -> Vec<AlsaHint>,
    devices: &mut Vec<Value>,
) {
    let Some(pcm) = text(asound.join("pcm")) else {
        return;
    };
    let pcms: Vec<_> = pcm.lines().filter_map(playback_pcm).collect();
    if pcms.is_empty() {
        return;
    }
    let cards = text(asound.join("cards")).unwrap_or_default();
    let cards: Vec<_> = cards.lines().filter_map(sound_card).collect();
    let hints = hints(&pcms, &cards);
    for pcm in &pcms {
        let (card, device) = (pcm.card, pcm.device);
        let siblings = || {
            pcms.iter()
                .filter(|other| other.card == card && other.device != device)
        };
        let single_pcm = siblings().next().is_none();
        let unique_name = !siblings().any(|other| other.name == pcm.name);
        let card_id = cards
            .iter()
            .find_map(|&(index, id)| (index == card).then_some(id));
        let route = card_id.and_then(|id| alsa_route(&hints, id, pcm, single_pcm, unique_name));
        let hdmi_hint = route.is_some_and(|id| id.starts_with("hdmi:"));
        // VC4's PCM can be named only "MAI PCM" when ALSA hints aren't loaded.
        let vc4_hdmi = card_id.is_some_and(|id| {
            id.strip_prefix("vc4hdmi")
                .is_some_and(|index| index.bytes().all(|b| b.is_ascii_digit()))
        });
        let hdmi_pcm = hdmi_hint
            || vc4_hdmi
            || [pcm.label, pcm.name]
                .iter()
                .any(|label| label.split_ascii_whitespace().any(|word| word == "HDMI"));
        let eld = pcm_eld(asound, snd, pcm, single_pcm);
        let monitor = eld.label();
        let name = monitor.as_deref().unwrap_or(match eld {
            Eld::Hdmi(_) => "HDMI",
            Eld::DisplayPort(_) => "DisplayPort",
            _ if (hdmi_hint || vc4_hdmi) && !pcm.label.starts_with("HDMI") => "HDMI",
            _ => pcm.label,
        });
        let drm_hdmi =
            matches!(eld, Eld::Missing) && hdmi_pcm && single_pcm && active_hdmi(sysfs, card);
        // A per-card default can be redirected in ALSA configuration and is
        // not an address for the HDMI PCM identified by the evidence above.
        let route = route.filter(|route| {
            !(drm_hdmi || matches!(eld, Eld::Hdmi(_))) || !route.starts_with("default:")
        });
        let (node, id) = pcm_output(snd, pcm, card_id, route);
        let (status, id) = match id {
            Err(err) => (node_status(&err), None),
            Ok(id) => (PCM_AVAILABLE, Some(id)),
        };
        let hdmi_state = match eld {
            Eld::Hdmi(_) => Some("connected"),
            Eld::DisplayPort(_) => Some("displayport"),
            Eld::Disconnected => Some("disconnected"),
            Eld::Missing | Eld::Unknown if !hdmi_pcm => None,
            Eld::Missing if drm_hdmi => Some("active_display"),
            Eld::Missing | Eld::Unknown => Some("unknown"),
        };
        let mut entry = json!({
            "name": name, "id": id, "node": node, "status": status, "subdevices": pcm.subdevices,
        });
        if let Some(state) = hdmi_state {
            entry["hdmi_state"] = state.into();
        }
        devices.push(entry);
    }
}

#[repr(C)]
struct VideoCap {
    driver: [u8; 16],
    card: [u8; 32],
    bus: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct VideoFormat {
    index: u32,
    queue: u32,
    flags: u32,
    description: [u8; 32],
    fourcc: u32,
    mbus_code: u32,
    reserved: [u32; 3],
}

fn coded_format(fourcc: u32) -> Option<(&'static str, bool)> {
    Some(match &fourcc.to_le_bytes() {
        b"H264" | b"AVC1" | b"M264" => ("h264", false),
        b"S264" => ("h264", true),
        b"VP90" => ("vp9", false),
        b"VP9F" => ("vp9", true),
        b"AV01" => ("av1", false),
        b"AV1F" => ("av1", true),
        b"HEVC" => ("hevc", false),
        b"S265" => ("hevc", true),
        b"VP80" => ("vp8", false),
        b"VP8F" => ("vp8", true),
        b"MPG1" => ("mpeg1video", false),
        b"MPG2" => ("mpeg2video", false),
        b"MG2S" => ("mpeg2video", true),
        b"MPG4" | b"XVID" => ("mpeg4", false),
        b"VC1G" | b"VC1L" => ("vc1", false),
        b"H263" => ("h263", false),
        _ => return None,
    })
}

fn formats(fd: &fs::File, queue: u32) -> impl Iterator<Item = VideoFormat> + '_ {
    (0..256).map_while(move |index| {
        let mut fmt = VideoFormat {
            index,
            queue,
            ..unsafe { std::mem::zeroed() }
        };
        ioctl(fd, READ | WRITE, b'V', 2, &mut fmt).ok()?;
        Some(fmt)
    })
}

fn video_device(fd: &fs::File, path: &Path, codecs: &mut Vec<Codec>) -> io::Result<Value> {
    let mut cap: VideoCap = unsafe { std::mem::zeroed() };
    ioctl(fd, READ, b'V', 0, &mut cap)?;
    let driver = c_string(&cap.driver);
    let caps = if cap.capabilities & 0x80000000 != 0 {
        cap.device_caps
    } else {
        cap.capabilities
    };
    let mut coded = Vec::new();
    // Streaming mem-to-mem decoders take coded OUTPUT and return raw CAPTURE.
    const STREAMING: u32 = 0x04000000;
    for (m2m, output, capture) in [(0x8000, 2, 1), (0x4000, 10, 9)] {
        if caps & STREAMING == 0
            || caps & m2m == 0
            || !formats(fd, capture).any(|fmt| fmt.flags & 1 == 0)
        {
            continue;
        }
        for fmt in formats(fd, output).filter(|fmt| fmt.flags & 1 != 0 && fmt.flags & 2 == 0) {
            let Some((codec, stateless)) = coded_format(fmt.fourcc) else {
                continue;
            };
            let api = if stateless { "stateless" } else { "stateful" };
            let label = c_string(&fmt.description);
            coded.push(json!({
                "name": codec, "api": api, "format": label,
                "fourcc": String::from_utf8_lossy(&fmt.fourcc.to_le_bytes()),
            }));
            Codec::advertised(
                codecs,
                codec,
                format!("{api} V4L2: {driver} ({label}; {})", path.display()),
            );
        }
    }
    Ok(
        json!({"node":path,"status":"accessible","driver":driver,"name":c_string(&cap.card),
        "bus":c_string(&cap.bus),"version":cap.version,"coded_inputs":coded}),
    )
}

fn render_device(path: &Path, sysfs: &Path) -> Value {
    let driver = path
        .file_name()
        .and_then(|name| fs::read_link(sysfs.join(name).join("device/driver")).ok());
    // On DRM devices with fbdev emulation, even closing a render node can
    // restore the console mode on the last close. Discovery only needs access.
    let status = match device_access(path) {
        Ok(()) => "accessible",
        Err(err) => node_status(&err),
    };
    json!({"node":path,"status":status,"driver":driver})
}

pub(super) fn decoders(codecs: &mut Vec<Codec>) -> (Vec<Value>, Vec<Value>) {
    let video = numbered("/dev", "video")
        .into_iter()
        .map(|path| {
            open_node(&path)
                .and_then(|fd| video_device(&fd, &path, codecs))
                .unwrap_or_else(|err| json!({"node":path,"status":node_status(&err)}))
        })
        .collect();
    let render = numbered(DRI_DEVICES, "renderD")
        .into_iter()
        .map(|path| render_device(&path, Path::new(DRM_SYSFS)))
        .collect();
    (video, render)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_working_fork_on_a_dedicated_pi_replaces_stock_mpv() {
        let working = Path::new("/bin/true");
        assert_eq!(default_mpv(true, false, working), working.as_os_str());
        assert_eq!(default_mpv(true, true, working), "mpv");
        assert_eq!(default_mpv(false, false, working), "mpv");
        assert_eq!(default_mpv(true, false, Path::new("/bin/false")), "mpv");
    }

    #[test]
    fn media_ioctl_layout_matches_linux_uapi() {
        assert_eq!(size_of::<VideoCap>(), 104);
        assert_eq!(size_of::<VideoFormat>(), 64);
        assert_eq!(size_of::<Connector>(), 80);
        assert_eq!(size_of::<Encoder>(), 20);
        assert_eq!(size_of::<Crtc>(), 104);
    }

    #[test]
    fn display_only_opens_a_card_for_a_queryable_screen() {
        let root = tempfile::tempdir().unwrap();
        let sysfs = root.path().join("drm");
        let devices = root.path().join("dri");
        fs::create_dir(&devices).unwrap();
        std::os::unix::fs::symlink("/dev/null", devices.join("card0")).unwrap();
        for (connector, status, modes) in [
            ("HDMI-A-1", "disconnected", "1920x1080\n"),
            ("Composite-1", "unknown", "720x480\n"),
            ("Writeback-1", "connected", "1920x1080\n"),
            ("DP-1", "connected", ""),
        ] {
            let path = sysfs.join(format!("card0-{connector}"));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("status"), status).unwrap();
            fs::write(path.join("modes"), modes).unwrap();
            fs::write(path.join("connector_id"), "42").unwrap();
        }
        let no_open = |path: &Path| panic!("unexpected DRM open: {}", path.display());
        let d = display_at(&sysfs, &devices, Session::Drm, true, no_open);
        assert!(!d.usable);
        assert_eq!(d.output, "headless");

        let d = display_at(&sysfs, &devices, Session::Desktop("wayland"), true, no_open);
        assert!(d.usable);
        assert_eq!(d.output, "wayland");

        let hdmi = sysfs.join("card0-HDMI-A-1");
        fs::write(hdmi.join("status"), "connected").unwrap();
        let d = display_at(&sysfs, &devices, Session::Inaccessible, true, no_open);
        assert!(!d.usable);
        assert_eq!(d.status, "graphical session inaccessible");

        let d = display_at(&sysfs, &devices, Session::Drm, true, open_node);
        assert!(d.usable);
        assert_eq!(d.output, "drm");
        assert_eq!(d.drm_connector(), Some("HDMI-A-1"));
        assert_eq!(d.height, 1080);

        fs::remove_file(hdmi.join("connector_id")).unwrap();
        let d = display_at(&sysfs, &devices, Session::Drm, true, no_open);
        assert_eq!(d.drm_connector(), Some("HDMI-A-1"));
        assert_eq!(d.height, 1080);

        fs::write(hdmi.join("status"), "disconnected").unwrap();
        let d = display_at(&sysfs, &devices, Session::Drm, true, no_open);
        assert!(!d.usable);
        assert!(d.card.is_none());
    }

    #[test]
    fn render_inventory_reports_device_access_without_claiming_regular_files_are_devices() {
        let root = tempfile::tempdir().unwrap();
        let node = root.path().join("renderD128");
        assert_eq!(render_device(&node, root.path())["status"], "missing");
        fs::write(&node, []).unwrap();
        assert_eq!(render_device(&node, root.path())["status"], "missing");
        fs::remove_file(&node).unwrap();
        std::os::unix::fs::symlink("/dev/null", &node).unwrap();
        assert_eq!(render_device(&node, root.path())["status"], "accessible");
    }

    const HD_60: Mode = Mode {
        clock: 148_500,
        width: 1920,
        hsync_start: 0,
        hsync_end: 0,
        htotal: 2200,
        hskew: 0,
        height: 1080,
        vsync_start: 0,
        vsync_end: 0,
        vtotal: 1125,
        vscan: 0,
        vrefresh: 60,
        flags: 0,
        kind: 0,
        name: [0; 32],
    };
    const HD_5994: Mode = Mode {
        clock: 148_352,
        ..HD_60
    };
    const PREFERRED_50: Mode = Mode {
        htotal: 2640,
        vrefresh: 50,
        kind: MODE_PREFERRED,
        ..HD_60
    };

    #[test]
    fn hdmi_prefers_whole_60_over_fractional_and_reports_the_selected_timing() {
        let choice = advertised_mode(&[HD_5994, PREFERRED_50, HD_60], true).unwrap();
        assert_eq!(choice.drm_mode.as_deref(), Some("1920x1080@60"));
        assert_eq!(choice.timing.hz(), Some(60.0));

        let choice = advertised_mode(&[PREFERRED_50, HD_5994], true).unwrap();
        assert_eq!(choice.drm_mode.as_deref(), Some("1920x1080@59.94"));
        assert!((choice.timing.hz().unwrap() - 59.94).abs() < 0.001);
    }

    #[test]
    fn hdmi_never_requests_a_numeric_mode_that_mpv_resolves_to_interlaced() {
        let interlaced_60 = Mode {
            clock: HD_60.clock / 2,
            flags: MODE_INTERLACE,
            ..HD_60
        };
        let interlaced_5994 = Mode {
            clock: HD_5994.clock / 2,
            ..interlaced_60
        };
        let choice = advertised_mode(&[PREFERRED_50, interlaced_60, HD_60, HD_5994], true).unwrap();
        assert_eq!(choice.drm_mode.as_deref(), Some("1920x1080@59.94"));

        let choice = advertised_mode(
            &[interlaced_60, HD_60, interlaced_5994, HD_5994, PREFERRED_50],
            true,
        )
        .unwrap();
        assert_eq!(choice.drm_mode, None);
        assert_eq!(choice.timing.hz(), Some(50.0));

        let choice = advertised_mode(&[PREFERRED_50, HD_60, interlaced_60], true).unwrap();
        assert_eq!(choice.drm_mode.as_deref(), Some("1920x1080@60"));
    }

    #[test]
    fn hdmi_does_not_override_other_outputs_or_change_the_preferred_dimensions() {
        let lower_60 = Mode {
            width: 1280,
            height: 720,
            htotal: 1650,
            vtotal: 750,
            clock: 74_250,
            ..HD_60
        };
        let narrower_60 = Mode {
            width: 1440,
            ..HD_60
        };
        let slower = Mode {
            clock: 148_000,
            ..HD_60
        };
        let missing_timings = Mode { clock: 0, ..HD_60 };
        let doublescan = Mode {
            flags: MODE_DOUBLESCAN,
            ..HD_60
        };
        for (modes, opt_in) in [
            (&[HD_60, PREFERRED_50][..], false),
            (
                &[
                    PREFERRED_50,
                    lower_60,
                    narrower_60,
                    slower,
                    missing_timings,
                    doublescan,
                ][..],
                true,
            ),
        ] {
            let choice = advertised_mode(modes, opt_in).unwrap();
            assert_eq!(choice.drm_mode, None);
            assert_eq!((choice.timing.width, choice.timing.height), (1920, 1080));
            assert_eq!(choice.timing.hz(), Some(50.0));
        }
    }

    #[test]
    fn pcm_lists_only_playback_and_retains_analog_and_hdmi() {
        assert_eq!(
            playback_pcm("00-00: bcm2835 HDMI 1 : bcm2835 HDMI 1 : playback 1"),
            Some(PlaybackPcm {
                card: 0,
                device: 0,
                label: "bcm2835 HDMI 1",
                name: "bcm2835 HDMI 1",
                subdevices: 1,
            })
        );
        assert_eq!(
            playback_pcm("01-00: bcm2835 Headphones : bcm2835 Headphones : playback 8"),
            Some(PlaybackPcm {
                card: 1,
                device: 0,
                label: "bcm2835 Headphones",
                name: "bcm2835 Headphones",
                subdevices: 8,
            })
        );
        assert_eq!(
            playback_pcm("02-10: USB Audio : USB Audio : capture 1"),
            None
        );
    }

    #[test]
    fn hdmi_uses_the_advertised_plugin_index_not_the_kernel_pcm_index() {
        let pcm = playback_pcm("02-07: HDMI 1 : HDMI 1 : playback 1").unwrap();
        let card = sound_card(" 2 [HDMI           ]: HDA-Intel - HDA HDMI").unwrap();
        let hint = |name: &str, description: &str| AlsaHint {
            name: name.into(),
            description: description.into(),
        };
        let hints = [
            hint("hdmi:CARD=HDMI,DEV=0", "HDA HDMI, HDMI 0"),
            hint("hdmi:CARD=HDMI,DEV=1", "HDA HDMI, HDMI 1"),
            hint("hdmi:CARD=Other,DEV=1", "Other HDMI, HDMI 1"),
        ];
        assert_eq!(
            alsa_route(&hints, card.1, &pcm, false, true),
            Some("hdmi:CARD=HDMI,DEV=1")
        );
        assert_eq!(alsa_route(&hints, card.1, &pcm, false, false), None);
        assert_eq!(
            alsa_route(&hints, card.1, &pcm, true, true),
            Some("hdmi:CARD=HDMI,DEV=1")
        );
        assert_eq!(alsa_route(&hints, card.1, &pcm, true, false), None);
    }

    #[test]
    fn hdmi_plugin_wins_over_the_card_default_for_an_hdmi_pcm() {
        let pcm =
            playback_pcm("00-00: MAI PCM i2s-hifi-0 : MAI PCM i2s-hifi-0 : playback 1").unwrap();
        let (_, card) = sound_card(" 0 [vc4hdmi        ]: vc4-hdmi - vc4-hdmi").unwrap();
        let hints = [
            AlsaHint {
                name: "default:CARD=vc4hdmi".into(),
                description: String::new(),
            },
            AlsaHint {
                name: "hdmi:CARD=vc4hdmi,DEV=0".into(),
                description: String::new(),
            },
        ];
        assert_eq!(
            alsa_route(&hints, card, &pcm, true, true),
            Some("hdmi:CARD=vc4hdmi,DEV=0")
        );
    }

    #[test]
    fn alsa_fallback_uses_kernel_pcm_numbers_and_preserves_a_native_route() {
        let root = tempfile::tempdir().unwrap();
        let snd = root.path();
        for node in ["controlC2", "pcmC2D7p"] {
            std::os::unix::fs::symlink("/dev/null", snd.join(node)).unwrap();
        }
        let pcm = playback_pcm("02-07: HDMI 1 : HDMI 1 : playback 1").unwrap();
        let (_, card) = sound_card(" 2 [HDMI           ]: HDA-Intel - HDA HDMI").unwrap();
        assert_eq!(
            pcm_output(snd, &pcm, Some(card), None).1.unwrap(),
            "alsa/plughw:CARD=HDMI,DEV=7"
        );
        assert_eq!(
            pcm_output(snd, &pcm, Some(card), Some("hdmi:CARD=HDMI,DEV=1"))
                .1
                .unwrap(),
            "alsa/hdmi:CARD=HDMI,DEV=1"
        );
        let numeric_id = sound_card(" 2 [1              ]: HDA-Intel - HDA HDMI").map(|(_, id)| id);
        assert_eq!(
            pcm_output(snd, &pcm, numeric_id, None).1.unwrap(),
            "alsa/plughw:CARD=2,DEV=7"
        );
    }

    #[test]
    fn alsa_fallback_requires_the_playback_and_control_nodes() {
        let root = tempfile::tempdir().unwrap();
        let snd = root.path();
        let pcm = playback_pcm("02-07: HDMI 1 : HDMI 1 : playback 1").unwrap();
        let node = snd.join("pcmC2D7p");
        fs::write(&node, []).unwrap();
        std::os::unix::fs::symlink("/dev/null", snd.join("controlC2")).unwrap();
        assert_eq!(
            pcm_output(snd, &pcm, Some("HDMI"), None)
                .1
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENODEV)
        );
        fs::remove_file(&node).unwrap();
        std::os::unix::fs::symlink("/dev/null", &node).unwrap();
        fs::remove_file(snd.join("controlC2")).unwrap();
        assert_eq!(
            pcm_output(snd, &pcm, Some("HDMI"), None)
                .1
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn eld_names_the_display_without_using_stale_monitor_data() {
        let eld = "monitor_name\tPanasonic-TV\nconnection_type\tHDMI\nsad0_channels 2";
        assert_eq!(
            Eld::from_proc(eld).label().as_deref(),
            Some("HDMI · Panasonic-TV")
        );
        assert_eq!(
            Eld::from_proc(&format!("eld_valid 0\nmonitor_present 0\n{eld}")),
            Eld::Disconnected
        );
        assert_eq!(
            Eld::from_proc(&format!("monitor_present 1\neld_valid 0\n{eld}")),
            Eld::Unknown
        );
        assert_eq!(
            Eld::from_proc("monitor_present 1\neld_valid 1\nconnection_type HDMI"),
            Eld::Hdmi(None)
        );
        assert_eq!(Eld::from_proc("connection_type HDMI"), Eld::Unknown);
    }

    #[test]
    fn pcm_eld_distinguishes_hdmi_displayport_and_an_empty_control() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<ControlId>(), 64);
            assert_eq!(std::mem::offset_of!(ControlValue, data), 72);
            assert_eq!(size_of::<ControlValue>(), 1224);
        }
        let mut data = [0; 512];
        assert_eq!(Eld::from_control(&data), Eld::Unknown);
        data[0] = 2 << 3; // CEA-861D version
        data[2] = 9; // ELD baseline length, excluding the four-byte header
        data[4] = 12; // monitor name length
        data[5] = 1 << 4; // one SAD, connection type HDMI
        data[20..32].copy_from_slice(b"Panasonic-TV");
        assert_eq!(
            Eld::from_control(&data),
            Eld::Hdmi(Some("Panasonic-TV".into()))
        );
        data[5] |= 1 << 2;
        assert_eq!(
            Eld::from_control(&data),
            Eld::DisplayPort(Some("Panasonic-TV".into()))
        );
    }

    #[test]
    fn pi_auto_uses_the_connected_pcm_with_or_without_alsa_hints() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let asound = root.path().join("asound");
        let snd = root.path().join("snd");
        fs::create_dir_all(asound.join("card1")).unwrap();
        fs::create_dir(&snd).unwrap();
        fs::write(
            asound.join("cards"),
            " 0 [Headphones     ]: bcm2835_headpho - bcm2835 Headphones\n\
             1 [vc4hdmi        ]: vc4-hdmi - vc4-hdmi\n",
        )
        .unwrap();
        let headphones = "00-00: bcm2835 Headphones : bcm2835 Headphones : playback 8\n";
        let hdmi = "01-00: MAI PCM i2s-hifi-0 : MAI PCM i2s-hifi-0 : playback 1\n";
        for node in ["controlC0", "controlC1", "pcmC0D0p", "pcmC1D0p"] {
            symlink("/dev/null", snd.join(node)).unwrap();
        }
        let scan = |hints| {
            let mut devices = Vec::new();
            alsa_outputs(&asound, root.path(), &snd, |_, _| hints, &mut devices);
            json!({"audio_devices": devices})
        };

        fs::write(asound.join("pcm"), headphones).unwrap();
        assert_eq!(preferred_hdmi(&scan(Vec::new())), None);

        fs::write(asound.join("pcm"), format!("{headphones}{hdmi}")).unwrap();
        let no_sink = scan(Vec::new());
        assert_eq!(no_sink["audio_devices"][1]["hdmi_state"], "unknown");
        assert_eq!(preferred_hdmi(&no_sink), None);
        let eld = asound.join("card1/eld#0");
        let tv = "monitor_name\tPanasonic-TV\nconnection_type\tHDMI\nsad0_channels 2";
        fs::write(&eld, tv).unwrap();
        let fallback = scan(Vec::new());
        assert_eq!(
            fallback["audio_devices"][0]["id"],
            "alsa/plughw:CARD=Headphones,DEV=0"
        );
        assert_eq!(fallback["audio_devices"][1]["name"], "HDMI · Panasonic-TV");
        assert_eq!(
            preferred_hdmi(&fallback),
            Some("alsa/plughw:CARD=vc4hdmi,DEV=0")
        );

        let redirected_default = scan(vec![AlsaHint {
            name: "default:CARD=vc4hdmi".into(),
            description: String::new(),
        }]);
        assert_eq!(
            preferred_hdmi(&redirected_default),
            Some("alsa/plughw:CARD=vc4hdmi,DEV=0")
        );

        let hints = scan(vec![AlsaHint {
            name: "hdmi:CARD=vc4hdmi,DEV=0".into(),
            description: String::new(),
        }]);
        assert_eq!(preferred_hdmi(&hints), Some("alsa/hdmi:CARD=vc4hdmi,DEV=0"));

        fs::write(&eld, format!("monitor_present 0\n{tv}")).unwrap();
        let disconnected = scan(Vec::new());
        assert_eq!(
            disconnected["audio_devices"][1]["hdmi_state"],
            "disconnected"
        );
        assert_eq!(preferred_hdmi(&disconnected), None);

        fs::write(&eld, tv.replace("HDMI", "DisplayPort")).unwrap();
        assert_eq!(preferred_hdmi(&scan(Vec::new())), None);
        fs::write(&eld, tv).unwrap();
        fs::remove_file(snd.join("controlC1")).unwrap();
        assert_eq!(preferred_hdmi(&scan(Vec::new())), None);
    }

    #[test]
    fn drm_fallback_needs_a_unique_active_audio_capable_hdmi_on_the_same_gpu() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let sysfs = root.path();
        let audio = sysfs.join("0000:01:00.1");
        let video = sysfs.join("0000:01:00.0");
        let unrelated = sysfs.join("0000:02:00.1");
        for dir in [&audio, &video, &unrelated, &sysfs.join("bus/pci")] {
            fs::create_dir_all(dir).unwrap();
        }
        for dir in [&audio, &unrelated] {
            symlink(sysfs.join("bus/pci"), dir.join("subsystem")).unwrap();
        }
        let sound = sysfs.join("sound/card4/device");
        let gpu = sysfs.join("drm/card1/device");
        fs::create_dir_all(sound.parent().unwrap()).unwrap();
        fs::create_dir_all(gpu.parent().unwrap()).unwrap();
        symlink(audio, &sound).unwrap();
        symlink(video, &gpu).unwrap();

        let hdmi = sysfs.join("drm/card1-HDMI-A-1");
        fs::create_dir(&hdmi).unwrap();
        fs::write(hdmi.join("status"), "connected").unwrap();
        fs::write(hdmi.join("enabled"), "enabled").unwrap();
        let mut edid = [0u8; 256];
        edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        edid[126] = 1;
        edid[128..132].copy_from_slice(&[2, 3, 4, 0x40]);
        edid[255] = 0u8.wrapping_sub(2 + 3 + 4 + 0x40);
        fs::write(hdmi.join("edid"), edid).unwrap();

        assert!(active_hdmi(sysfs, 4));
        fs::write(hdmi.join("enabled"), "disabled").unwrap();
        assert!(!active_hdmi(sysfs, 4));
        fs::write(hdmi.join("enabled"), "enabled").unwrap();
        fs::write(hdmi.join("status"), "disconnected").unwrap();
        assert!(!active_hdmi(sysfs, 4));
        fs::write(hdmi.join("status"), "connected").unwrap();

        let dp = sysfs.join("drm/card1-DP-1");
        fs::create_dir(&dp).unwrap();
        fs::write(dp.join("status"), "disconnected").unwrap();
        assert!(!active_hdmi(sysfs, 4)); // The PCM could belong to DP instead.
        fs::remove_dir_all(dp).unwrap();

        fs::remove_file(&sound).unwrap();
        symlink(unrelated, sound).unwrap();
        assert!(!active_hdmi(sysfs, 4)); // An unrelated display cannot prove this route.
    }

    #[test]
    fn hdmi_preference_prioritizes_eld_and_does_not_break_ties_by_inventory_order() {
        let available = |id, state| json!({"id": id, "status": PCM_AVAILABLE, "hdmi_state": state});
        let mut entries = vec![
            available("alsa/hdmi:CARD=Fallback", "active_display"),
            available("alsa/hdmi:CARD=TV", "connected"),
            json!({"id": "alsa/hdmi:CARD=Inaccessible", "status": "permission denied",
                   "hdmi_state": "connected"}),
        ];
        assert_eq!(
            preferred_hdmi(&json!({"audio_devices": entries})),
            Some("alsa/hdmi:CARD=TV")
        );
        entries.push(available("alsa/hdmi:CARD=OtherTV", "connected"));
        assert_eq!(preferred_hdmi(&json!({"audio_devices": entries})), None);
        entries.remove(3);
        entries.remove(1);
        assert_eq!(
            preferred_hdmi(&json!({"audio_devices": entries})),
            Some("alsa/hdmi:CARD=Fallback")
        );
    }

    #[test]
    fn decoder_formats_are_coded_not_camera_formats() {
        assert_eq!(
            coded_format(u32::from_le_bytes(*b"S264")),
            Some(("h264", true))
        );
        assert_eq!(
            coded_format(u32::from_le_bytes(*b"AVC1")),
            Some(("h264", false))
        );
        assert_eq!(coded_format(u32::from_le_bytes(*b"NV12")), None);
    }

    #[test]
    fn refresh_uses_mode_timing_and_interlace_flag() {
        let mode = Mode {
            clock: 148352,
            htotal: 2200,
            vtotal: 1125,
            ..Default::default()
        };
        assert!((mode.hz().unwrap() - 59.94).abs() < 0.001);
        let mode = Mode {
            clock: 74250,
            flags: 1 << 4,
            ..mode
        };
        assert_eq!(mode.hz(), Some(60.0));
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{process::Command, sync::Mutex};

use crate::player::{AUDIO_PREROLL, V4L2_QUEUE_BYTES, V4L2_QUEUE_FRAMES, v4l2_frame_queue};

use super::{AUTO_SAFE, Codec, V4L2_COPY, V4L2_H264_CANDIDATES, snapshot, stateful_h264_nodes, va};

pub(super) mod process;

static RUNNING: Mutex<()> = Mutex::const_new(());
const CACHE_VERSION: u32 = 9; // Change when the workload, output path or pass criteria change.
const SAMPLE_SECONDS: u64 = 6;
const SUSTAINED_COPIES: usize = 4;
const CACHE_FIELDS: &[&str] = &[
    "renderer",
    "render_path",
    "gpu_context",
    "audio_active",
    "audio_device",
    "codecs",
    "recommended",
    "max_height",
    "fps",
    "recommended_codec",
    "reason",
    "tested",
    "tests",
    "vaapi",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    dev: u64,
    inode: u64,
    bytes: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some(Stamp {
        dev: m.dev(),
        inode: m.ino(),
        bytes: m.size(),
        mtime: m.mtime(),
        mtime_ns: m.mtime_nsec(),
        ctime: m.ctime(),
        ctime_ns: m.ctime_nsec(),
    })
}

pub(super) fn fingerprint(devices: &Value, mpv: Option<&Path>) -> String {
    let mut sha = Sha256::new();
    sha.update(CACHE_VERSION.to_le_bytes());
    sha.update(devices.to_string());
    for path in [
        "/etc/machine-id",
        "/proc/sys/kernel/osrelease",
        "/proc/version",
    ] {
        if let Ok(bytes) = fs::read(path) {
            sha.update(bytes);
        }
    }
    if let Some(nodes) = devices["video_devices"].as_array() {
        let mut decoders = stateful_h264_nodes(nodes).peekable();
        if decoders.peek().is_some() {
            if let Ok(notes) = fs::read("/sys/kernel/notes") {
                sha.update(notes);
            }
            for node in decoders {
                if let Some(name) = node["node"].as_str().and_then(|s| Path::new(s).file_name()) {
                    let module = Path::new("/sys/class/video4linux")
                        .join(name)
                        .join("device/driver/module");
                    // VIDIOC_QUERYCAP's version can stay the same across DKMS rebuilds.
                    for field in ["notes/.note.gnu.build-id", "srcversion", "version"] {
                        if let Ok(bytes) = fs::read(module.join(field)) {
                            sha.update(field);
                            sha.update(bytes);
                            break;
                        }
                    }
                }
            }
        }
    }
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "XAUTHORITY",
        "PULSE_SERVER",
        "PIPEWIRE_REMOTE",
        "ALSA_CONFIG_PATH",
        "AUDIODEV",
        "LINEUP_NULL_AUDIO",
        "LIBVA_DRIVER_NAME",
        "LIBVA_DRIVERS_PATH",
        "LIBGL_ALWAYS_SOFTWARE",
        "MESA_LOADER_DRIVER_OVERRIDE",
        "GALLIUM_DRIVER",
        "DRI_PRIME",
        "GBM_BACKEND",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LINEUP_MPV",
    ] {
        if let Some(value) = env::var_os(key) {
            sha.update(key);
            sha.update(value.as_encoded_bytes());
            sha.update([0]);
        }
    }
    let state = |path: &Path| (path.to_path_buf(), stamp(path));
    sha.update(
        json!([
            mpv.map(state),
            state(Path::new("/etc/ld.so.cache")),
            state(Path::new("/etc/asound.conf")),
            env::var_os("HOME").map(|h| state(&Path::new(&h).join(".asoundrc"))),
            env::var_os("ALSA_CONFIG_PATH").map(|p| state(Path::new(&p))),
        ])
        .to_string(),
    );
    format!("{:x}", sha.finalize())
}

fn cache_path() -> Option<PathBuf> {
    let dir = env::var_os("STATE_DIRECTORY")
        .and_then(|v| env::split_paths(&v).next())
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join("lineup"))
        })
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".local/state/lineup")))?;
    Some(dir.join("hardware-tests.json"))
}

const CACHE_BYTES: u64 = 512 * 1024;
const HISTORY_LIMIT: usize = 6;
const HISTORY_FIELDS: &[&str] = &[
    "label",
    "status",
    "name",
    "profile",
    "bit_depth",
    "width",
    "height",
    "fps",
    "audio",
    "audio_device",
    "vo",
    "gpu_context",
    "display_refresh",
    "renderer",
    "render_path",
    "hardware",
    "hwdec",
    "decoder",
    "hwdec_interop",
    "copy_back",
    "dropped",
    "startup_dropped",
    "total_dropped",
    "avsync_p95_ms",
    "realtime_ratio",
    "cpu_share",
    "system_busy_share",
    "wall_seconds",
    "reason",
    "failure_kind",
    "decoder_issue",
    "decoder_detail",
    "retry_issue",
    "retry_detail",
    "v4l2_unavailable",
    "software_after_init",
];

#[derive(Serialize, Deserialize)]
struct Cache {
    key: String,
    libraries: BTreeMap<PathBuf, Stamp>,
    evidence: BTreeMap<String, Value>,
    #[serde(default)]
    history: Vec<Value>,
    #[serde(default)]
    retained: bool,
}

impl Cache {
    fn matching(&self, key: &str) -> bool {
        self.key == key
            // A run with no recorded dependencies can be diagnostic-only.
            && (!self.libraries.is_empty() || self.evidence.is_empty())
            && self
                .libraries
                .iter()
                .all(|(path, old)| stamp(path).as_ref() == Some(old))
    }

    fn read(path: &Path) -> Option<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > CACHE_BYTES {
            return None;
        }
        let input = std::io::BufReader::new(file.take(CACHE_BYTES));
        let mut cache: Self = serde_json::from_reader(input).ok()?;
        cache.history.truncate(HISTORY_LIMIT);
        Some(cache)
    }

    fn load(path: &Path, key: &str) -> Option<Self> {
        Self::read(path).filter(|cache| cache.matching(key))
    }

    fn apply_evidence(&mut self, device: &mut Value) {
        for &field in CACHE_FIELDS {
            if let Some(value) = self.evidence.remove(field) {
                device[field] = value;
            }
        }
    }

    fn retains(&self, device: &Value, video: &[Value]) -> bool {
        let e = &self.evidence;
        let old_tier = (
            e.get("max_height").and_then(Value::as_u64).unwrap_or(0),
            e.get("fps").and_then(Value::as_u64).unwrap_or(0),
        );
        let new_tier = (
            device["max_height"].as_u64().unwrap_or(0),
            device["fps"].as_u64().unwrap_or(0),
        );
        if !e.get("tested").is_some_and(|v| v == true)
            || !e.get("recommended").is_some_and(|v| v == "video")
            || !e.get("recommended_codec").is_some_and(|v| v == "h264")
            || new_tier > old_tier
        {
            return false;
        }
        let Some(old_pass) = e.get("tests").and_then(Value::as_array).and_then(|rows| {
            rows.iter()
                .find(|row| verified_v4l2(row) && tier(row) == old_tier)
        }) else {
            return false;
        };
        let mut obstructed = false;
        for row in video.iter().filter(|row| row["name"] == "h264") {
            let (height, fps) = tier(row);
            // Startup at a lower tier can prevent the run from even trying
            // the previously verified tier with V4L2.
            let relevant = height <= old_tier.0 && fps <= old_tier.1;
            let init = row["failure_kind"] == "decoder_init"
                || (row["status"] == "passed" && row["hwdec"] != V4L2_COPY);
            let transient = init
                && matches!(
                    row["decoder_issue"].as_str(),
                    Some("fallback" | "timeout" | "startup" | "release")
                );
            let software_after_init = row["software_after_init"] == true && row["hardware"] != true;
            if row["decoder_issue"] == "unavailable"
                || (verified_v4l2(row)
                    && height >= old_tier.0
                    && fps >= old_tier.1
                    && row["width"].as_u64() >= old_pass["width"].as_u64())
                || (row["status"] == "failed"
                    && (row["failure_kind"] == "output"
                        || (!transient && (row["hardware"] == true || row["hwdec"] == V4L2_COPY))
                        || (relevant
                            && row["failure_kind"] == "performance"
                            && !software_after_init)))
            {
                return false;
            }
            obstructed |= relevant && (transient || software_after_init);
        }
        obstructed
    }
}

fn tier(row: &Value) -> (u64, u64) {
    (
        row["height"].as_u64().unwrap_or(0),
        row["fps"].as_u64().unwrap_or(0),
    )
}

fn real_video_outputs(row: &Value) -> bool {
    string(row["vo"].as_str()).is_some() && string(row["audio"].as_str()).is_some()
}

fn verified_v4l2(row: &Value) -> bool {
    row["name"] == "h264"
        && row["status"] == "passed"
        && row["hardware"] == true
        && row["hwdec"] == V4L2_COPY
        && row["width"].as_u64().is_some_and(|width| width > 0)
        && row["height"].as_u64().is_some_and(|height| height > 0)
        && row["fps"].as_u64().is_some_and(|fps| fps > 0)
        && real_video_outputs(row)
}

pub(super) fn restore(device: &mut Value, key: &str) {
    let Some(mut cache) = cache_path().and_then(|path| Cache::load(&path, key)) else {
        return;
    };
    cache.apply_evidence(device);
    device["benchmark_retained"] = json!(cache.retained);
    device["benchmark_history"] = Value::Array(cache.history);
}

// The passive verifier does not open DRM devices to reproduce the fingerprint.
// Report these observations as history only, never as current capabilities.
pub(super) fn previous_runs() -> Vec<Value> {
    cache_path()
        .and_then(|path| Cache::read(&path))
        .map_or_else(Vec::new, |cache| cache.history)
}

fn history_run(device: &Value, quick: bool, retained: bool) -> Value {
    let tests: Vec<Value> = device["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            Value::Object(
                HISTORY_FIELDS
                    .iter()
                    .filter_map(|&field| {
                        let value = match row.get(field)? {
                            Value::String(text) => {
                                let end =
                                    text.char_indices().nth(200).map_or(text.len(), |(i, _)| i);
                                Value::String(text[..end].into())
                            }
                            value @ (Value::Bool(_) | Value::Number(_)) => value.clone(),
                            _ => return None,
                        };
                        Some((field.into(), value))
                    })
                    .collect(),
            )
        })
        .collect();
    let mut run = json!({
        "timestamp": std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs(),
        "quick": quick,
        "retained": retained,
        "recommended": device["recommended"],
        "max_height": device["max_height"],
        "fps": device["fps"],
        "recommended_codec": device["recommended_codec"],
    });
    run["tests"] = Value::Array(tests);
    run
}

fn record(device: &mut Value, key: String, paths: BTreeSet<PathBuf>, quick: bool) -> Result<()> {
    record_at(device, key, paths, quick, cache_path().as_deref())
}

fn record_at(
    device: &mut Value,
    key: String,
    paths: BTreeSet<PathBuf>,
    quick: bool,
    path: Option<&Path>,
) -> Result<()> {
    let Some(path) = path else {
        let latest = history_run(device, quick, false);
        device["benchmark_retained"] = json!(false);
        device["benchmark_history"] = Value::Array(vec![latest]);
        return Ok(());
    };
    let previous = Cache::load(path, &key);
    let libraries = paths
        .into_iter()
        .map(|path| stamp(&path).map(|s| (path, s)))
        .collect::<Option<BTreeMap<_, _>>>()
        .unwrap_or_default();
    let video = device["tests"]
        .as_array()
        .and_then(|rows| rows.get(1..))
        .unwrap_or_default();
    let measured = device["tested"] == true && !libraries.is_empty();
    let cacheable = measured && (video.is_empty() || video.iter().any(real_video_outputs));
    // A decoder may time out before it delivers even one frame. That does
    // not make the new run a pass, or invalidate a pass on the same outputs.
    let retained = measured
        && previous
            .as_ref()
            .is_some_and(|cache| cache.retains(device, video));
    let latest = history_run(device, quick, retained);
    let mut cache = match previous {
        // Keep the original stamps: the new run did not verify this decoder.
        Some(mut previous) if retained => {
            previous.retained = true;
            previous
        }
        previous => {
            let (history, previous_libraries) = previous
                .map(|cache| (cache.history, cache.libraries))
                .unwrap_or_default();
            Cache {
                key,
                libraries: if libraries.is_empty() {
                    previous_libraries
                } else {
                    libraries
                },
                evidence: if cacheable {
                    CACHE_FIELDS
                        .iter()
                        .filter_map(|&field| Some((field.into(), device.get(field)?.clone())))
                        .collect()
                } else {
                    BTreeMap::new()
                },
                history,
                retained: false,
            }
        }
    };
    cache.history.insert(0, latest);
    cache.history.truncate(HISTORY_LIMIT);

    let result = save(path, &mut cache);
    if retained {
        cache.apply_evidence(device);
    }
    device["benchmark_retained"] = json!(retained);
    device["benchmark_history"] = Value::Array(cache.history);
    result
}

fn save(path: &Path, cache: &mut Cache) -> Result<()> {
    // Keep on-disk and published history in sync if storage is tight.
    let mut bytes = serde_json::to_vec(cache)?;
    while bytes.len() as u64 > CACHE_BYTES {
        cache
            .history
            .pop()
            .context("benchmark evidence exceeds 512 KiB")?;
        bytes.clear();
        serde_json::to_writer(&mut bytes, cache)?;
    }
    let dir = path.parent().context("missing benchmark cache directory")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&bytes)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[derive(Copy, Clone)]
pub(super) struct Sample {
    codec: &'static str,
    profile: &'static str,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: u32,
    pub(super) bytes: &'static [u8],
}

macro_rules! sample {
    ($codec:literal, $profile:literal, $w:literal, $h:literal, $fps:literal) => {
        Sample {
            codec: $codec,
            profile: $profile,
            width: $w,
            height: $h,
            fps: $fps,
            bytes: include_bytes!(concat!(
                "../../samples/",
                $codec,
                "-",
                stringify!($h),
                "p",
                stringify!($fps),
                ".mp4"
            )),
        }
    };
}

const H264_360P30: Sample = sample!("h264", "High", 640, 360, 30);
const BASELINE: Sample = sample!("h264", "High", 854, 480, 30);
pub(super) const H264_720P30: Sample = sample!("h264", "High", 1280, 720, 30);
const H264_1080P30: Sample = sample!("h264", "High", 1920, 1080, 30);
const QUICK_VIDEO: &[Sample] = &[H264_720P30, BASELINE, H264_360P30];
const SLOW_VIDEO: &[Sample] = &[BASELINE, H264_360P30];
const VIDEO: &[Sample] = &[
    H264_720P30,
    BASELINE,
    H264_360P30,
    H264_1080P30,
    sample!("h264", "High", 1280, 720, 60),
    sample!("h264", "High", 1920, 1080, 60),
    sample!("vp9", "Profile 0", 1280, 720, 30),
    sample!("hevc", "Main", 1280, 720, 30),
];

fn video_candidates(quick: bool, cores: usize, codecs: &[Codec]) -> &'static [Sample] {
    if !quick {
        VIDEO
    } else if cores <= 4 && !codecs.iter().any(|codec| codec.hardware) {
        SLOW_VIDEO
    } else {
        QUICK_VIDEO
    }
}

impl Sample {
    fn label(self) -> String {
        format!(
            "{} {}p{}",
            match self.codec {
                "h264" => "H.264",
                "vp9" => "VP9",
                "hevc" => "HEVC",
                name => name,
            },
            self.height,
            self.fps
        )
    }

    fn fits(self, height: u64, refresh: Option<f64>) -> bool {
        (height == 0 || u64::from(self.height) <= height)
            && refresh.is_none_or(|hz| f64::from(self.fps) <= hz + 0.11)
    }
}

#[derive(Deserialize, Serialize)]
struct PresentationSize {
    filtered: Option<[u32; 2]>,
    drawn: Option<[u32; 2]>,
}

#[derive(Default, Deserialize)]
struct Point {
    position: f64,
    wall: f64,
    cpu: f64,
    busy: Option<u64>,
    total: Option<u64>,
    #[serde(rename = "frame-drop-count")]
    dropped: Option<u64>,
    #[serde(rename = "decoder-frame-drop-count")]
    decoder_dropped: Option<u64>,
    #[serde(rename = "container-fps")]
    fps: Option<f64>,
    #[serde(rename = "display-fps")]
    refresh: Option<f64>,
    width: Option<u32>,
    height: Option<u32>,
    presentation_size: Option<PresentationSize>,
    codec: Option<String>,
    #[serde(rename = "current-ao")]
    ao: Option<String>,
    #[serde(rename = "audio-device")]
    audio_device: Option<String>,
    #[serde(rename = "current-vo")]
    vo: Option<String>,
    #[serde(rename = "current-gpu-context")]
    context: Option<String>,
    #[serde(rename = "hwdec-current")]
    hwdec: Option<String>,
    #[serde(rename = "hwdec-interop")]
    interop: Option<String>,
    #[serde(rename = "video-codec")]
    decoder: Option<String>,
}

#[derive(Deserialize)]
struct Measurement {
    #[serde(rename = "end")]
    end_reason: String,
    #[serde(default)]
    first: Point,
    #[serde(default)]
    last: Point,
    av_samples: Option<usize>,
    av_p95: Option<f64>,
    max_stall: Option<f64>,
    #[serde(default)]
    dependencies: Vec<PathBuf>,
}

impl Measurement {
    fn has_full_size_video(&self, sample: Sample) -> bool {
        let covers = |size: Option<[u32; 2]>| {
            size.is_some_and(|[w, h]| w >= sample.width && h >= sample.height)
        };
        [&self.first, &self.last].into_iter().all(|p| {
            p.presentation_size
                .as_ref()
                .is_some_and(|size| covers(size.filtered) && covers(size.drawn))
        })
    }
}

struct ResultRow {
    sample: Sample,
    row: Value,
}

fn quick_upgrade(passed: &ResultRow, display_height: u64) -> &'static [Sample] {
    // Spend one additional trial only after the stateful decoder verified the
    // ordinary 720p tier, regardless of renderer. Keep that pass if 1080p fails.
    if passed.sample.height == H264_720P30.height
        && passed.row["hwdec"] == V4L2_COPY
        && display_height >= u64::from(H264_1080P30.height)
    {
        &[H264_1080P30]
    } else {
        &[]
    }
}

fn string(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty() && *v != "no" && *v != "null")
}

pub(super) fn is_software_renderer(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "llvmpipe",
        "softpipe",
        "swrast",
        "swiftshader",
        "software rasterizer",
        "software renderer",
        "mesa x11",
        "lavapipe",
    ]
    .iter()
    .any(|needle| name.contains(needle))
}

fn renderer<'a>(vo: Option<&str>, gl: Option<&'a str>, yu12: bool) -> (&'a str, &'static str) {
    if let Some(name) = gl.filter(|_| matches!(vo, Some("gpu" | "gpu-next"))) {
        if is_software_renderer(name) {
            (name, "software")
        } else {
            (name, "GPU")
        }
    } else {
        match vo {
            Some("drm") if yu12 => ("DRM YUV plane · adaptive OSD", "mixed"),
            Some("drm") => ("DRM display plane (software rendering)", "mixed"),
            Some("x11") => ("X11 software output", "software"),
            Some("wlshm") => ("Wayland shared-memory output", "software"),
            _ => ("Unknown renderer", "unknown"),
        }
    }
}

mod decoder;
pub(super) use decoder::smoke_detail;

fn evaluate(
    m: &Measurement,
    sample: Option<Sample>,
    cores: usize,
    refresh: Option<f64>,
) -> (Option<String>, Value) {
    let (a, b) = (&m.first, &m.last);
    let wall = b.wall - a.wall;
    let played = b.position - a.position;
    let speed = (wall > 0.0).then(|| played / wall);
    let cpu = (wall > 0.0).then(|| (b.cpu - a.cpu) / wall / cores as f64);
    let busy = a
        .total
        .zip(b.total)
        .and_then(|(a, b)| b.checked_sub(a))
        .filter(|&n| n > 0)
        .zip(a.busy.zip(b.busy).and_then(|(a, b)| b.checked_sub(a)))
        .map(|(total, busy)| busy as f64 / total as f64);
    let count = |a: Option<u64>, b: Option<u64>| b?.checked_sub(a?);
    let drops = count(a.dropped, b.dropped)
        .zip(count(a.decoder_dropped, b.decoder_dropped))
        .map(|(vo, vd)| vo + vd);
    let absolute_drops = |p: &Point| p.dropped.zip(p.decoder_dropped).map(|(vo, vd)| vo + vd);
    let hwdec = string(b.hwdec.as_deref());
    let ao = string(b.ao.as_deref());
    let vo = string(b.vo.as_deref());
    let mut failure = None;
    if m.end_reason != "eof" {
        let kind = if ao.is_some() && (sample.is_none() || vo.is_some()) {
            "performance"
        } else {
            "incomplete"
        };
        failure = Some((kind, "mpv ended before completing playback".into()));
    } else if b.wall == 0.0 {
        failure = Some(("incomplete", "mpv did not report playback data".into()));
    } else if ao.is_none() {
        failure = Some(("output", "No real audio output opened".into()));
    } else if sample.is_some() && vo.is_none() {
        failure = Some(("output", "No real video output opened".into()));
    } else if wall < if sample.is_some() { 3.8 } else { 1.4 }
        || b.position < if sample.is_some() { 5.7 } else { 2.0 }
        || !speed.is_some_and(|s| (0.975..=1.025).contains(&s))
        || !m.max_stall.is_some_and(|s| s <= 0.22)
    {
        failure = Some((
            "performance",
            "Sample did not sustain real-time playback".into(),
        ));
    } else if !cpu.is_some_and(|s| (0.0..0.75).contains(&s))
        || !busy.is_some_and(|s| (0.0..0.90).contains(&s))
    {
        failure = Some(("performance", "Insufficient measured CPU headroom".into()));
    } else if let Some(s) = sample {
        if b.codec.as_deref() != Some(s.codec)
            || b.width != Some(s.width)
            || b.height != Some(s.height)
            || !b
                .fps
                .is_some_and(|fps| (fps - f64::from(s.fps)).abs() < 0.1)
        {
            failure = Some((
                "incomplete",
                "Could not observe the expected video format and active output".into(),
            ));
        } else if !s.fits(0, b.refresh.or(refresh))
            || (s.fps > 30 && b.refresh.or(refresh).is_none())
        {
            failure = Some((
                "output",
                "Display refresh does not verify this frame rate".into(),
            ));
        } else if !drops.is_some_and(|n| n as f64 / (played * f64::from(s.fps)) < 0.005) {
            failure = Some((
                "performance",
                drops.map_or("Frame drops not reported".into(), |n| {
                    format!("Dropped frames after startup: {n}")
                }),
            ));
        } else if !m.av_p95.is_some_and(|p95| p95 < 0.080) || m.av_samples.unwrap_or(0) < 20 {
            failure = Some((
                "performance",
                "A/V sync did not meet the 80 ms limit or could not be measured".into(),
            ));
        }
    }
    let mut row = json!({
        "audio":ao,"audio_device":b.audio_device,"vo":vo,"gpu_context":b.context,
        "hardware":hwdec.is_some(),"hwdec":hwdec,"decoder":b.decoder,"hwdec_interop":b.interop,
        "copy_back":hwdec.filter(|s| s.ends_with("-copy")).map(|_| true),"dropped":drops,
        "startup_dropped":absolute_drops(a),"total_dropped":absolute_drops(b),
        "avsync_p95_ms":m.av_p95.map(|v| v * 1000.0),"realtime_ratio":speed,"cpu_share":cpu,
        "system_busy_share":busy,"wall_seconds":wall,"display_refresh":b.refresh.or(refresh),
    });
    let reason = failure.map(|(kind, reason)| {
        row["failure_kind"] = json!(kind);
        reason
    });
    (reason, row)
}

fn option(command: &mut Command, key: &str, value: &std::ffi::OsStr) {
    let mut arg = std::ffi::OsString::from(key);
    arg.push(value);
    command.arg(arg);
}

struct Outputs<'a> {
    device: &'a Value,
    audio: Option<&'a str>,
}

async fn trial(
    exe: &Path,
    work: &Path,
    outputs: &Outputs<'_>,
    sample: Option<Sample>,
    hwdec: &str,
    cores: usize,
    paths: &mut BTreeSet<PathBuf>,
) -> Result<Value> {
    let device = outputs.device;
    let stateful = sample.is_some_and(|s| s.codec == "h264") && hwdec == V4L2_H264_CANDIDATES;
    let witness = stateful.then(|| work.join("v4l2-witness"));
    let mut input = work.join("sample.mp4");
    tokio::fs::write(&input, sample.unwrap_or(BASELINE).bytes).await?;
    let mut command = Command::new(exe);
    command.kill_on_drop(true).stdin(Stdio::null()).args([
        "--no-config",
        "--no-ytdl",
        "--no-load-scripts",
        "--no-osc",
        "--no-input-default-bindings",
        "--input-terminal=no",
        "--audio-file-auto=no",
        "--sub-auto=no",
        "--sub=no",
        "--mute=yes",
        "--osd-level=0",
        "--no-cache",
        "--idle=yes",
        "--keep-open=no",
        "--really-quiet=no",
        "--msg-color=no",
    ]);
    if let Some(path) = &witness {
        command.env("LINEUP_BENCH_V4L2_WITNESS", path);
        command.arg("--msg-level=all=warn,measure=info,vo=debug,cplayer=info,vd=info");
    } else {
        command.env_remove("LINEUP_BENCH_V4L2_WITNESS");
        command.arg("--msg-level=all=warn,measure=info,vo=debug,cplayer=info");
    }
    option(
        &mut command,
        "--script=",
        work.join("measure.lua").as_os_str(),
    );
    let optimized = sample.is_some() && crate::player::optimize_drm(device);
    let yu12 = optimized && device["drm_yu12"] == true;
    let require_full_size = optimized && sample.is_some_and(|s| s.height >= H264_1080P30.height);
    let queued = sample.is_some_and(|s| {
        s.codec == "h264"
            && v4l2_frame_queue(device, hwdec, s.width.into(), s.height.into(), s.fps.into())
    });
    let mut seconds = SAMPLE_SECONDS;
    if queued {
        // A prefilled queue can mask a slow decoder for an entire short clip.
        // Keep one decoder and clock running across all four closed-GOP copies.
        seconds *= SUSTAINED_COPIES as u64;
        input = work.join("sustained.ffconcat");
        let entry = format!("file sample.mp4\nduration {SAMPLE_SECONDS}\n");
        tokio::fs::write(
            &input,
            format!("ffconcat version 1.0\n{}", entry.repeat(SUSTAINED_COPIES)),
        )
        .await?;
        command
            .args([
                "--demuxer-lavf-format=concat",
                "--vd-queue-enable",
                "--pause=yes",
            ])
            .arg(format!("--vd-queue-max-samples={V4L2_QUEUE_FRAMES}"))
            .arg(format!("--vd-queue-max-bytes={V4L2_QUEUE_BYTES}"))
            .env(
                "LINEUP_BENCH_PREROLL",
                AUDIO_PREROLL.as_secs_f64().to_string(),
            );
    } else {
        command.env_remove("LINEUP_BENCH_PREROLL");
    }
    if sample.is_some() {
        command.arg("--fullscreen").arg(format!("--hwdec={hwdec}"));
        match device["output"].as_str() {
            Some("drm") => {
                crate::player::configure_drm(
                    &mut command,
                    device["drm_device"].as_str(),
                    device["drm_connector"].as_str(),
                    optimized,
                    device["drm_mode"].as_str(),
                    yu12,
                );
            }
            Some("wayland") => {
                command.args(["--vo=gpu,wlshm", "--gpu-context=wayland"]);
            }
            Some("x11") => {
                command.args(["--vo=gpu,x11", "--gpu-context=x11egl"]);
            }
            _ => bail!("No usable display backend"),
        };
        command.env(
            "LINEUP_BENCH_KIND",
            if require_full_size {
                "video-full-size"
            } else {
                "video"
            },
        );
    } else {
        // mpv can stop reporting position while the AO drains its buffered
        // tail. Leave room to observe two seconds before the end event.
        command
            .env("LINEUP_BENCH_KIND", "audio")
            .args(["--vid=no", "--vo=null", "--end=3"]);
    }
    if env::var_os("LINEUP_NULL_AUDIO").is_some_and(|v| v == "1") {
        command.arg("--ao=null");
    } else if let Some(id) = outputs.audio {
        command.arg(format!("--audio-device={id}"));
    } else if device["output"] == "drm"
        || (device["output"] == "headless"
            && ["WAYLAND_DISPLAY", "DISPLAY"]
                .into_iter()
                .all(|name| env::var_os(name).is_none_or(|value| value.is_empty())))
    {
        command.arg("--ao=alsa");
    }
    command.arg("--").arg(input);
    let label = sample.map_or_else(|| "Audio · AAC-LC".into(), Sample::label);
    let attempt = decoder::Attempt {
        stateful,
        sample,
        cores,
        refresh: device["display_refresh"].as_f64(),
        require_full_size,
        queued_seconds: queued.then_some(seconds),
        yu12,
        label: &label,
    };
    let mut retry = None;
    loop {
        if let Some(path) = &witness {
            tokio::fs::write(path, b"").await?;
        }
        let output = process::execute(&mut command, Duration::from_secs(seconds + 6)).await?;
        let witnessed = if let Some(path) = &witness {
            tokio::fs::read(path).await?
        } else {
            Vec::new()
        };
        let (mut row, issue) = attempt.finish(output.as_ref(), &witnessed, paths);
        if retry.is_none() && issue.is_some_and(decoder::Issue::transient) {
            retry = issue;
            // execute has reaped mpv, including after a timeout. Give the
            // kernel decoder a moment to settle before starting it again.
            tokio::time::sleep(Duration::from_millis(250)).await;
        } else {
            if let Some(issue) = retry {
                row["retry_issue"] = json!(issue.code());
                row["retry_detail"] = json!(issue.detail);
            }
            return Ok(row);
        }
    }
}

fn rank(trial: &ResultRow) -> (u32, u32, bool, bool) {
    (
        trial.sample.height,
        trial.sample.fps,
        trial.row["hardware"] == true,
        trial.sample.codec == "h264",
    )
}

fn verdict(device: &mut Value, mut codecs: Vec<Codec>, audio: Value, trials: &[ResultRow]) {
    let mut rows = vec![audio];
    rows.extend(trials.iter().map(|t| {
        // Trials that time out before mpv can report still have a known input fixture.
        let mut row = t.row.clone();
        row["name"] = json!(t.sample.codec);
        row["profile"] = json!(t.sample.profile);
        row["bit_depth"] = json!(8);
        row["height"] = json!(t.sample.height);
        row["fps"] = json!(t.sample.fps);
        row
    }));
    let best = trials
        .iter()
        .filter(|t| t.row["status"] == "passed")
        .max_by_key(|t| rank(t));
    let audio_passed = rows[0]["status"] == "passed" || best.is_some();
    device["tested"] = json!(audio_passed);
    device["recommended"] = json!(if best.is_some() { "video" } else { "audio" });
    device["max_height"] = json!(best.map_or(0, |t| t.sample.height));
    device["fps"] = json!(best.map_or(0, |t| t.sample.fps));
    let audio_path = best.map_or(&rows[0], |t| &t.row);
    device["audio_active"] = audio_path["audio"].clone();
    device["audio_device"] = audio_path["audio_device"].clone();
    // Rendering and decoding are separate: an active GPU can be verified
    // even when software decoding drops frames or cannot keep up.
    let rendering = best.or_else(|| {
        trials
            .iter()
            .filter(|t| !t.row["vo"].is_null())
            .max_by_key(|t| {
                matches!(
                    t.row["render_path"].as_str(),
                    Some("GPU" | "software" | "mixed")
                )
            })
    });
    if let Some(rendering) = rendering {
        for field in ["renderer", "render_path", "gpu_context"] {
            device[field] = rendering.row[field].clone();
        }
    }
    let mut reason = if let Some(best) = best {
        device["recommended_codec"] = json!(best.sample.codec);
        let mut why = format!(
            "{} passed the muted local playback test ({})",
            best.sample.label(),
            best.row["hwdec"].as_str().unwrap_or("software decoding")
        );
        if let Some(next) = trials
            .iter()
            .filter(|t| t.sample.codec == best.sample.codec && rank(t) > rank(best))
            .min_by_key(|t| rank(t))
        {
            why.push_str(&format!(
                "; {}: {}",
                next.sample.label(),
                next.row["reason"].as_str().unwrap_or("not verified")
            ));
        }
        why
    } else if !audio_passed {
        format!(
            "Audio not verified: {}",
            rows[0]["reason"]
                .as_str()
                .unwrap_or("no real output tested")
        )
    } else if let Some(t) = trials.iter().min_by_key(|t| rank(t)) {
        format!(
            "Audio passed; {} did not pass: {}",
            t.sample.label(),
            t.row["reason"].as_str().unwrap_or("video not verified")
        )
    } else if device["display"] == true {
        "Audio passed; no packaged video tier fits this display mode".into()
    } else {
        "Audio passed; no usable display output detected".into()
    };
    if best.is_none() && device["display"] == true && !trials.is_empty() {
        reason.push_str(". Retest after checking the display and audio outputs");
    }
    for codec in &mut codecs {
        let relevant = || trials.iter().filter(|t| t.sample.codec == codec.name);
        if let Some(t) = relevant()
            .filter(|t| t.row["status"] == "passed")
            .max_by_key(|t| rank(t))
        {
            codec.hardware = t.row["hardware"] == true;
            codec.status = "verified".into();
            codec.detail = t.row["hwdec"]
                .as_str()
                .unwrap_or("Software decoding")
                .into();
        } else if let Some(t) = relevant().min_by_key(|t| rank(t)) {
            codec.status = "failed".into();
            codec.detail = t.row["reason"]
                .as_str()
                .unwrap_or("Playback not verified")
                .into();
        }
    }
    let mut codec_rows = json!(codecs);
    for codec in codec_rows.as_array_mut().expect("codec list") {
        if let Some(t) = trials
            .iter()
            .filter(|t| codec["name"] == t.sample.codec && t.row["status"] == "passed")
            .max_by_key(|t| rank(t))
        {
            codec["profile"] = json!(t.sample.profile);
            codec["bit_depth"] = json!(8);
            codec["height"] = json!(t.sample.height);
            codec["fps"] = json!(t.sample.fps);
        }
    }
    device["codecs"] = codec_rows;
    device["tests"] = json!(rows);
    device["reason"] = json!(reason);
}

pub(super) async fn run(request: Value) -> Result<Value> {
    let quick = request["quick"] == true;
    let _run = RUNNING
        .try_lock()
        .context("A playback benchmark is already running")?;
    // Never use a stale connector or permission snapshot to pick an output path.
    let (mut device, key, player) = snapshot();
    let player = player.context("mpv is not installed or is not executable")?;
    let workspace = tempfile::Builder::new().prefix("lineup-bench-").tempdir()?;
    tokio::fs::write(
        workspace.path().join("measure.lua"),
        include_bytes!("measure.lua"),
    )
    .await?;
    let codecs: Vec<Codec> = serde_json::from_value(device["codecs"].take())?;
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let mut libraries = BTreeSet::new();
    let mut outputs = Outputs {
        device: &device,
        audio: device["auto_audio_device"].as_str(),
    };
    let audio = loop {
        let row = trial(
            &player,
            workspace.path(),
            &outputs,
            None,
            AUTO_SAFE,
            cores,
            &mut libraries,
        )
        .await?;
        // A connected HDMI sink can be busy. Test the system default once
        // instead, then use that same route for all remaining video trials.
        if outputs.audio.is_some() && row["audio"].is_null() {
            outputs.audio = None;
            continue;
        }
        break row;
    };
    // Include VA-API advertisements when selecting the startup tier, without
    // loading vendor libraries on the fast synchronous probe.
    let (codecs, vaapi) = tokio::task::spawn_blocking(move || va::query(codecs)).await?;
    let mut results = Vec::new();
    if device["display"] == true {
        let height = device["display_height"].as_u64().unwrap_or_default();
        let mut refresh = device["display_refresh"].as_f64();
        let mut h264_hwdec = super::hwdec_candidates(&device);
        let mut software_after_init = false;
        let mut candidates = video_candidates(quick, cores, &codecs).iter().copied();
        while let Some(sample) = candidates.find(|s| s.fits(height, refresh)) {
            let hwdec = if sample.codec == "h264" {
                h264_hwdec
            } else {
                AUTO_SAFE
            };
            let mut row = trial(
                &player,
                workspace.path(),
                &outputs,
                Some(sample),
                hwdec,
                cores,
                &mut libraries,
            )
            .await?;
            if !row["vo"].is_null() {
                refresh = row["display_refresh"].as_f64().or(refresh);
            }
            if sample.codec == "h264" && software_after_init && row["hardware"] != true {
                row["software_after_init"] = json!(true);
            }
            if row["v4l2_unavailable"] == true {
                // Bound retries across the run. A subsequent software timing
                // failure says nothing about the unavailable hardware path.
                software_after_init = row["decoder_issue"] != "unavailable";
                h264_hwdec = AUTO_SAFE;
            }
            let result = ResultRow { sample, row };
            if quick && result.row["status"] == "passed" {
                candidates = quick_upgrade(&result, height).iter().copied();
            }
            results.push(result);
            if quick && results.len() == 2 {
                break;
            }
        }
    }
    let (_, current_key, _) = snapshot();
    ensure!(
        key == current_key,
        "Outputs or player changed during testing; run the test again"
    );
    device["vaapi"] = vaapi;
    verdict(&mut device, codecs, audio, &results);
    if let Err(err) = record(&mut device, key, libraries, quick) {
        device["benchmark_cache_error"] = json!(err.to_string());
    }
    Ok(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measurement() -> Measurement {
        serde_json::from_value(json!({"end":"eof","max_stall":0.03,"av_samples":45,"av_p95":0.03,
            "first":{"wall":1.0,"position":0.7,"cpu":0.1,"busy":10000,"total":20000,"frame-drop-count":3,"decoder-frame-drop-count":1},
            "last":{"wall":6.2,"position":5.9,"cpu":2.0,"busy":11800,"total":22400,"frame-drop-count":3,"decoder-frame-drop-count":1,
                "current-ao":"alsa","current-vo":"gpu","codec":"h264","width":1280,"height":720,"container-fps":30.0,"display-fps":59.94}})).unwrap()
    }

    #[test]
    fn video_rejects_post_startup_drops_without_counting_initial_drops() {
        let mut m = measurement();
        let (reason, row) = evaluate(&m, Some(VIDEO[0]), 2, None);
        assert_eq!(reason, None);
        assert_eq!(row["startup_dropped"], 4);
        assert_eq!(row["dropped"], 0);

        m.last.dropped = Some(4);
        let (reason, row) = evaluate(&m, Some(VIDEO[0]), 2, None);
        assert_eq!(reason.as_deref(), Some("Dropped frames after startup: 1"));
        assert_eq!(row["dropped"], 1);
        assert_eq!(row["total_dropped"], 5);
        m.last.dropped = None;
        assert_eq!(
            evaluate(&m, Some(VIDEO[0]), 2, None).0.unwrap(),
            "Frame drops not reported"
        );
    }

    #[test]
    fn source_dimensions_do_not_prove_full_size_presentation() {
        let mut m = measurement();
        let sample = H264_1080P30;
        m.last.width = Some(sample.width);
        m.last.height = Some(sample.height);
        assert!(!m.has_full_size_video(sample));

        let full = Some([sample.width, sample.height]);
        m.first.presentation_size = Some(PresentationSize {
            filtered: full,
            drawn: full,
        });
        let smaller = Some([1280, 720]);
        m.last.presentation_size = Some(PresentationSize {
            filtered: full,
            drawn: smaller,
        });
        assert!(!m.has_full_size_video(sample));
        m.last.presentation_size = Some(PresentationSize {
            filtered: smaller,
            drawn: full,
        });
        assert!(!m.has_full_size_video(sample));
        m.last.presentation_size = Some(PresentationSize {
            filtered: full,
            drawn: full,
        });
        assert!(m.has_full_size_video(sample));
    }

    #[test]
    fn video_rejects_bad_sync_stalls_insufficient_headroom_and_null_audio() {
        let mut m = measurement();
        m.av_p95 = Some(0.081);
        assert!(
            evaluate(&m, Some(VIDEO[0]), 2, None)
                .0
                .unwrap()
                .contains("A/V sync")
        );
        m.max_stall = Some(0.26);
        assert!(
            evaluate(&m, Some(VIDEO[0]), 2, None)
                .0
                .unwrap()
                .contains("real-time")
        );
        m.max_stall = Some(0.1);
        m.last.cpu = 10.0;
        assert!(
            evaluate(&m, Some(VIDEO[0]), 2, None)
                .0
                .unwrap()
                .contains("headroom")
        );
        m.last.ao = Some("null".into());
        assert!(
            evaluate(&m, Some(VIDEO[0]), 2, None)
                .0
                .unwrap()
                .contains("No real audio")
        );
    }

    #[test]
    fn low_core_benchmark_can_verify_360p30_software_decoding_after_480p_fails() {
        let codecs = vec![Codec::new("h264")];
        let &[first, fallback] = video_candidates(true, 4, &codecs) else {
            panic!("expected two conservative candidates on a low-core system");
        };
        assert_eq!(first.height, 480);
        let mut m = measurement();
        m.last.width = Some(854);
        m.last.height = Some(480);
        m.last.hwdec = Some("no".into());
        m.last.dropped = Some(4);
        let (reason, mut sd) = evaluate(&m, Some(first), 4, Some(59.94));
        assert_eq!(reason.as_deref(), Some("Dropped frames after startup: 1"));
        sd["status"] = json!("failed");
        sd["reason"] = json!(reason);

        m.last.width = Some(640);
        m.last.height = Some(360);
        m.last.dropped = m.first.dropped;
        let (reason, mut row) = evaluate(&m, Some(fallback), 4, Some(59.94));
        assert_eq!(reason, None);
        row["status"] = json!("passed");
        let mut device = json!({"display":true});
        verdict(
            &mut device,
            codecs,
            json!({"status":"passed"}),
            &[
                ResultRow {
                    sample: first,
                    row: sd,
                },
                ResultRow {
                    sample: fallback,
                    row,
                },
            ],
        );
        assert_eq!(device["recommended"], "video");
        assert_eq!(device["max_height"], 360);
        assert_eq!(device["fps"], 30);
        assert_eq!(device["codecs"][0]["hardware"], false);
    }

    #[test]
    fn failed_v4l2_upgrade_keeps_verified_720p30() {
        let mut lower = ResultRow {
            sample: H264_720P30,
            row: json!({"status":"passed","hardware":false,"vo":"drm","render_path":"mixed"}),
        };
        assert!(quick_upgrade(&lower, 1080).is_empty());
        lower.row["hwdec"] = json!(V4L2_COPY);
        lower.row["hardware"] = json!(true);
        assert!(quick_upgrade(&lower, 720).is_empty());
        let &[higher] = quick_upgrade(&lower, 1080) else {
            panic!("expected a 1080p30 trial after a stateful V4L2 pass");
        };
        assert_eq!((higher.height, higher.fps), (1080, 30));

        let mut device = json!({"display":true});
        verdict(
            &mut device,
            vec![Codec::new("h264")],
            json!({"status":"passed"}),
            &[
                lower,
                ResultRow {
                    sample: higher,
                    row: json!({"status":"failed","hardware":true,"reason":"Dropped frames"}),
                },
            ],
        );
        let codec = &device["codecs"][0];
        assert_eq!(codec["name"], "h264");
        assert_eq!(codec["status"], "verified");
        assert_eq!(codec["hardware"], true);
        assert_eq!(codec["height"], 720);
        assert_eq!(codec["fps"], 30);
        assert_eq!(device["max_height"], 720);
    }

    #[test]
    fn resolution_refresh_and_codec_are_not_inferred_from_another_tier() {
        assert!(!VIDEO[5].fits(720, Some(60.0)));
        for sample in [VIDEO[4], VIDEO[5]] {
            assert!(!sample.fits(1080, Some(50.0)));
            assert!(sample.fits(1080, Some(59.94)));
        }
        let videos = [
            ResultRow {
                sample: H264_1080P30,
                row: json!({"status":"passed","hardware":false}),
            },
            ResultRow {
                sample: VIDEO[4],
                row: json!({"status":"passed","hardware":false}),
            },
            ResultRow {
                sample: VIDEO[5],
                row: json!({"status":"failed","reason":"Dropped frames"}),
            },
        ];
        let mut device = json!({"display":true});
        verdict(
            &mut device,
            vec![Codec::new("h264"), Codec::new("vp9")],
            json!({"status":"passed"}),
            &videos,
        );
        assert_eq!(device["max_height"], 1080);
        assert_eq!(device["fps"], 30);
        assert_eq!(device["tests"][2]["height"], 720);
        assert_eq!(device["tests"][2]["fps"], 60);
        assert_eq!(device["tests"][2]["status"], "passed");
        assert_eq!(device["codecs"][1]["status"], "untested");
        assert!(
            device["reason"]
                .as_str()
                .unwrap()
                .contains("Dropped frames")
        );
    }

    #[test]
    fn reports_observed_gpu_when_software_decoding_fails() {
        let mut m = measurement();
        m.last.dropped = Some(5);
        let (reason, mut row) = evaluate(&m, Some(H264_720P30), 4, Some(50.0));
        assert_eq!(reason.as_deref(), Some("Dropped frames after startup: 2"));
        let (name, render_path) = renderer(m.last.vo.as_deref(), Some("VC4 V3D 2.1"), false);
        row["status"] = json!("failed");
        row["reason"] = json!(reason);
        row["renderer"] = json!(name);
        row["render_path"] = json!(render_path);
        let mut device = json!({"display":true});
        verdict(
            &mut device,
            vec![Codec::new("h264")],
            json!({"status":"passed","audio":"alsa"}),
            &[ResultRow {
                sample: H264_720P30,
                row,
            }],
        );
        assert_eq!(device["recommended"], "audio");
        assert_eq!(device["renderer"], "VC4 V3D 2.1");
        assert_eq!(device["render_path"], "GPU");
        assert_eq!(device["tests"][1]["hardware"], false);
    }

    fn cache_record(path: &Path, lib: &Path, device: &mut Value, quick: bool) {
        record_at(
            device,
            "session-A".into(),
            BTreeSet::from([lib.into()]),
            quick,
            Some(path),
        )
        .unwrap();
    }

    fn cached_video(fps: u64) -> Value {
        json!({
            "tested": true, "recommended": "video", "max_height": 1080, "fps": fps,
            "recommended_codec": "h264", "reason": "Verified V4L2 playback",
            "tests": [
                {"label": "Audio", "status": "passed", "audio": "alsa"},
                {"name": "h264", "status": "passed", "width": 1920, "height": 1080, "fps": fps,
                 "hardware": true, "hwdec": V4L2_COPY, "audio": "alsa", "vo": "drm"}
            ]
        })
    }

    fn fallback_video() -> Value {
        json!({
            "tested": true, "recommended": "video", "max_height": 1080, "fps": 30,
            "recommended_codec": "h264", "reason": "Verified software playback",
            "tests": [
                {"label": "Audio", "status": "passed", "audio": "alsa"},
                {"name": "h264", "status": "failed", "width": 1280, "height": 720, "fps": 30,
                 "audio": "alsa", "vo": "drm", "failure_kind": "decoder_init",
                 "decoder_issue": "fallback", "decoder_detail": "Decoder did not activate",
                 "retry_issue": "startup", "dropped": 7, "avsync_p95_ms": 84.2,
                 "presentation_size": {"last": {"drawn": [1280, 720]}}},
                {"name": "h264", "status": "passed", "width": 1920, "height": 1080, "fps": 30,
                 "hardware": false, "audio": "alsa", "vo": "drm", "software_after_init": true},
                {"name": "h264", "status": "failed", "width": 1920, "height": 1080, "fps": 60,
                 "failure_kind": "incomplete", "software_after_init": true}
            ]
        })
    }

    #[test]
    fn cache_invalidation_checks_output_key_and_loaded_library_builds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-tests.json");
        let lib = dir.path().join("libavcodec.so.62");
        fs::write(&lib, "old build").unwrap();
        fs::write(
            &path,
            json!({
                "key": "session-A",
                "libraries": BTreeMap::from([(lib.clone(), stamp(&lib).unwrap())]),
                "evidence": cached_video(60),
            })
            .to_string(),
        )
        .unwrap();
        let mut cache = Cache::load(&path, "session-A").expect("valid v9 cache");
        let mut restored = json!({});
        cache.apply_evidence(&mut restored);
        assert_eq!(restored["tests"][1]["hwdec"], V4L2_COPY);
        assert!(Cache::load(&path, "session-B").is_none());
        fs::write(&lib, "a different build").unwrap();
        assert!(Cache::load(&path, "session-A").is_none());
    }

    #[test]
    fn transient_decoder_failure_keeps_verified_v4l2_and_records_raw_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-tests.json");
        let hwlib = dir.path().join("libavcodec.so");
        let swlib = dir.path().join("libsoftware.so");
        fs::write(&hwlib, "hardware build").unwrap();
        fs::write(&swlib, "software build").unwrap();
        cache_record(&path, &hwlib, &mut cached_video(60), false);

        let mut device = fallback_video();
        cache_record(&path, &swlib, &mut device, true);
        assert_eq!(device["benchmark_retained"], true);
        assert_eq!(device["fps"], 60);
        assert_eq!(device["tests"][1]["hwdec"], V4L2_COPY);
        let latest = &device["benchmark_history"][0];
        assert_eq!(latest["fps"], 30);
        assert_eq!(latest["quick"], true);
        assert_eq!(latest["retained"], true);
        assert_eq!(latest["tests"][1]["decoder_issue"], "fallback");
        assert_eq!(latest["tests"][1]["retry_issue"], "startup");
        assert_eq!(latest["tests"][1]["dropped"], 7);
        assert_eq!(latest["tests"][1]["avsync_p95_ms"], 84.2);
        assert!(latest["tests"][1].get("presentation_size").is_none());

        let cache = Cache::load(&path, "session-A").unwrap();
        assert!(cache.retained);
        assert_eq!(cache.history[1]["fps"], 60);
        assert_eq!(
            cache.libraries,
            BTreeMap::from([(hwlib.clone(), stamp(&hwlib).unwrap())])
        );
        fs::remove_file(hwlib).unwrap();
        assert!(Cache::load(&path, "session-A").is_none());
        let mut device = fallback_video();
        cache_record(&path, &swlib, &mut device, true);
        assert_eq!(device["benchmark_retained"], false);
        assert_eq!(device["fps"], 30);
        assert!(device["benchmark_history"].get(1).is_none());
    }

    #[test]
    fn decoder_history_does_not_override_real_failures_or_new_verified_tiers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-tests.json");
        let lib = dir.path().join("libavcodec.so");
        fs::write(&lib, "build").unwrap();

        for (kind, issue, hardware) in [
            ("decoder_init", "unavailable", false),
            ("performance", "", true),
            ("output", "", false),
        ] {
            cache_record(&path, &lib, &mut cached_video(60), false);
            let mut device = fallback_video();
            let row = &mut device["tests"][1];
            row["failure_kind"] = json!(kind);
            row["decoder_issue"] = json!(issue);
            row["hardware"] = json!(hardware);
            if hardware {
                row["hwdec"] = json!(V4L2_COPY);
            }
            cache_record(&path, &lib, &mut device, true);
            assert_eq!(device["benchmark_retained"], false, "{kind}: {issue}");
            assert_eq!(device["fps"], 30);
            assert_eq!(Cache::load(&path, "session-A").unwrap().evidence["fps"], 30);
        }

        cache_record(&path, &lib, &mut cached_video(30), false);
        let mut better = fallback_video();
        better["tests"][2] = cached_video(60)["tests"][1].clone();
        better["fps"] = json!(60);
        cache_record(&path, &lib, &mut better, true);
        assert_eq!(better["benchmark_retained"], false);
        assert_eq!(better["tests"][2]["hwdec"], V4L2_COPY);
    }

    #[test]
    fn decoder_timeout_before_first_frame_is_not_a_display_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-tests.json");
        let lib = dir.path().join("libavcodec.so");
        fs::write(&lib, "build").unwrap();
        cache_record(&path, &lib, &mut cached_video(60), false);
        let mut device = json!({
            "tested": true, "recommended": "audio", "max_height": 0, "fps": 0,
            "tests": [
                {"label": "Audio", "status": "passed", "audio": "alsa"},
                {"name": "h264", "height": 720, "fps": 30, "status": "failed",
                 "failure_kind": "decoder_init", "decoder_issue": "timeout"}
            ]
        });
        let mut timeout = device.clone();
        cache_record(&path, &lib, &mut timeout, true);
        assert_eq!(timeout["benchmark_retained"], true);
        assert_eq!(timeout["fps"], 60);
        assert_eq!(timeout["benchmark_history"][0]["recommended"], "audio");
        assert_eq!(
            timeout["benchmark_history"][0]["tests"][1]["decoder_issue"],
            "timeout"
        );

        device["tests"][1]["failure_kind"] = json!("output");
        device["tests"][1]["decoder_issue"] = Value::Null;
        cache_record(&path, &lib, &mut device, true);
        let mut cache = Cache::load(&path, "session-A").unwrap();
        let mut restored = json!({"tested": false});
        cache.apply_evidence(&mut restored);
        assert_eq!(restored["tested"], false);
        assert_eq!(cache.history[0]["recommended"], "audio");
        assert_eq!(cache.history[0]["retained"], false);
        assert_eq!(cache.history[1]["retained"], true);
        assert_eq!(cache.history[2]["recommended"], "video");
        assert!(Cache::load(&path, "session-B").is_none());
    }

    #[test]
    fn cache_history_keeps_only_the_six_most_recent_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-tests.json");
        let lib = dir.path().join("libavcodec.so");
        fs::write(&lib, "build").unwrap();
        for dropped in 0..8 {
            let mut device = cached_video(60);
            device["tests"][1]["dropped"] = json!(dropped);
            cache_record(&path, &lib, &mut device, dropped % 2 == 0);
        }
        let cache = Cache::load(&path, "session-A").unwrap();
        let drops: Vec<_> = cache
            .history
            .iter()
            .map(|run| run["tests"][1]["dropped"].as_u64().unwrap())
            .collect();
        assert_eq!(drops, [7, 6, 5, 4, 3, 2]);
    }

    #[test]
    fn oversized_cache_drops_old_diagnostics_before_newer_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware-tests.json");
        let lib = dir.path().join("libavcodec.so");
        fs::write(&lib, "build").unwrap();
        let mut evidence = BTreeMap::from([("recommended".into(), json!("video"))]);
        evidence.insert(
            "reason".into(),
            Value::String("x".repeat(CACHE_BYTES as usize - 1024)),
        );
        let mut cache = Cache {
            key: "session-A".into(),
            libraries: BTreeMap::from([(lib.clone(), stamp(&lib).unwrap())]),
            evidence,
            history: vec![
                json!({"timestamp": 2, "recommended": "video"}),
                json!({"timestamp": 1, "tests": vec![json!({"reason": "x".repeat(200)}); 9]}),
            ],
            retained: false,
        };
        save(&path, &mut cache).unwrap();
        let restored = Cache::load(&path, "session-A").unwrap();
        assert_eq!(restored.evidence["recommended"], "video");
        assert_eq!(
            restored.history,
            [json!({"timestamp": 2, "recommended": "video"})]
        );
    }

    #[test]
    fn a_gpu_output_does_not_prove_gpu_rendering() {
        assert_eq!(
            renderer(Some("gpu"), Some("llvmpipe (LLVM 20.0)"), false).1,
            "software"
        );
        assert_eq!(renderer(Some("gpu"), None, false).1, "unknown");
        assert_eq!(renderer(Some("gpu"), Some("V3D 2.1"), true).1, "GPU");
        assert_eq!(
            renderer(Some("drm"), Some("V3D 2.1"), false),
            ("DRM display plane (software rendering)", "mixed")
        );
        assert_eq!(
            renderer(Some("drm"), None, true),
            ("DRM YUV plane · adaptive OSD", "mixed")
        );
    }
}

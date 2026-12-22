use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{process::Command, sync::Mutex, time::timeout};

use crate::player::{AUDIO_PREROLL, V4L2_QUEUE_BYTES, V4L2_QUEUE_FRAMES, v4l2_frame_queue};

use super::{AUTO_SAFE, Codec, V4L2_COPY, V4L2_H264_CANDIDATES, snapshot, stateful_h264_nodes, va};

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

#[derive(Serialize, Deserialize)]
struct Cache {
    key: String,
    libraries: BTreeMap<PathBuf, Stamp>,
    evidence: BTreeMap<String, Value>,
}

impl Cache {
    fn matching(&self, key: &str) -> bool {
        self.key == key
            && !self.libraries.is_empty()
            && self
                .libraries
                .iter()
                .all(|(path, old)| stamp(path).as_ref() == Some(old))
    }
}

pub(super) fn restore(device: &mut Value, key: &str) {
    let Some(file) = cache_path().and_then(|p| fs::File::open(p).ok()) else {
        return;
    };
    let Ok(mut cache) = serde_json::from_reader::<_, Cache>(file.take(512 * 1024)) else {
        return;
    };
    if !cache.matching(key) {
        return;
    }
    for &field in CACHE_FIELDS {
        if let Some(value) = cache.evidence.remove(field) {
            device[field] = value;
        }
    }
}

fn save(device: &Value, key: String, paths: BTreeSet<PathBuf>) -> Result<()> {
    let Some(path) = cache_path() else {
        return Ok(());
    };
    let Some(libraries) = paths
        .into_iter()
        .map(|path| stamp(&path).map(|s| (path, s)))
        .collect::<Option<_>>()
    else {
        return Ok(());
    };
    let cache = Cache {
        key,
        libraries,
        evidence: CACHE_FIELDS
            .iter()
            .filter_map(|&f| Some((f.into(), device.get(f)?.clone())))
            .collect(),
    };
    let dir = path.parent().context("missing benchmark cache directory")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, &cache)?;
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
    let mut reason = None;
    if m.end_reason != "eof" {
        reason = Some(format!("mpv ended with {}", m.end_reason));
    } else if ao.is_none() {
        reason = Some("No real audio output opened".into());
    } else if wall < if sample.is_some() { 3.8 } else { 1.4 }
        || b.position < if sample.is_some() { 5.7 } else { 2.0 }
        || !speed.is_some_and(|s| (0.975..=1.025).contains(&s))
        || !m.max_stall.is_some_and(|s| s <= 0.22)
    {
        reason = Some("Sample did not sustain real-time playback".into());
    } else if !cpu.is_some_and(|s| (0.0..0.75).contains(&s))
        || !busy.is_some_and(|s| (0.0..0.90).contains(&s))
    {
        reason = Some("Insufficient measured CPU headroom".into());
    } else if let Some(s) = sample {
        if b.codec.as_deref() != Some(s.codec)
            || b.width != Some(s.width)
            || b.height != Some(s.height)
            || !b
                .fps
                .is_some_and(|fps| (fps - f64::from(s.fps)).abs() < 0.1)
            || vo.is_none()
        {
            reason = Some("Could not observe the expected video format and active output".into());
        } else if !s.fits(0, b.refresh.or(refresh))
            || (s.fps > 30 && b.refresh.or(refresh).is_none())
        {
            reason = Some("Display refresh does not verify this frame rate".into());
        } else if !drops.is_some_and(|n| n as f64 / (played * f64::from(s.fps)) < 0.005) {
            reason = Some(drops.map_or("Frame drops not reported".into(), |n| {
                format!("Dropped frames after startup: {n}")
            }));
        } else if !m.av_p95.is_some_and(|p95| p95 < 0.080) || m.av_samples.unwrap_or(0) < 20 {
            reason = Some("A/V sync did not meet the 80 ms limit or could not be measured".into());
        }
    }
    (
        reason,
        json!({
            "audio":ao,"audio_device":b.audio_device,"vo":vo,"gpu_context":b.context,
            "hardware":hwdec.is_some(),"hwdec":hwdec,"decoder":b.decoder,"hwdec_interop":b.interop,
            "copy_back":hwdec.filter(|s| s.ends_with("-copy")).map(|_| true),"dropped":drops,
            "startup_dropped":absolute_drops(a),"total_dropped":absolute_drops(b),
            "avsync_p95_ms":m.av_p95.map(|v| v * 1000.0),"realtime_ratio":speed,"cpu_share":cpu,
            "system_busy_share":busy,"wall_seconds":wall,"display_refresh":b.refresh.or(refresh),
        }),
    )
}

fn option(command: &mut Command, key: &str, value: &std::ffi::OsStr) {
    let mut arg = std::ffi::OsString::from(key);
    arg.push(value);
    command.arg(arg);
}

fn evidence_log(log: &str) -> Option<String> {
    log.lines().rev().map(str::trim).find_map(|line| {
        let (_, msg) = line.split_once("] ")?;
        // The measurement JSON includes a "busy" counter, not a device error.
        if msg.contains("LINEUP_MEASURE ") {
            return None;
        }
        let lowercase = msg.to_ascii_lowercase();
        (lowercase.contains("failed")
            || lowercase.contains("permission denied")
            || lowercase.contains("busy")
            || lowercase.contains("no video")
            || lowercase.contains("playback open error")
            || lowercase.contains("not found"))
        .then(|| msg.chars().take(200).collect())
    })
}

async fn trial(
    exe: &Path,
    work: &Path,
    device: &Value,
    sample: Option<Sample>,
    hwdec: &str,
    cores: usize,
    paths: &mut BTreeSet<PathBuf>,
) -> Result<Value> {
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
        "--msg-level=all=warn,measure=info,vo=debug,cplayer=info",
        "--msg-color=no",
    ]);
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
    let output = match timeout(Duration::from_secs(seconds + 6), command.output()).await {
        Ok(result) => result.context("could not execute mpv")?,
        Err(_) => {
            return Ok(if hwdec == V4L2_H264_CANDIDATES {
                json!({"label":label,"status":"failed",
                    "reason":"V4L2 playback attempt timed out","v4l2_unavailable":true})
            } else {
                json!({"label":label,"status":"failed","reason":"mpv timed out"})
            });
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stdout.lines().chain(stderr.lines());
    let gl = lines.clone().find_map(|line| {
        line.split_once("GL_RENDERER='")
            .and_then(|(_, s)| s.split_once('\''))
            .map(|(name, _)| name)
    });
    let result: Option<Measurement> = lines
        .filter_map(|line| line.split_once("LINEUP_MEASURE "))
        .find_map(|(_, data)| serde_json::from_str(data).ok());
    let output_error = || evidence_log(&stderr).or_else(|| evidence_log(&stdout));
    let Some(result) = result else {
        return Ok(json!({
            "label": label, "status": "failed",
            "reason": output_error()
                .unwrap_or_else(|| format!("mpv did not report playback data ({})", output.status)),
        }));
    };
    let (reason, mut row) = evaluate(&result, sample, cores, device["display_refresh"].as_f64());
    let reason = if row["audio"].is_null() || (sample.is_some() && row["vo"].is_null()) {
        output_error().or(reason)
    } else {
        reason
    }
    .or_else(|| {
        (require_full_size && sample.is_some_and(|s| !result.has_full_size_video(s)))
            .then(|| "Full-size video output was not observed after startup".into())
    })
    .or_else(|| {
        (queued
            && (result.last.position < seconds as f64 - 0.3
                || result.last.wall - result.first.wall < seconds as f64 - 2.2))
            .then(|| "Did not complete sustained high-frame-rate playback".into())
    })
    .or_else(|| {
        // The extra queue does not verify playback on a fallback path.
        (queued
            && [&result.first, &result.last]
                .iter()
                .any(|p| p.vo.as_deref() != Some("drm") || p.hwdec.as_deref() != Some(V4L2_COPY)))
        .then(|| "Queued playback did not use the DRM V4L2 path".into())
    })
    .or_else(|| (!output.status.success()).then(|| format!("mpv exited with {}", output.status)));
    if require_full_size {
        row["presentation_size"] = json!({
            "first": result.first.presentation_size,
            "last": result.last.presentation_size,
        });
    }
    let (name, render_path) = renderer(result.last.vo.as_deref(), gl, yu12);
    for lib in result.dependencies {
        if let Some(parent) = lib.parent() {
            paths.insert(parent.to_path_buf());
        }
        paths.insert(lib);
    }
    row["label"] = json!(label);
    row["status"] = json!(if reason.is_none() { "passed" } else { "failed" });
    row["reason"] = json!(reason);
    if let Some(s) = sample {
        if hwdec == V4L2_H264_CANDIDATES
            && string(result.first.vo.as_deref()).is_some()
            && result.first.hwdec.as_deref() != Some(V4L2_COPY)
            && result.last.hwdec.as_deref() != Some(V4L2_COPY)
        {
            // mpv presented frames, but had to use another decoder to do so.
            row["v4l2_unavailable"] = json!(true);
        }
        row["width"] = json!(s.width);
        row["renderer"] = json!(name);
        row["render_path"] = json!(render_path);
    }
    Ok(row)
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
    let audio = trial(
        &player,
        workspace.path(),
        &device,
        None,
        AUTO_SAFE,
        cores,
        &mut libraries,
    )
    .await?;
    // Include VA-API advertisements when selecting the startup tier, without
    // loading vendor libraries on the fast synchronous probe.
    let (codecs, vaapi) = tokio::task::spawn_blocking(move || va::query(codecs)).await?;
    device["vaapi"] = vaapi;
    let mut results = Vec::new();
    if device["display"] == true {
        let height = device["display_height"].as_u64().unwrap_or_default();
        let mut refresh = device["display_refresh"].as_f64();
        let mut h264_hwdec = super::hwdec_candidates(&device);
        let mut candidates = video_candidates(quick, cores, &codecs).iter().copied();
        while let Some(sample) = candidates.find(|s| s.fits(height, refresh)) {
            let hwdec = if sample.codec == "h264" {
                h264_hwdec
            } else {
                AUTO_SAFE
            };
            let row = trial(
                &player,
                workspace.path(),
                &device,
                Some(sample),
                hwdec,
                cores,
                &mut libraries,
            )
            .await?;
            if !row["vo"].is_null() {
                refresh = row["display_refresh"].as_f64().or(refresh);
            }
            if row["v4l2_unavailable"] == true {
                // Don't retry a non-starting decoder on every tier. A test
                // that decoded frames but missed timing keeps acceleration eligible.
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
    verdict(&mut device, codecs, audio, &results);
    // An output that never opened isn't a measured video limit. A timeout on
    // one tier, however, shouldn't discard evidence from other measured tiers.
    let video_measured = results.is_empty()
        || results
            .iter()
            .any(|t| !t.row["vo"].is_null() && !t.row["audio"].is_null());
    if device["tested"] == true && !libraries.is_empty() && video_measured {
        if let Err(err) = save(&device, key, libraries) {
            device["benchmark_cache_error"] = json!(err.to_string());
        }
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
    fn audio_diagnostics_ignore_measurement_counters() {
        let report = r#"[measure] LINEUP_MEASURE {"first":{"busy":123}}"#;
        assert_eq!(evidence_log(report), None);
        let log = format!("[ao/alsa] Device busy\n{report}");
        assert_eq!(evidence_log(&log).as_deref(), Some("Device busy"));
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

    #[test]
    fn cache_invalidation_checks_output_key_and_loaded_library_builds() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("libavcodec.so.62");
        fs::write(&lib, "old build").unwrap();
        let cache = Cache {
            key: "session-A".into(),
            libraries: BTreeMap::from([(lib.clone(), stamp(&lib).unwrap())]),
            evidence: BTreeMap::new(),
        };
        assert!(cache.matching("session-A"));
        assert!(!cache.matching("session-B"));
        fs::write(&lib, "a different build").unwrap();
        assert!(!cache.matching("session-A"));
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

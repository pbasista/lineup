//! Local output and decoder discovery. Only an end-to-end playback test can verify a video tier.

mod benchmark;
mod cec;
pub(crate) mod cpu;
mod decode;
pub(crate) mod linux;
mod va;
pub(crate) mod verify;

use std::{
    path::Path,
    sync::{Arc, LazyLock, atomic::AtomicBool},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use benchmark::H264_720P30;
pub(crate) use benchmark::process::released as benchmark_released;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Codec {
    name: String,
    hardware: bool,
    detail: String,
    status: String,
    advertised: Vec<String>,
}

impl Codec {
    fn advertised(codecs: &mut Vec<Self>, name: &str, detail: String) {
        let row = if let Some(i) = codecs.iter().position(|row| row.name == name) {
            &mut codecs[i]
        } else {
            codecs.push(Self::new(name));
            codecs.last_mut().unwrap()
        };
        if !row.advertised.contains(&detail) {
            row.advertised.push(detail);
        }
        row.hardware = true;
        row.status = "advertised".into();
        row.detail = row.advertised.join("; ");
    }

    fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            hardware: false,
            detail: "No hardware decoder verified; software playback untested".into(),
            status: "untested".into(),
            advertised: Vec::new(),
        }
    }
}

const V4L2_COPY: &str = "v4l2m2m-copy";
pub(crate) const V4L2_H264_CANDIDATES: &str = "h264_v4l2m2m-v4l2m2m-copy,auto-safe";
const AUTO_SAFE: &str = "auto-safe";

fn stateful_h264_nodes(nodes: &[Value]) -> impl Iterator<Item = &Value> {
    nodes.iter().filter(|node| {
        node["status"] == "accessible"
            && node["coded_inputs"].as_array().is_some_and(|inputs| {
                // FFmpeg takes Annex B H.264, not AVC1, MVC or Request API slices.
                inputs
                    .iter()
                    .any(|input| input["api"] == "stateful" && input["fourcc"] == "H264")
            })
    })
}

// For the bounded benchmark, try the codec-specific wrapper that auto-safe
// omits. mpv can still try regular hardware or software when it rejects a file.
fn hwdec_candidates(device: &Value) -> &'static str {
    if device["video_devices"]
        .as_array()
        .is_some_and(|nodes| stateful_h264_nodes(nodes).next().is_some())
    {
        V4L2_H264_CANDIDATES
    } else {
        AUTO_SAFE
    }
}

fn h264_trials(device: &Value) -> impl Iterator<Item = &Value> + Clone {
    device["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["name"] == "h264")
}

fn v4l2_pass_covers(row: &Value, width: u64, height: u64, fps: f64) -> bool {
    row["status"] == "passed"
        && row["hwdec"] == V4L2_COPY
        && row["width"].as_u64().is_some_and(|max| width <= max)
        && row["height"].as_u64().is_some_and(|max| height <= max)
        && row["fps"].as_f64().is_some_and(|max| fps <= max)
}

pub(crate) fn needs_h264_check(device: &Value) -> bool {
    !h264_degraded(device)
        && device["h264_verified"] != true
        && hwdec_candidates(device) == V4L2_H264_CANDIDATES
        && !h264_trials(device).any(|row| {
            v4l2_pass_covers(
                row,
                H264_720P30.width.into(),
                H264_720P30.height.into(),
                H264_720P30.fps.into(),
            )
        })
}

pub(crate) async fn verify_h264(device: &Value) -> bool {
    if !needs_h264_check(device) {
        return false;
    }
    let Some(player) = linux::mpv() else {
        return false;
    };
    decode::verify(&player).await
}

pub(crate) fn playback_hwdec_candidates(
    device: &Value,
    codec: Option<&str>,
    width: Option<u64>,
    height: Option<u64>,
    fps: Option<f64>,
) -> &'static str {
    let (Some(width), Some(height), Some(fps)) = (width, height, fps) else {
        return AUTO_SAFE;
    };
    if !codec.is_some_and(crate::source::h264_codec)
        || h264_degraded(device)
        || width == 0
        || height == 0
        || !fps.is_finite()
        || fps <= 0.0
        || hwdec_candidates(device) != V4L2_H264_CANDIDATES
    {
        return AUTO_SAFE;
    }
    let mut trials = h264_trials(device);
    if trials.clone().any(|row| {
        row["status"] == "failed"
            && row["height"].as_u64().is_some_and(|min| height >= min)
            // Fractional rates like 29.97 are still part of the 30 fps tier.
            && row["fps"].as_f64().is_some_and(|min| fps + 0.1 >= min)
    }) {
        return AUTO_SAFE;
    }
    // A null-output smoke check proves the decoder can return frames, not
    // real-time playback, A/V sync or any larger tier.
    if trials.any(|row| v4l2_pass_covers(row, width, height, fps))
        || (device["h264_verified"] == true
            && width <= u64::from(H264_720P30.width)
            && height <= u64::from(H264_720P30.height)
            && fps <= f64::from(H264_720P30.fps))
    {
        V4L2_H264_CANDIDATES
    } else {
        AUTO_SAFE
    }
}

// A local file may have a profile or stream features no online format would
// select. An individual local fallback does not invalidate device-wide evidence.
pub(crate) fn bcm2835_h264_candidate(device: &Value, load: &Value) -> bool {
    device["display"] == true
        && device["model"]
            .as_str()
            .is_some_and(|model| model.starts_with("Raspberry Pi "))
        && load["video"].is_string()
        && load["item"]["local"] != true
        && !crate::library::live(&load["item"])
        && load["settings"]["hwdec"] != false
        && playback_hwdec_candidates(
            device,
            load["video_codec"].as_str(),
            load["video_width"].as_u64(),
            load["video_height"].as_u64(),
            load["video_fps"].as_f64(),
        ) == V4L2_H264_CANDIDATES
        && device["video_devices"].as_array().is_some_and(|nodes| {
            stateful_h264_nodes(nodes).any(|node| node["driver"] == "bcm2835-codec")
        })
}

pub(crate) fn h264_degraded(device: &Value) -> bool {
    device["h264_v4l2_degraded"] == true
}

static MODEL: LazyLock<String> = LazyLock::new(linux::model);

fn pi3_model(model: &str) -> bool {
    model == "Raspberry Pi 3" || model.starts_with("Raspberry Pi 3 ")
}

pub(crate) fn pi3_host() -> bool {
    pi3_model(&MODEL)
}

pub(crate) fn pi3(device: &Value) -> bool {
    device["model"].as_str().is_some_and(pi3_model)
}

pub(crate) fn mark_h264_degraded(device: &mut Value) {
    device["h264_v4l2_degraded"] = json!(true);
    device["reason"] = json!(if pi3(device) {
        "H.264 hardware decoding fell back to software. Video selection is limited to 720p30 until the outputs change or the playback test is rerun."
    } else {
        "H.264 hardware decoding fell back to software. V4L2 is paused until the outputs change or the playback test is rerun."
    });
}

pub fn probe() -> Value {
    let (mut device, key, _) = snapshot();
    benchmark::restore(&mut device, &key);
    device
}

pub async fn benchmark(device: Value) -> Result<Value> {
    benchmark::run(device).await
}

pub fn listen(tx: mpsc::Sender<String>, resume_requested: Arc<AtomicBool>) -> mpsc::Sender<bool> {
    cec::listen(tx, resume_requested)
}

fn estimate(
    display: &linux::Display,
    audio: &[String],
    stateful_h264: bool,
) -> (u32, u32, &'static str) {
    if audio.is_empty() {
        (
            0,
            0,
            "Choose an audio output; no accessible output was detected",
        )
    } else if !display.usable {
        (0, 0, "No usable display output detected; audio only")
    } else if display.height >= 480 && display.hz.is_none_or(|hz| hz >= 29.5) && stateful_h264 {
        (
            if display.height >= 720 { 720 } else { 480 },
            30,
            "Estimated H.264 limit: a stateful decoder advertises support; playback has not been tested",
        )
    } else {
        (
            0,
            0,
            "Video playback not verified; use audio with artwork or run the playback test",
        )
    }
}

fn drm_yu12(display: &linux::Display, player: Option<&Path>) -> bool {
    display.bcm2835_hdmi
        && player
            .and_then(Path::file_name)
            .is_some_and(|name| name == "mpv-drm-yu12")
}

fn snapshot() -> (Value, String, Option<std::path::PathBuf>) {
    let model = MODEL.as_str();
    let (audio, audio_devices) = linux::audio();
    let mut codecs: Vec<_> = ["h264", "vp9", "av1", "hevc"]
        .into_iter()
        .map(Codec::new)
        .collect();
    let (video_devices, render_devices) = linux::decoders(&mut codecs);
    let mut h264_nodes = stateful_h264_nodes(&video_devices).peekable();
    let stateful_h264 = h264_nodes.peek().is_some();
    let display = linux::display(h264_nodes.any(|node| node["driver"] == "bcm2835-codec"));
    let (height, fps, reason) = estimate(&display, &audio, stateful_h264);
    let player = linux::mpv();
    let drm_yu12 = drm_yu12(&display, player.as_deref());
    let mut key_inputs = json!({
        "model": model, "display": display, "audio_devices": audio_devices,
        "video_devices": video_devices, "render_devices": render_devices,
    });
    if drm_yu12 {
        key_inputs["drm_yu12"] = Value::Bool(true);
    }
    let key = benchmark::fingerprint(&key_inputs, player.as_deref());
    let mut device = json!({
        "model": model, "arch": std::env::consts::ARCH,
        "mpv_available": player.is_some(),
        "display": display.usable, "connector": display.connector, "mode": display.mode,
        "display_status": display.status, "output": display.output,
        "display_height": display.height, "display_refresh": display.hz,
        "drm_device": display.card, "drm_connector": display.drm_connector(), "drm_mode": display.drm_mode,
        "drm_yu12": drm_yu12,
        "audio": audio, "audio_devices": audio_devices, "audio_active": null,
        "cec": cec::status(), "renderer": if display.usable { "Unknown (not tested)" } else { "Not active" },
        "video_devices": video_devices, "render_devices": render_devices, "codecs": codecs,
        "recommended": if height > 0 { "video" } else { "audio" }, "max_height": height,
        "fps": fps, "reason": reason, "tested": false, "tests": [],
    });
    if let Some(id) = linux::preferred_hdmi(&device) {
        device["auto_audio_device"] = json!(id);
    }
    (device, key, player)
}

fn node_status(err: &std::io::Error) -> &'static str {
    match err.raw_os_error() {
        Some(libc::EACCES | libc::EPERM) => "permission denied",
        Some(libc::EBUSY) => "busy",
        Some(libc::ENODEV | libc::ENOENT | libc::ENXIO) => "missing",
        _ => "inaccessible",
    }
}

fn open_node(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_planar_output_requires_target_hdmi_and_patched_player() {
        let patched = Some(Path::new("/usr/bin/mpv-drm-yu12"));
        let mut display = linux::Display::default();
        assert!(!drm_yu12(&display, patched));

        display.bcm2835_hdmi = true;
        assert!(drm_yu12(&display, patched));
        assert!(!drm_yu12(&display, Some(Path::new("/usr/bin/mpv"))));
        assert!(!drm_yu12(
            &display,
            Some(Path::new("/opt/mpv-drm-yu12/mpv"))
        ));
        assert!(!drm_yu12(&display, None));
    }

    #[test]
    fn degraded_playback_stops_using_a_previously_verified_bcm2835_decoder() {
        let device = json!({
            "display":true, "model":"Raspberry Pi 3 Model B Plus",
            "video_devices":[{
                "status":"accessible", "driver":"bcm2835-codec",
                "coded_inputs":[{"api":"stateful","fourcc":"H264"}]
            }],
            "tests":[{
                "name":"h264", "status":"passed", "hwdec":"v4l2m2m-copy",
                "width":1920, "height":1080, "fps":60
            }]
        });
        let load = json!({
            "video":"clip", "video_codec":"avc1.64002a",
            "video_width":1920, "video_height":1080, "video_fps":60,
            "settings":{"hwdec":true}
        });
        assert!(bcm2835_h264_candidate(&device, &load));

        for (field, value) in [
            ("video_codec", json!("vp9")),
            ("item", json!({"local":true})),
            ("item", json!({"provider":"live"})),
            ("settings", json!({"hwdec":false})),
            ("video_fps", Value::Null),
        ] {
            let mut other = load.clone();
            other[field] = value;
            assert!(!bcm2835_h264_candidate(&device, &other), "{field}");
        }
        let mut other = device.clone();
        other["video_devices"][0]["driver"] = json!("other-v4l2");
        assert!(!bcm2835_h264_candidate(&other, &load));
        other = device.clone();
        other["tests"] = json!([]);
        assert!(!bcm2835_h264_candidate(&other, &load));

        let mut degraded = device;
        mark_h264_degraded(&mut degraded);
        assert_eq!(
            playback_hwdec_candidates(&degraded, Some("h264"), Some(1920), Some(1080), Some(60.0)),
            AUTO_SAFE
        );
        assert!(!bcm2835_h264_candidate(&degraded, &load));
        degraded["tests"] = json!([]);
        assert!(!needs_h264_check(&degraded));
    }

    #[test]
    fn conservative_and_display_bounded_estimates() {
        let mut d = linux::Display::default();
        d.usable = true;
        d.height = 600;
        let analog = ["Analog".to_owned()];
        assert_eq!(estimate(&d, &analog, false).0, 0);
        assert_eq!(estimate(&d, &[], true).0, 0);
        assert_eq!(estimate(&d, &analog, true).0, 480);
        d.height = 1080;
        d.hz = Some(25.0);
        assert_eq!(estimate(&d, &analog, true).0, 0);
        d.hz = Some(59.94);
        assert_eq!(estimate(&d, &analog, true).0, 720);
        d.usable = false;
        assert_eq!(estimate(&d, &analog, true).0, 0);
    }
}

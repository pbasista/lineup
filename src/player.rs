mod capture;
mod events;
mod hdmi;
pub(crate) mod photos;
mod preview;
mod scenes;
mod stream_info;
mod subtitles;
mod tv;

use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{cache::Cache, i18n::Language, startup::Trace};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::{Child, Command},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{self, Instant, MissedTickBehavior},
};

// File-local, linked channels, short analysis window. Cap gain at 20 dB,
// leave near-silence alone and reserve headroom for peaks.
const SLIDESHOW_BOOST: &str = "dynaudnorm=f=40:g=5:p=0.85:m=10:r=0.1:t=0.001:b=1";

const LOAD_PROPERTIES: &[&str] = &[
    "time-pos",
    "duration",
    "pause",
    "paused-for-cache",
    "core-idle",
    "seeking",
    "volume",
    "track-list",
    "hwdec-current",
    "video-dec-params",
    "current-vo",
    "current-gpu-context",
    "current-ao",
    "audio-device",
    "seekable",
    "osd-dimensions",
    "vo-configured",
    "eof-reached",
    "force-window",
];
const DIAGNOSTIC_PROPERTIES: &[&str] = &[
    "hwdec-interop",
    "container-fps",
    "estimated-vf-fps",
    "audio-out-params",
    "frame-drop-count",
    "decoder-frame-drop-count",
    "avsync",
    "cache-buffering-state",
    "demuxer-cache-duration",
    "demuxer-cache-state/eof-cached",
];
const PREFETCH_GUARD_ID: u64 = (LOAD_PROPERTIES.len() + DIAGNOSTIC_PROPERTIES.len()) as u64 + 1;
const ATTEMPTS: u32 = 3;
const PREFETCH_GUARD: &str = "user-data/lineup-prefetch-guard";
const PLAYBACK_CACHE_SECS: f64 = 8.0;
const LOW_CONTENTION_CACHE_SECS: &str = "2";
pub(crate) const AUDIO_PREROLL: Duration = Duration::from_millis(120);
const PLAYBACK_STALL: Duration = Duration::from_millis(2500);
const DECODER_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const START_AT_TIMEOUT: Duration = Duration::from_secs(8);
const START_FRAME_GRACE: Duration = Duration::from_secs(2);
pub(crate) const OUTPUT_RELEASE_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const OUTPUT_BUSY_ERROR: &str =
    "Previous player has not released the display or sound output";
pub(crate) const V4L2_QUEUE_FRAMES: usize = 6;
pub(crate) const V4L2_QUEUE_BYTES: &str = "24MiB";
const V4L2_START_QUEUE_FRAMES: usize = 2;
// A setter can succeed even when mpv cannot seek in the demuxer. If no
// seek event follows, check whether the core is responsive and restarting.
const SEEK_EVENT_GRACE: Duration = Duration::from_millis(300);
const LIVE_HTTP_IO: &str =
    "protocol_whitelist=[http,https,tcp,tls,crypto],http_proxy=[],reconnect=0";
const YOUTUBE_LIVE_HTTP_IO: &str = "protocol_whitelist=[http,tcp],http_proxy=[],reconnect=0";
const YOUTUBE_LIVE_HTTP_DEMUX: &str = concat!(
    "format_whitelist=[hls,mpegts,mov,aac],",
    "live_start_index=-1,m3u8_hold_counters=4,fpsprobesize=2",
);
const LIVE_HTTP_DEMUX: &str = concat!(
    "format_whitelist=[hls,mpegts,mpeg,mpjpeg,mjpeg,mov,mp3,aac,ogg,flac,wav,flv,ac3,eac3,matroska,webm,webvtt],",
    "live_start_index=-1,m3u8_hold_counters=4,fpsprobesize=2",
);
const LIVE_PROBE_AUDIO: &str = concat!(
    ",codec_whitelist=[aac,aac_fixed,aac_latm,ac3,eac3,mp2,mp2float,mp3,mp3float,vorbis,opus,",
    "flac,alac,pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_u8,pcm_mulaw,pcm_alaw,",
    "adpcm_g722,adpcm_g726,adpcm_g726le]",
);
const LIVE_VIDEO_LIMIT_ERROR: &str = "Live video resolution is too high for this device. Choose a lower-resolution camera substream.";
const LIVE_VIDEO_DECODE_ERROR: &str =
    "Live video could not be decoded. Try a lower-resolution camera substream.";
const MPV_BUILTINS_OFF: &[&str] = &[
    "--no-config",
    "--no-ytdl",
    "--no-osc",
    "--no-load-scripts",
    "--no-load-stats-overlay",
    "--no-load-console",
    "--no-load-auto-profiles",
    "--no-load-select",
    "--no-load-positioning",
    "--no-load-commands",
    "--no-load-context-menu",
];

fn observed_properties() -> impl Iterator<Item = &'static str> {
    LOAD_PROPERTIES.iter().chain(DIAGNOSTIC_PROPERTIES).copied()
}

#[derive(Clone, PartialEq, Eq)]
enum Output {
    Headless,
    Wayland,
    X11,
    Drm {
        device: Option<String>,
        connector: Option<String>,
        optimized: bool,
        mode: Option<String>,
        yu12: bool,
    },
}

impl Output {
    fn changed(&self, device: &Value) -> Option<Self> {
        let desktop = device["output"].as_str().unwrap_or_default();
        let next = if device["display"] != true {
            Self::Headless
        } else if desktop == "wayland" || (desktop.is_empty() && session_env("WAYLAND_DISPLAY")) {
            Self::Wayland
        } else if desktop == "x11" || (desktop.is_empty() && session_env("DISPLAY")) {
            Self::X11
        } else {
            let path = device["drm_device"].as_str();
            let connector = device["drm_connector"].as_str();
            let optimized = optimize_drm(device);
            let yu12 = optimized && device["drm_yu12"] == true;
            let mode = if optimized {
                device["drm_mode"].as_str()
            } else {
                None
            };
            if let Self::Drm {
                device: current_path,
                connector: current_connector,
                optimized: current_optimized,
                mode: current_mode,
                yu12: current_yu12,
            } = self
                && current_path.as_deref() == path
                && current_connector.as_deref() == connector
                && *current_optimized == optimized
                && current_mode.as_deref() == mode
                && *current_yu12 == yu12
            {
                return None;
            }
            return Some(Self::Drm {
                device: path.map(str::to_owned),
                connector: connector.map(str::to_owned),
                optimized,
                mode: mode.map(str::to_owned),
                yu12,
            });
        };
        (next != *self).then_some(next)
    }
}

fn h264_stateful_decoders(device: &Value) -> impl Iterator<Item = &Value> {
    device["video_devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| {
            node["status"] == "accessible"
                && node["coded_inputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|input| input["api"] == "stateful" && input["fourcc"] == "H264")
        })
}

pub(crate) fn optimize_drm(device: &Value) -> bool {
    device["display"] == true
        && device["output"] == "drm"
        && device["render_devices"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|node| {
                node["status"] == "accessible"
                    && node["driver"]
                        .as_str()
                        .and_then(|path| path.rsplit('/').next())
                        == Some("vc4-drm")
            })
        && h264_stateful_decoders(device).any(|node| node["driver"] == "bcm2835-codec")
}

pub(crate) fn v4l2_frame_queue(
    device: &Value,
    hwdec: &str,
    width: u64,
    height: u64,
    fps: f64,
) -> bool {
    (1281..=1920).contains(&width)
        && (721..=1080).contains(&height)
        && fps > 30.0
        && fps <= 60.0
        && hwdec == crate::hardware::V4L2_H264_CANDIDATES
        && device["drm_yu12"] == true
        && optimize_drm(device)
}

// Keep mpv's high-rate scanout copies on one CPU within the service's mask.
fn scanout_cpu() -> Option<usize> {
    // A zeroed cpu_set_t is empty; CPU_ISSET only sees indices within the set.
    unsafe {
        let mut allowed = std::mem::zeroed::<libc::cpu_set_t>();
        if libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut allowed) != 0
            || libc::CPU_COUNT(&allowed) < 2
        {
            return None;
        }
        (0..libc::CPU_SETSIZE as usize)
            .rev()
            .find(|&cpu| libc::CPU_ISSET(cpu, &allowed))
    }
}

pub(crate) fn configure_drm(
    command: &mut Command,
    device: Option<&str>,
    connector: Option<&str>,
    optimized: bool,
    mode: Option<&str>,
    yu12: bool,
) {
    let yu12 = optimized && yu12;
    command.args([
        if yu12 { "--vo=drm,gpu" } else { "--vo=gpu,drm" },
        "--gpu-context=drm",
        "--gpu-api=opengl",
    ]);
    command.env_remove("MPV_DRM_SCANOUT_CPU");
    if yu12 {
        if let Some(cpu) = scanout_cpu() {
            command.env("MPV_DRM_SCANOUT_CPU", cpu.to_string());
        }
        command.args([
            "--drm-format=yu12",
            // Even at osd-level=0 mpv updates blank status text, waiting
            // for the ASS worker. External overlays and subtitles are separate.
            "--video-osd=no",
            "--sws-allow-zimg=no",
            "--sws-scaler=fast-bilinear",
        ]);
    } else if optimized && connector.is_some_and(|name| name.starts_with("HDMI-")) {
        command.arg("--dither=no");
    }
    if let Some(device) = device {
        command.arg(format!("--drm-device={device}"));
    }
    if let Some(connector) = connector {
        command.arg(format!("--drm-connector={connector}"));
    }
    // Both the GPU path and the software DRM fallback use this KMS mode.
    if optimized && let Some(mode) = mode {
        command.arg(format!("--drm-mode={mode}"));
    }
}

fn session_env(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|s| !s.is_empty())
}

fn display_fontconfig(dir: &Path) -> io::Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    let fonts = dir.join("fonts");
    std::fs::create_dir(&fonts)?;
    std::fs::write(
        fonts.join("DejaVuSans.ttf"),
        include_bytes!("player/fonts/DejaVuSans.ttf"),
    )?;
    // Only Fontconfig needs the emoji font. Keep it out of mpv's subtitle
    // font directory so libass does not also load a copy as an attachment.
    let emoji_fonts = dir.join("emoji-fonts");
    std::fs::create_dir(&emoji_fonts)?;
    std::fs::write(
        emoji_fonts.join("NotoEmoji-Regular.ttf"),
        include_bytes!("player/fonts/NotoEmoji-Regular.ttf"),
    )?;
    let cache = dir.join("font-cache");
    std::fs::create_dir(&cache)?;
    let mut xml = String::from(
        "<?xml version=\"1.0\"?>\n<!DOCTYPE fontconfig SYSTEM \"urn:fontconfig:fonts.dtd\">\n<fontconfig>\n<cachedir>",
    );
    for c in cache.to_string_lossy().chars() {
        match c {
            '&' => xml.push_str("&amp;"),
            '<' => xml.push_str("&lt;"),
            '>' => xml.push_str("&gt;"),
            c => xml.push(c),
        }
    }
    // Read the normal Linux configuration and fonts, but direct new cache writes here.
    // The fallback directory is relative to this file, not to mpv's working directory.
    xml.push_str(
        r#"</cachedir>
<include ignore_missing="yes">/etc/fonts/fonts.conf</include>
<dir>/usr/share/fonts</dir>
<dir>/usr/local/share/fonts</dir>
<dir prefix="xdg">fonts</dir>
<dir>~/.fonts</dir>
<dir prefix="relative">fonts</dir>
<dir prefix="relative">emoji-fonts</dir>
<!-- Keep DejaVu Sans as the text fallback even without the system configuration. -->
<alias>
  <family>sans-serif</family>
  <default><family>DejaVu Sans</family></default>
</alias>
</fontconfig>
"#,
    );
    let config = dir.join("fonts.conf");
    std::fs::write(&config, xml)?;
    Ok(config)
}

// Killing a process doesn't close its files if it is still in kernel teardown.
// Keep its child handle (and IPC directory) until wait confirms exit.
#[derive(Default)]
struct Retirement {
    started: Option<Instant>,
    task: Option<JoinHandle<bool>>,
}

impl Retirement {
    fn track(&mut self, task: JoinHandle<bool>) {
        self.started = Some(Instant::now());
        self.task = Some(task);
    }

    fn retire(&mut self, mut mpv: Mpv, cause: &'static str) {
        let pid = mpv.child.id();
        let started = Instant::now();
        if crate::startup::enabled() {
            eprintln!("lineup_profile mpv_retire pid={pid:?} reason={cause} event=quit");
        }
        self.track(tokio::spawn(async move {
            mpv.shutdown().await;
            reap(&mut mpv.child, pid, cause, started).await
        }));
    }

    async fn released(&mut self) -> bool {
        let task = match &mut self.task {
            Some(task) => task,
            None => return std::future::pending().await,
        };
        let released = matches!(task.await, Ok(true));
        self.task = None;
        if released {
            self.started = None;
        }
        released
    }

    fn expired(&self) -> bool {
        self.started
            .is_some_and(|at| at.elapsed() >= OUTPUT_RELEASE_TIMEOUT)
    }
}

async fn reap(child: &mut Child, pid: Option<u32>, cause: &'static str, started: Instant) -> bool {
    match child.wait().await {
        Ok(status) => {
            if crate::startup::enabled() || started.elapsed() >= Duration::from_secs(3) {
                eprintln!(
                    "LineUp: mpv pid={pid:?} exited reason={cause} elapsed_ms={} status={status}",
                    started.elapsed().as_millis()
                );
            }
            true
        }
        Err(error) => {
            eprintln!("LineUp: unable to reap mpv pid={pid:?}: {:?}", error.kind());
            false
        }
    }
}

struct DecoderRelease {
    entry: i64,
    deadline: Instant,
    trigger: &'static str,
}

fn stateful_v4l2(value: &Value) -> bool {
    matches!(value.as_str(), Some("v4l2m2m" | "v4l2m2m-copy"))
}

enum AudioFallback {
    Off,
    Preferred(Option<u64>),
}

struct Mpv {
    child: Child,
    // Keep the private IPC socket and display fonts alive with mpv.
    dir: tempfile::TempDir,
    reader: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    started: Instant,
    output: Output,
    serial: u64,
    audio_device: String,
    audio_fallback: AudioFallback,
    null_audio: bool,
    volume: f64,
    prefetch_guard: bool,
    staged: Option<(u64, String)>,
    entry: Option<i64>,
    stateful: bool,
    decoder_release: Option<DecoderRelease>,
    window_requested: Option<Instant>,
}

impl Mpv {
    async fn start(
        exe: &OsString,
        runtime: &Path,
        output: Output,
        retirement: &mut Retirement,
    ) -> io::Result<Self> {
        let launch = crate::startup::enabled().then(Instant::now);
        let dir = tempfile::Builder::new()
            .prefix("mpv-")
            .tempdir_in(runtime)?;
        let socket = dir.path().join("ipc");
        let mut ipc_arg = OsString::from("--input-ipc-server=");
        ipc_arg.push(&socket);
        let mut command = Command::new(exe);
        command
            .args(MPV_BUILTINS_OFF)
            .args([
                "--idle=yes",
                "--no-terminal",
                "--no-input-default-bindings",
                "--cursor-autohide=always",
                "--osd-level=0",
                "--sid=no",
                "--audio-display=no",
                "--audio-file-auto=no",
                "--sub-auto=no",
                "--cache-on-disk=no",
                "--demuxer-max-bytes=24MiB",
                "--demuxer-max-back-bytes=4MiB",
                "--cache-pause-initial=yes",
                "--cache-pause-wait=0.6",
                "--network-timeout=12",
                "--hr-seek=absolute",
                "--volume-max=100",
                "--keep-open=no",
            ])
            .arg(format!("--cache-secs={PLAYBACK_CACHE_SECS}"))
            .arg(ipc_arg);
        if output != Output::Headless {
            // --no-config bypasses mpv's own config files. Libass still loads
            // Fontconfig's config from this child-only environment variable.
            let config = display_fontconfig(dir.path())?;
            let mut fonts = OsString::from("--sub-fonts-dir=");
            fonts.push(config.with_file_name("fonts"));
            // Native subtitles use the VO's OSD compositor (including DRM
            // YU12) independently of the built-in OSD level and TV overlays.
            command
                .env("FONTCONFIG_FILE", config)
                .arg(fonts)
                .arg("--sub-font=DejaVu Sans");
        }
        if matches!(output, Output::Drm { .. }) {
            let script = dir.path().join("prefetch.lua");
            std::fs::write(&script, include_str!("player/prefetch.lua"))?;
            let mut arg = OsString::from("--script=");
            arg.push(script);
            command.arg(arg).arg("--prefetch-playlist=yes");
        }
        command.env_remove("MPV_DRM_SCANOUT_V1");
        if matches!(output, Output::Drm { yu12: true, .. }) {
            // Only this mpv child and the serialized capture worker share
            // the request page. Older players simply leave it unclaimed.
            match crate::scanout::prepare_lease(dir.path()) {
                Ok(path) => {
                    command.env("MPV_DRM_SCANOUT_V1", path);
                }
                Err(error) => eprintln!("LineUp: buffered TV preview unavailable: {error:#}"),
            }
        }
        match &output {
            Output::Headless => {
                command.args(["--vo=null", "--vid=no"]);
            }
            Output::Drm {
                device,
                connector,
                optimized,
                mode,
                yu12,
            } => {
                configure_drm(
                    &mut command,
                    device.as_deref(),
                    connector.as_deref(),
                    *optimized,
                    mode.as_deref(),
                    *yu12,
                );
                command.arg("--fullscreen");
            }
            Output::Wayland => {
                command.args(["--vo=gpu,wlshm", "--gpu-context=wayland", "--fullscreen"]);
            }
            Output::X11 => {
                command.args(["--vo=gpu,x11", "--gpu-context=x11egl", "--fullscreen"]);
            }
        }
        let null_audio = std::env::var_os("LINEUP_NULL_AUDIO").is_some_and(|v| v == "1");
        if null_audio {
            command.arg("--ao=null");
        } else if matches!(output, Output::Drm { .. })
            || (output == Output::Headless
                && !session_env("WAYLAND_DISPLAY")
                && !session_env("DISPLAY"))
        {
            command.arg("--ao=alsa");
            if matches!(output, Output::Drm { .. }) {
                // Keep HDMI audio clocked during preroll, pauses and seeks.
                // mpv closes the AO when it enters idle, even with --idle=yes.
                command.arg("--audio-stream-silence=yes");
            }
        }
        let mut child = command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Cold dynamic linking on SD storage can outlast two seconds. Exit
        // immediately on child failure and connect as soon as IPC is ready.
        let deadline = Instant::now() + Duration::from_secs(6);
        let stream = async {
            loop {
                match UnixStream::connect(&socket).await {
                    Ok(stream) => break Ok(stream),
                    Err(err) if Instant::now() >= deadline || child.try_wait()?.is_some() => {
                        break Err(err);
                    }
                    Err(_) => time::sleep(Duration::from_millis(25)).await,
                }
            }
        }
        .await;
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                if child.id().is_some() {
                    let pid = child.id();
                    retirement.track(tokio::spawn(async move {
                        let _dir = dir;
                        let _ = child.start_kill();
                        reap(&mut child, pid, "ipc-start", Instant::now()).await
                    }));
                }
                return Err(error);
            }
        };
        let (reader, writer) = stream.into_split();
        let mut mpv = Self {
            child,
            dir,
            reader: BufReader::new(reader).lines(),
            writer,
            started: Instant::now(),
            output,
            serial: 0,
            audio_device: "auto".into(),
            audio_fallback: AudioFallback::Off,
            null_audio,
            volume: 100.0,
            prefetch_guard: false,
            staged: None,
            entry: None,
            stateful: false,
            decoder_release: None,
            window_requested: None,
        };
        if let Err(error) = mpv.init_ipc().await {
            retirement.retire(mpv, "ipc-init");
            return Err(error);
        }
        if let Some(launch) = launch {
            eprintln!(
                "lineup_profile mpv_core pid={:?} event=ipc_ready launch_ms={}",
                mpv.child.id(),
                launch.elapsed().as_millis()
            );
        }
        Ok(mpv)
    }

    async fn init_ipc(&mut self) -> io::Result<()> {
        for (i, prop) in observed_properties().enumerate() {
            // mpv omits the notification ID when reply_userdata is zero.
            self.send(json!(["observe_property", i + 1, prop])).await?;
        }
        if matches!(self.output, Output::Drm { .. }) {
            self.send(json!([
                "observe_property",
                PREFETCH_GUARD_ID,
                PREFETCH_GUARD
            ]))
            .await?;
        }
        if self.output != Output::Headless {
            // No raw log is persisted or forwarded. Read the GL renderer and
            // recognize the fixed decoder pixel-limit diagnostic.
            self.send(json!(["request_log_messages", "v"])).await?;
            // Direct YU12 can avoid configuring a dummy frame if a real
            // video is already queued. Idle use still opens the window.
            if !matches!(self.output, Output::Drm { yu12: true, .. }) {
                self.force_window().await?;
            }
        }
        Ok(())
    }

    async fn force_window(&mut self) -> io::Result<()> {
        if self.window_requested.is_none() && self.output != Output::Headless {
            self.set("force-window", json!("immediate")).await?;
            self.window_requested = Some(Instant::now());
        }
        Ok(())
    }

    fn watch_decoder_release(&mut self, trigger: &'static str) {
        if self.stateful
            && let Some(entry) = self.entry
            && self.decoder_release.is_none()
        {
            self.decoder_release = Some(DecoderRelease {
                entry,
                deadline: Instant::now() + DECODER_RELEASE_TIMEOUT,
                trigger,
            });
        }
    }

    fn check_decoder_release(&self) -> io::Result<()> {
        if let Some(release) = self
            .decoder_release
            .as_ref()
            .filter(|release| Instant::now() >= release.deadline)
        {
            eprintln!(
                "LineUp: mpv pid={:?} operation={} entry={} did not release its stateful decoder within {}s",
                self.child.id(),
                release.trigger,
                release.entry,
                DECODER_RELEASE_TIMEOUT.as_secs()
            );
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "mpv decoder release",
            ));
        }
        Ok(())
    }

    fn track_entry(&mut self, event: &str, entry: Option<i64>) {
        if entry.is_none() {
            return;
        }
        if event == "end-file" {
            if let Some(release) = self
                .decoder_release
                .take_if(|release| Some(release.entry) == entry)
                && crate::startup::enabled()
            {
                eprintln!(
                    "lineup_profile mpv_decoder_release pid={:?} operation={} event=end-file",
                    self.child.id(),
                    release.trigger
                );
            }
            if self.entry == entry {
                self.entry = None;
                self.stateful = false;
            }
        } else if event == "start-file" {
            self.entry = entry;
            self.stateful = false;
        }
    }

    async fn stop(&mut self) -> io::Result<()> {
        self.watch_decoder_release("stop");
        self.send(json!(["stop"])).await?;
        Ok(())
    }

    async fn send(&mut self, command: Value) -> io::Result<u64> {
        self.write_command(json!({"command":command})).await
    }

    async fn write_command(&mut self, mut message: Value) -> io::Result<u64> {
        self.serial += 1;
        message["request_id"] = json!(self.serial);
        self.write_ipc(&message).await?;
        Ok(self.serial)
    }

    async fn write_ipc(&mut self, message: &Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        time::timeout(Duration::from_millis(500), self.writer.write_all(&line)).await??;
        Ok(())
    }

    async fn shutdown(&mut self) {
        let graceful = async {
            let quit = async {
                let _ = self.writer.write_all(b"{\"command\":[\"quit\"]}\n").await;
                self.child.wait().await
            };
            tokio::pin!(quit);
            // Keep reading so queued events cannot block mpv's IPC thread.
            let mut sink = tokio::io::sink();
            tokio::select! {
                status = &mut quit => status,
                _ = tokio::io::copy_buf(self.reader.get_mut(), &mut sink) => quit.await,
            }
        };
        if !matches!(
            time::timeout(Duration::from_secs(3), graceful).await,
            Ok(Ok(_))
        ) {
            let pid = self.child.id();
            eprintln!(
                "LineUp: mpv pid={pid:?} graceful shutdown did not confirm exit; sending SIGKILL"
            );
            let _ = self.child.start_kill();
            if !matches!(
                time::timeout(Duration::from_millis(500), self.child.wait()).await,
                Ok(Ok(_))
            ) {
                eprintln!(
                    "LineUp: mpv pid={pid:?} still exiting after SIGKILL; output stays reserved"
                );
            }
        }
    }

    async fn set(&mut self, name: &str, value: Value) -> io::Result<()> {
        self.send(json!(["set_property", name, value])).await?;
        Ok(())
    }

    async fn stage(&mut self, generation: u64, video: &str) -> io::Result<()> {
        if self
            .staged
            .as_ref()
            .is_some_and(|(current, url)| *current == generation && url == video)
        {
            return Ok(());
        }
        self.unstage().await?;
        // mpv can open the primary demuxer and read packets from byte zero
        // using the outgoing entry's options; it does not open audio or decode.
        // `loadfile replace` will use this demuxer if the URL matches.
        self.send(json!(["loadfile", video, "append"])).await?;
        self.staged = Some((generation, video.into()));
        if crate::startup::enabled() {
            eprintln!("lineup_profile mpv_prefetch generation={generation} event=staged");
        }
        Ok(())
    }

    async fn unstage(&mut self) -> io::Result<()> {
        if self.staged.take().is_some() {
            self.send(json!(["playlist-clear"])).await?;
        }
        Ok(())
    }

    async fn set_audio_route(&mut self, device: &str, preferred: bool) -> io::Result<bool> {
        let changed = self.audio_device != device;
        let old_preferred = matches!(self.audio_fallback, AudioFallback::Preferred(_));
        if changed || old_preferred != preferred {
            self.audio_fallback = if preferred {
                AudioFallback::Preferred(None)
            } else {
                AudioFallback::Off
            };
        }
        if old_preferred != preferred {
            // Keep the track selected if the preferred HDMI PCM won't open.
            // A null AO then lets us switch to the default without reloading.
            self.set("audio-fallback-to-null", json!(preferred)).await?;
        }
        if changed {
            self.set("audio-device", json!(device)).await?;
            device.clone_into(&mut self.audio_device);
        } else if old_preferred && !preferred {
            // Explicitly selecting the same HDMI must not keep an in-flight
            // automatic attempt's null output.
            self.send(json!(["ao-reload"])).await?;
            return Ok(true);
        }
        Ok(changed)
    }

    async fn set_volume(&mut self, volume: f64) -> io::Result<()> {
        if self.volume != volume {
            self.set("volume", json!(volume)).await?;
            self.volume = volume;
        }
        Ok(())
    }
}

pub(crate) enum Control {
    Command {
        value: Value,
        startup: Option<Box<Trace>>,
    },
    // The redacted queue is shared with the web snapshot and reused across ticks.
    View {
        state: Value,
        queue: Option<Arc<Value>>,
    },
    Photo(Option<photos::Frame>),
    Still(photos::Frame),
    // Confirm an earlier stop has released this player's PCM before another
    // player starts using it. A queued stop is not a release acknowledgement.
    AudioRelease(oneshot::Sender<()>),
}

impl From<Value> for Control {
    fn from(value: Value) -> Self {
        Self::Command {
            value,
            startup: None,
        }
    }
}

#[derive(Clone, Copy)]
enum Preroll {
    Waiting,
    Leading(Instant),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioHandoff {
    None,
    Retained,
    FullLead,
}

struct PlaybackProbe {
    position: f64,
    deadline: Instant,
    request: Option<u64>,
}

#[derive(Clone, Copy)]
enum SeekPhase {
    Requested(u64),
    Queued(Instant),
    Probe(u64),
    Restarting,
}

struct Seek {
    target: f64,
    phase: SeekPhase,
}

struct StartAt {
    target: f64,
    deadline: Option<Instant>,
    watched: bool,
    require_video: bool,
}

struct Active {
    load: Value,
    startup: Option<Box<Trace>>,
    generation: u64,
    position: f64,
    paused: bool,
    pending_seek: Option<f64>,
    request: u64,
    refresh: Option<u64>,
    diagnostics_refresh: Option<u64>,
    entry: Option<i64>,
    loading_since: Instant,
    started: bool,
    loaded: bool,
    pause_at_load: bool,
    keep_open: bool,
    native_prefetch: bool,
    preroll: Option<Preroll>,
    limited_preroll_cache: bool,
    audio_handoff: AudioHandoff,
    audio_clock_since: Option<Instant>,
    forced_mp4: bool,
    playback_probe: Option<PlaybackProbe>,
    tracks_checked: bool,
    restarted: bool,
    picture: bool,
    seek: Option<Seek>,
    reopen_at: Option<f64>,
    start_at: Option<StartAt>,
    software_recovery: bool,
    seeking: bool,
    eof_probe: Option<u64>,
    played_position: bool,
    subtitles: subtitles::Subtitles,
}

impl Active {
    fn new(load: Value) -> Self {
        let generation = load["generation"].as_u64().unwrap_or_default();
        let position = if crate::library::live_playback(&load["item"]) {
            0.0
        } else {
            seconds(&load["start"])
        };
        Self {
            load,
            startup: None,
            generation,
            position,
            paused: false,
            pending_seek: None,
            request: 0,
            refresh: None,
            diagnostics_refresh: None,
            entry: None,
            loading_since: Instant::now(),
            started: false,
            loaded: false,
            pause_at_load: false,
            keep_open: false,
            native_prefetch: false,
            preroll: None,
            limited_preroll_cache: false,
            audio_handoff: AudioHandoff::None,
            audio_clock_since: None,
            forced_mp4: false,
            playback_probe: None,
            tracks_checked: false,
            restarted: false,
            picture: false,
            seek: None,
            reopen_at: None,
            start_at: None,
            software_recovery: false,
            seeking: false,
            eof_probe: None,
            played_position: false,
            subtitles: subtitles::Subtitles::default(),
        }
    }

    fn live(&self) -> bool {
        crate::library::live_playback(&self.load["item"])
    }

    fn youtube_live(&self) -> bool {
        self.load["item"]["youtube_live"] == true
    }

    fn live_video_limit(&self) -> u64 {
        if crate::library::live(&self.load["item"]) && !self.audio_only() {
            self.load["live_max_pixels"].as_u64().unwrap_or_default()
        } else {
            0
        }
    }

    fn oversized_live_video(&self, tracks: &Value) -> bool {
        let limit = self.live_video_limit();
        if limit == 0 {
            return false;
        }
        let Some(tracks) = tracks.as_array() else {
            return false;
        };
        let mut video = tracks
            .iter()
            .filter(|t| t["type"] == "video" && t["albumart"] != true);
        let oversized = |t: &Value| {
            t["demux-w"]
                .as_u64()
                .zip(t["demux-h"].as_u64())
                .is_some_and(|(w, h)| w.saturating_mul(h) > limit)
        };
        if let Some(selected) = video.clone().find(|t| t["selected"] == true) {
            oversized(selected)
        } else {
            // mpv can deselect a failed video decoder and start just the audio.
            video.any(oversized)
        }
    }

    fn audio_only(&self) -> bool {
        self.load["video"].as_str().is_none()
    }

    fn snapshot_audio(&self) -> bool {
        self.load["snapshot_audio"] == true
    }

    fn fully_cached(&self) -> bool {
        self.load["cache_status"] == "cached"
    }

    fn live_start_deadline(&self) -> Option<Instant> {
        // A camera can keep a socket alive without ever sending usable
        // media. A read timeout alone won't terminate that load.
        let ready = self.restarted && (!self.snapshot_audio() || self.tracks_checked);
        (!ready && !self.paused && self.live())
            .then(|| self.loading_since + Duration::from_secs(20))
    }

    fn seek_destination(&self) -> Option<f64> {
        self.pending_seek
            .or_else(|| self.seek.as_ref().map(|seek| seek.target))
            .or(self.reopen_at)
    }

    fn resume_position(&self) -> f64 {
        self.seek_destination()
            .or_else(|| self.start_at.as_ref().map(|start| start.target))
            .unwrap_or(self.position)
    }

    fn seeking(&self) -> bool {
        self.reopen_at.is_some() || self.seeking_in_file()
    }

    fn seeking_in_file(&self) -> bool {
        self.pending_seek.is_some() || self.seek.is_some() || self.seeking
    }

    fn awaiting_start_frame(&self) -> bool {
        self.start_at
            .as_ref()
            .is_some_and(|start| start.require_video)
    }

    async fn seek(&mut self, mpv: &mut Mpv, target: f64) -> io::Result<()> {
        self.require_full_audio_lead();
        // Preserve the latest requested position if this write loses the process.
        self.pending_seek = Some(target);
        // Unlike the seek input command, the time-pos setter doesn't wait for
        // a previous precise seek to restart. --hr-seek=absolute keeps it exact.
        // Use the async input command "set" (not the synchronous IPC built-in
        // "set_property") so its reply follows older events and precedes its
        // own seek event, even when the user requests seeks in quick succession.
        let request = mpv
            .write_command(json!({"command":["set","time-pos",target.to_string()],"async":true}))
            .await?;
        self.pending_seek = None;
        self.seek = Some(Seek {
            target,
            phase: SeekPhase::Requested(request),
        });
        self.eof_probe = None;
        // The request blocks release, but only a real seek invalidates the
        // first frame. A rejected or no-op seek won't emit another restart.
        Ok(())
    }

    fn seek_reply(&mut self, request: u64, message: &Value) -> bool {
        let Some(seek) = &mut self.seek else {
            return false;
        };
        match seek.phase {
            SeekPhase::Requested(id) if id == request => {
                if message["error"] == "success" {
                    seek.phase = SeekPhase::Queued(Instant::now() + SEEK_EVENT_GRACE);
                } else {
                    self.seek = None;
                }
            }
            SeekPhase::Probe(id) if id == request => {
                if message["data"] == true {
                    seek.phase = SeekPhase::Restarting;
                } else {
                    self.seek = None;
                }
            }
            _ => return false,
        }
        true
    }

    fn expects_external_audio(&self, mpv: &Mpv) -> bool {
        mpv.output != Output::Headless && !self.audio_only() && self.load["audio"].is_string()
    }

    fn initial_split_load(&self) -> bool {
        self.request == 0
            && self.load["video"].is_string()
            && self.load["audio"].is_string()
            && self.load["silent"] != true
            && !self.live()
            && crate::library::youtube(&self.load["item"])
    }

    fn warmed_split_start(&self) -> bool {
        self.position == 0.0 && self.load["warmed"] == true && self.initial_split_load()
    }

    fn require_full_audio_lead(&mut self) {
        let had_clock = self.audio_clock_since.take().is_some();
        let reused = self.audio_handoff == AudioHandoff::Retained;
        if reused {
            self.audio_handoff = AudioHandoff::FullLead;
        }
        if (had_clock || reused) && matches!(self.preroll, Some(Preroll::Leading(_))) {
            self.preroll = Some(Preroll::Leading(Instant::now() + AUDIO_PREROLL));
        }
    }

    async fn resume(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        if std::mem::take(&mut self.limited_preroll_cache) {
            mpv.set("cache-secs", json!(PLAYBACK_CACHE_SECS)).await?;
        }
        mpv.set("pause", json!(false)).await
    }

    async fn refresh_diagnostics(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        self.diagnostics_refresh = Some(mpv.serial + 1);
        for name in DIAGNOSTIC_PROPERTIES {
            mpv.send(json!(["get_property", name])).await?;
        }
        Ok(())
    }

    fn command(&self, output: &Output, device: &Value) -> Option<Value> {
        let headless = *output == Output::Headless;
        let video = self.load["video"].as_str();
        let audio = self.load["audio"].as_str();
        let source = if headless {
            audio.or(video)?
        } else {
            video.or(audio)?
        };
        let live = self.live();
        let display_video = !headless && video.is_some();
        let pixel_limit = if display_video {
            self.live_video_limit()
        } else {
            0
        };
        let (hwdec, frame_queue) = if display_video
            && pixel_limit == 0
            && !self.software_recovery
            && self.load["settings"]["hwdec"].as_bool().unwrap_or(true)
        {
            let width = self.load["video_width"].as_u64();
            let height = self.load["video_height"].as_u64();
            let fps = self.load["video_fps"].as_f64();
            let codec = self.load["video_codec"].as_str();
            let hwdec =
                crate::hardware::playback_hwdec_candidates(device, codec, width, height, fps);
            let frame_queue = if !live
                && let (Some(width), Some(height), Some(fps)) = (width, height, fps)
                && matches!(
                    output,
                    Output::Drm {
                        optimized: true,
                        yu12: true,
                        ..
                    }
                ) {
                v4l2_frame_queue(device, hwdec, width, height, fps)
            } else {
                false
            };
            (hwdec, frame_queue)
        } else {
            ("no", false)
        };
        let mut opts = json!({
            // Apply this AFTER mpv stops the replaced entry. Setting global
            // pause=false here would resume its sound before loadfile runs.
            "pause": if self.paused || (!live && display_video) { "yes" } else { "no" },
            "hwdec": hwdec,
            "vid": if display_video { "auto" } else { "no" },
            "sid": "no",
        });
        if hwdec == crate::hardware::V4L2_H264_CANDIDATES && self.load["item"]["local"] == true {
            // The local probe verified the file itself, not referenced media.
            opts["access-references"] = json!("no");
        }
        let mut frame_queue_samples = frame_queue.then_some(V4L2_QUEUE_FRAMES);
        if hwdec == crate::hardware::V4L2_H264_CANDIDATES
            && matches!(output, Output::Drm { yu12: true, .. })
        {
            // The patched option corrects metadata only on the decoder that
            // actually opens. Don't assume FFmpeg picked Broadcom with mixed nodes.
            let mut decoders = h264_stateful_decoders(device);
            if decoders
                .next()
                .is_some_and(|node| node["driver"] == "bcm2835-codec")
                && decoders.all(|node| node["driver"] == "bcm2835-codec")
            {
                opts["hwdec-v4l2-bcm2835-color"] = json!("yes");
                if frame_queue_samples.is_none()
                    && self.position == 0.0
                    && self.initial_split_load()
                    && (self.load["warmed"] == true || self.fully_cached())
                {
                    // Run the real decoder off mpv's core while the audio
                    // chain starts during the authorized paused load.
                    frame_queue_samples = Some(V4L2_START_QUEUE_FRAMES);
                }
            }
        }
        if live {
            // Bypass mpv's playlist demuxer. HLS still needs segments and
            // keys: the relay confines HTTP requests and never redirects, and
            // the lavf allowlists exclude local files and unsafe protocols.
            opts["demuxer"] = json!("lavf");
            opts["autoload-files"] = json!("no");
            opts["keep-open"] = json!("no");
            opts["title"] = json!("LineUp");
            opts["cache"] = json!("no");
            opts["demuxer-seekable-cache"] = json!("no");
            opts["demuxer-max-bytes"] = json!("2MiB");
            opts["demuxer-max-back-bytes"] = json!("0");
            opts["demuxer-readahead-secs"] = json!("0.3");
            opts["demuxer-lavf-analyzeduration"] = json!("0.5");
            opts["demuxer-lavf-probesize"] = json!("256KiB");
            if self.youtube_live() {
                opts["demuxer-lavf-format"] = json!("hls");
                opts["gapless-audio"] = json!("no");
                opts["stream-lavf-o"] = json!(YOUTUBE_LIVE_HTTP_IO);
                opts["demuxer-lavf-o"] =
                    json!(format!("{YOUTUBE_LIVE_HTTP_IO},{YOUTUBE_LIVE_HTTP_DEMUX}"));
                return Some(json!(["loadfile", source, "replace", -1, opts]));
            }
            let rtsp = source.starts_with("rtsp://");
            let mut lavf = if rtsp {
                opts["rtsp-transport"] = json!("tcp");
                Cow::Borrowed("protocol_whitelist=tcp,timeout=12000000,fpsprobesize=2")
            } else {
                opts["stream-lavf-o"] = json!(LIVE_HTTP_IO);
                Cow::Owned(format!("{LIVE_HTTP_IO},{LIVE_HTTP_DEMUX}"))
            };
            let snapshot_audio = self.snapshot_audio();
            if snapshot_audio {
                // RTSP can avoid requesting video RTP altogether. Muxed
                // sources still need the probe's decoder allowlist below.
                if rtsp {
                    lavf.to_mut().push_str(",allowed_media_types=audio");
                }
                opts["aid"] = json!("auto");
                opts["gapless-audio"] = json!("no");
            }
            if snapshot_audio || self.load["live_max_pixels"].as_u64().unwrap_or_default() > 0 {
                // Even with vid=no FFmpeg can decode video while probing
                // multiplexed inputs. Permit only audio decoders during probe.
                lavf.to_mut().push_str(LIVE_PROBE_AUDIO);
                opts["hls-bitrate"] = json!("min");
            }
            if pixel_limit > 0 {
                // Bound the actual decoder separately from the format probe.
                opts["vd-lavc-o"] = json!(format!("max_pixels={pixel_limit}"));
                opts["vd-lavc-threads"] = json!("2");
            }
            opts["demuxer-lavf-o"] = json!(lavf);
            return Some(json!(["loadfile", source, "replace", -1, opts]));
        }
        let headers = header_fields(&self.load["headers"])
            .map(|(key, value)| {
                // mpv removes the backslash immediately preceding a literal separator.
                format!("{key}: {}", value.replace(',', "\\,"))
            })
            .collect::<Vec<_>>()
            .join(",");
        if !headers.is_empty() {
            opts["http-header-fields"] = json!(headers);
        }
        // Native prefetch opens with the outgoing options, then discards its
        // demuxer if those options change. Verified loopback MP4/WebM already
        // take mpv's fast paths: MP4 autodetection skips stream-info probing
        // and WebM uses the native Matroska demuxer.
        let prefetchable =
            matches!(output, Output::Drm { .. }) && prepared_split_video(&self.load).is_some();
        if (frame_queue_samples.is_some() && self.fully_cached())
            || (prefetchable
                && matches!(
                    output,
                    Output::Drm {
                        optimized: true,
                        ..
                    }
                )
                && self.load["video_codec"]
                    .as_str()
                    .is_some_and(crate::source::h264_codec))
        {
            // Don't fill eight seconds of both tracks while the Pi is opening
            // its decoder. Two seconds still exceeds cache-pause-wait. Fully
            // cached replays serve from local storage and don't need a burst
            // of network-size read-ahead when the clock starts either.
            opts["cache-secs"] = json!(LOW_CONTENTION_CACHE_SECS);
        }
        if display_video
            && !prefetchable
            && self.initial_split_load()
            && (if self.position == 0.0 {
                self.load["warmed"] == true
            } else {
                // A verified header still identifies the format at a nonzero
                // start. Don't use it on a reopen or a retargeted load.
                self.reopen_at.is_none() && self.position == seconds(&self.load["start"])
            })
            && self.load["video_mime"] == "video/mp4"
            && let Some(audio_demuxer) = match self.load["audio_mime"].as_str() {
                Some("audio/mp4") => Some("lavf"),
                Some("audio/webm") => Some("mkv"),
                _ => None,
            }
        {
            // The warmed byte-zero headers verified these containers. lavf's
            // format override applies to external tracks too, so use mpv's
            // native Matroska demuxer for WebM audio, not lavf with MOV forced.
            opts["demuxer"] = json!("lavf");
            opts["audio-demuxer"] = json!(audio_demuxer);
            opts["demuxer-lavf-format"] = json!("mov");
        }
        if let Some(frames) = frame_queue_samples {
            opts["vd-queue-enable"] = json!("yes");
            opts["vd-queue-max-samples"] = Value::String(frames.to_string());
            opts["vd-queue-max-bytes"] = json!(V4L2_QUEUE_BYTES);
        }
        if display_video {
            if self.load["silent"] == true {
                opts["aid"] = json!("no");
            } else if self.load["silent"] == false
                && self.load["settings"]["slideshow_audio_boost"] == true
            {
                opts["af"] = json!(SLIDESHOW_BOOST);
            }
            let can_lend_opener = matches!(output, Output::Drm { .. })
                && opts["demuxer"].is_null()
                && opts["http-header-fields"].is_null();
            opts["keep-open"] = json!(if can_lend_opener { "always" } else { "yes" });
            // With gapless audio mpv can report EOF with audio still in the
            // device queue. Drain that tail before advancing the video.
            opts["gapless-audio"] = json!("no");
        }
        // Even start=0 asks mpv to seek. Let a fresh stream play from its
        // natural beginning, without a potentially redundant network request.
        if self.position > 0.0 {
            opts["start"] = json!(self.position.to_string());
        }
        if let Some(audio) = audio.filter(|_| video.is_some() && !headless) {
            // A single path (including any ':' in its URL), not a colon-separated path list.
            opts["audio-files-append"] = json!(audio);
        }
        Some(json!(["loadfile", source, "replace", -1, opts]))
    }
}

fn header_fields(headers: &Value) -> impl Iterator<Item = (&str, &str)> {
    headers
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let value = value.as_str()?;
            (http::header::HeaderName::from_bytes(key.as_bytes()).is_ok()
                && http::header::HeaderValue::from_str(value).is_ok())
            .then_some((key.as_str(), value))
        })
}

fn prepared_split_video(load: &Value) -> Option<&str> {
    if !crate::library::youtube(&load["item"])
        || load["silent"] == true
        || load["video_mime"] != "video/mp4"
        || !matches!(
            load["audio_mime"].as_str(),
            Some("audio/mp4" | "audio/webm")
        )
        || header_fields(&load["headers"]).next().is_some()
    {
        return None;
    }
    let video = load["video"].as_str()?;
    let audio = load["audio"].as_str()?;
    let video_uri: http::Uri = video.parse().ok()?;
    let audio_uri: http::Uri = audio.parse().ok()?;
    let private_media = |uri: &http::Uri| {
        uri.scheme_str() == Some("http")
            && uri.host() == Some("127.0.0.1")
            && uri.port_u16().is_some()
            && uri.query().is_none()
            && uri
                .path()
                .strip_prefix("/media/")
                .is_some_and(|handle| !handle.is_empty() && !handle.contains('/'))
    };
    (video != audio
        && video_uri.authority() == audio_uri.authority()
        && private_media(&video_uri)
        && private_media(&audio_uri))
    .then_some(video)
}

fn seconds(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default().max(0.0)
}

// Only attribute a PCM to this player when the kernel confirms ownership.
// ALSA may record the ID of the mpv thread that opened the device.
fn active_pcm<'a>(procfs: &Path, pid: u32, devices: &'a Value) -> Option<(&'a str, bool)> {
    for device in devices.as_array()? {
        let Some((card, pcm)) = device["node"]
            .as_str()
            .and_then(|s| s.strip_prefix("/dev/snd/pcmC"))
            .and_then(|s| s.strip_suffix('p'))
            .and_then(|s| s.split_once('D'))
        else {
            continue;
        };
        let (Ok(card), Ok(pcm)) = (card.parse::<u32>(), pcm.parse::<u32>()) else {
            continue;
        };
        for sub in 0..device["subdevices"].as_u64().unwrap_or(1) {
            let path = procfs.join(format!("asound/card{card}/pcm{pcm}p/sub{sub}/status"));
            let Ok(status) = std::fs::read_to_string(path) else {
                continue;
            };
            let mut owner = None;
            let mut running = false;
            for (key, value) in status.lines().filter_map(|line| line.split_once(':')) {
                match key.trim() {
                    "owner_pid" => owner = value.trim().parse::<u32>().ok(),
                    "state" => running = value.trim() == "RUNNING",
                    _ => {}
                }
            }
            if owner
                .is_some_and(|tid| tid == pid || procfs.join(format!("{pid}/task/{tid}")).is_dir())
            {
                return Some((device["name"].as_str()?, running));
            }
        }
    }
    None
}

struct AudioRelease {
    reply: oneshot::Sender<()>,
    probe: Option<u64>,
}

struct Session {
    active: Option<Active>,
    audio_release: Option<AudioRelease>,
    holding: bool,
    drained_audio: bool,
    generation: u64,
    status: &'static str,
    volume: f64,
    device: String,
    failed_hdmi: Option<String>,
    view: Value,
    queue: Option<Arc<Value>>,
    props: HashMap<&'static str, Value>,
    gl_renderer: Option<String>,
    gpu: bool,
    drm_yu12: bool,
    software_after_stop: bool,
    audio_sink: Option<String>,
    last: Value,
    tv: tv::Tv,
    last_publish: Instant,
}

impl Session {
    fn new(runtime: PathBuf, exe: OsString, cache: Cache) -> Self {
        Self {
            active: None,
            audio_release: None,
            holding: false,
            drained_audio: false,
            generation: 0,
            status: "idle",
            volume: 70.0,
            device: "auto".into(),
            failed_hdmi: None,
            view: Value::Null,
            queue: None,
            props: HashMap::new(),
            gl_renderer: None,
            gpu: false,
            drm_yu12: false,
            software_after_stop: false,
            audio_sink: None,
            last: Value::Null,
            tv: tv::Tv::new(runtime, exe, cache),
            last_publish: Instant::now(),
        }
    }

    fn prop(&self, name: &str) -> &Value {
        self.props.get(name).unwrap_or(&Value::Null)
    }

    fn select_audio(&mut self, device: &str) -> bool {
        if self.device == device {
            return false;
        }
        device.clone_into(&mut self.device);
        self.failed_hdmi = None;
        true
    }

    fn audio_route(&self, mpv: &Mpv) -> (&str, bool) {
        if mpv.null_audio {
            return ("auto", false);
        }
        if self.device == "auto"
            && let Some(hdmi) = crate::hardware::linux::preferred_hdmi(&self.view["device"])
            && self.failed_hdmi.as_deref() != Some(hdmi)
        {
            return (hdmi, true);
        }
        (&self.device, false)
    }

    fn audio_route_changed(&mut self) {
        self.drained_audio = false;
        self.audio_sink = None;
        if let Some(active) = &mut self.active {
            active.require_full_audio_lead();
        }
    }

    async fn fallback_audio(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        self.failed_hdmi = Some(mpv.audio_device.clone());
        self.audio_route_changed();
        self.props.remove("current-ao");
        mpv.set_audio_route("auto", false).await?;
        Ok(())
    }

    async fn probe_audio_release(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        self.audio_release
            .take_if(|release| release.reply.is_closed());
        if let Some(release) = &mut self.audio_release
            && release.probe.is_none()
        {
            release.probe = Some(mpv.send(json!(["get_property", "idle-active"])).await?);
        }
        Ok(())
    }

    fn audio_released(&mut self) {
        if let Some(release) = self.audio_release.take() {
            let _ = release.reply.send(());
        }
    }

    fn audio_release_reply(&mut self, request: u64, message: &Value, mpv: &Mpv) -> bool {
        let Some(release) = self
            .audio_release
            .as_mut()
            .filter(|release| release.probe == Some(request))
        else {
            return false;
        };
        release.probe = None;
        // The idle notification and the queued stop can race an earlier
        // load. Confirm the current core is idle and the kernel PCM is free
        // of this player (including its audio thread).
        if message["data"] == true
            && mpv.child.id().is_none_or(|pid| {
                active_pcm(
                    Path::new("/proc"),
                    pid,
                    &self.view["device"]["audio_devices"],
                )
                .is_none()
            })
        {
            self.audio_released();
        }
        true
    }

    fn observe_pcm(&mut self, mpv: &Mpv) -> bool {
        let pcm = mpv.child.id().and_then(|pid| {
            active_pcm(
                Path::new("/proc"),
                pid,
                &self.view["device"]["audio_devices"],
            )
        });
        let running = pcm.is_some_and(|(_, running)| running);
        let name = pcm.map(|(name, _)| name);
        if self.audio_sink.as_deref() != name {
            self.audio_sink = name.map(str::to_owned);
        }
        running && matches!(mpv.output, Output::Drm { .. })
    }

    fn clear_track_props(&mut self) {
        self.audio_sink = None;
        self.props.retain(|name, _| {
            matches!(
                *name,
                "current-vo"
                    | "current-gpu-context"
                    | "osd-dimensions"
                    | "vo-configured"
                    | "force-window"
                    | "audio-device"
            )
        });
    }

    fn seeking(&self) -> bool {
        self.active.as_ref().is_some_and(Active::seeking) || self.prop("seeking") == true
    }

    fn wake_at(&self) -> Option<Instant> {
        let active = self.active.as_ref()?;
        if let Some(SeekPhase::Queued(deadline)) = active.seek.as_ref().map(|seek| seek.phase) {
            return Some(deadline);
        }
        // While another gate is closed its event will re-evaluate the lead.
        // Never keep waking on an expired timer while waiting for the cache.
        if let Some(Preroll::Leading(deadline)) = active.preroll
            && active.tracks_checked
            && !active.awaiting_start_frame()
            && !self.seeking()
            && self.prop("paused-for-cache") != true
        {
            return Some(deadline);
        }
        active.live_start_deadline()
    }

    fn seek_target(&self, command: &Value) -> Option<f64> {
        let active = self.active.as_ref()?;
        if active.live()
            || command["generation"]
                .as_u64()
                .is_some_and(|generation| generation != active.generation)
        {
            return None;
        }
        command["position"].as_f64().map(|target| target.max(0.0))
    }

    fn status(&self) -> &'static str {
        match &self.active {
            Some(active) if active.preroll.is_some() => "loading",
            Some(active) if active.paused && (active.loaded || active.live()) => "paused",
            Some(active) if active.snapshot_audio() && !active.tracks_checked => "loading",
            Some(active)
                if active.loaded
                    && (self.seeking()
                        || self.prop("paused-for-cache") == true
                        || active.restarted && self.prop("core-idle") == true) =>
            {
                "buffering"
            }
            Some(active) if active.restarted => "playing",
            Some(_) => "loading",
            None => self.status,
        }
    }

    fn track(&self, kind: &str) -> &Value {
        self.prop("track-list")
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| t["selected"] == true && t["type"] == kind)
            .unwrap_or(&Value::Null)
    }

    fn frame_rate(&self, video: &Value) -> Option<f64> {
        let active = self.active.as_ref()?;
        if !active.loaded || !active.tracks_checked || video.is_null() || video["albumart"] == true
        {
            return None;
        }
        let valid = |value: &Value| value.as_f64().filter(|fps| fps.is_finite() && *fps > 0.0);
        valid(self.prop("container-fps"))
            .or_else(|| valid(&video["demux-fps"]))
            .or_else(|| valid(&active.load["video_fps"]))
            // Only estimates fluctuate during playback; keep that fallback
            // coarse so it does not continually redraw the TV transport.
            .or_else(|| {
                valid(self.prop("estimated-vf-fps"))
                    .map(f64::round)
                    .filter(|fps| *fps > 0.0)
            })
    }

    fn video_presentation(&self) -> tv::Video {
        if self.holding {
            // Keep the backdrop and dimming off while mpv owns the held
            // picture. The remote transport can still be drawn over it.
            return tv::Video::Loading { hint: false };
        }
        if let Some(active) = &self.active {
            if active.audio_only() {
                return tv::Video::None;
            }
            if active.loaded && active.restarted && !active.awaiting_start_frame() {
                if !self.track("video").is_null() {
                    return tv::Video::Ready;
                }
                // A missing property is not evidence that mpv selected audio only.
                if !self.track("audio").is_null() {
                    return tv::Video::None;
                }
            }
            return tv::Video::Loading {
                hint: active.loading_since.elapsed() >= Duration::from_secs(1),
            };
        }

        // Resolution has not returned a source yet. Avoid showing an audio
        // visualizer in front of a selection likely to start as video.
        let mode = &self.view["settings"]["mode"];
        if self.view["player"]["status"] == "loading"
            && (mode == "video"
                || (mode != "audio" && self.view["device"]["recommended"] == "video"))
        {
            tv::Video::Loading { hint: true }
        } else {
            tv::Video::None
        }
    }

    fn finish_startup(&mut self) {
        let buffering = self.status() == "buffering";
        if let Some(active) = &mut self.active
            && active.loaded
            && active.restarted
            && active.preroll.is_none()
            && let Some(trace) = &active.startup
        {
            if trace.report(active.paused, buffering) {
                active.startup = None;
            }
        }
    }

    fn player(&self) -> Value {
        let video = self.track("video");
        let audio = self.track("audio");
        let video_params = self.prop("video-dec-params");
        let hwdec = self.prop("hwdec-current");
        let (renderer, render_path) = renderer(
            self.prop("current-vo").as_str(),
            self.prop("current-gpu-context").as_str(),
            self.gl_renderer.as_deref(),
            self.drm_yu12,
        );
        let (position, duration) = if self.active.as_ref().is_some_and(Active::live) {
            (0., 0.)
        } else {
            let position = self.active.as_ref().map_or(0.0, Active::resume_position);
            let duration = self
                .prop("duration")
                .as_f64()
                .or_else(|| self.active.as_ref()?.load["item"]["duration"].as_f64())
                .unwrap_or_default();
            (position, duration)
        };
        let ao = if audio.is_null() && self.active.as_ref().is_some_and(Active::snapshot_audio) {
            &Value::Null
        } else {
            self.prop("current-ao")
        };
        let mut player = json!({
            "status":self.status(), "position":position, "duration":duration, "volume":self.volume,
            "seeking":self.seeking(),
            "decoder":(if video.is_null() { audio } else { video })["decoder"].as_str().unwrap_or("unknown"),
            "renderer":renderer, "render_path":render_path, "vo":self.prop("current-vo"),
            "gpu_context":self.prop("current-gpu-context"), "codec":(if video.is_null() { audio } else { video })["codec"],
            "profile":video["codec-profile"], "pixel_format":video_params["pixelformat"],
            "bits_per_pixel":video_params["average-bpp"], "width":video_params["w"], "height":video_params["h"],
            "fps":self.frame_rate(video), "dropped":self.prop("frame-drop-count"),
            "decoder_dropped":self.prop("decoder-frame-drop-count"), "avsync":self.prop("avsync"),
            "hwdec":hwdec, "hwdec_interop":self.prop("hwdec-interop"),
            "copy_back":hwdec.as_str().filter(|s| s.ends_with("-copy")).map(|_| true),
            "audio":ao, "audio_device":self.prop("audio-device"),
            "audio_sink":self.audio_sink.as_deref().filter(|_| ao == "alsa"),
            "output_channels":self.prop("audio-out-params")["hr-channels"],
            "output_rate":self.prop("audio-out-params")["samplerate"],
            "audio_codec":audio["codec"], "audio_channels":audio["audio-channels"],
            "audio_external":audio["external"], "buffer_percent":self.prop("cache-buffering-state"),
            "buffer_seconds":self.prop("demuxer-cache-duration"),
            "buffer":self.prop("demuxer-cache-duration").as_f64().map(|n| format!("{n:.1} s buffered")),
            "cache_status":self.active.as_ref().and_then(|play| play.load["cache_status"].as_str()),
            "preview":self.tv.preview_label(), "scenes":self.tv.scene_positions(),
            "scene_window_end":self.tv.scene_window_end(),
        });
        if let Some(ready) = self.tv.capture_ready() {
            player["scene_capture_ready"] = Value::Bool(ready);
        }
        player
    }

    async fn publish(&mut self, tx: &mpsc::Sender<Value>) -> bool {
        let player = self.player();
        if player == self.last {
            return true;
        }
        self.last = player.clone();
        self.last_publish = Instant::now();
        tx.send(json!({"generation":self.generation,"event":"state","player":player}))
            .await
            .is_ok()
    }

    async fn fail(&mut self, error: &str, tx: &mpsc::Sender<Value>) {
        self.software_after_stop |= self
            .active
            .take()
            .is_some_and(|active| active.software_recovery);
        self.holding = false;
        self.drained_audio = false;
        self.status = "error";
        self.clear_track_props();
        self.tv.reset_track();
        let _ = self.publish(tx).await;
        let mut event = json!({"generation":self.generation,"event":"error","error":error});
        if error == LIVE_VIDEO_LIMIT_ERROR {
            event["oversized"] = json!(true);
        }
        let _ = tx.send(event).await;
    }

    fn reset_output(&mut self) {
        if self.holding {
            self.status = "idle";
        }
        self.holding = false;
        self.drained_audio = false;
        self.props.clear();
        self.audio_sink = None;
        self.gl_renderer = None;
        self.gpu = false;
        self.tv.detach();
        if let Some(active) = &mut self.active {
            active.loaded = false;
            active.restarted = false;
            active.picture = false;
            active.preroll = None;
            active.playback_probe = None;
            if let Some(seek) = active.seek.take() {
                active.pending_seek.get_or_insert(seek.target);
            }
            active.position = active.resume_position();
            active.start_at = None;
            active.seeking = false;
        }
    }

    async fn recover_decoder(&mut self, tx: &mpsc::Sender<Value>) {
        if let Some(active) = self.active.as_mut().filter(|active| !active.audio_only()) {
            active.software_recovery = true;
            if let Some(target) = active.seek_destination() {
                let _ = tx
                    .send(json!({"event":"seek_recovery","generation":active.generation,"position":target}))
                    .await;
            }
        } else {
            // A stop can time out after the controller has discarded its load.
            // Don't immediately reopen the suspect decoder on the next play.
            self.software_after_stop = true;
        }
    }

    async fn watch_start_at(&mut self, mpv: &Mpv, tx: &mpsc::Sender<Value>) -> io::Result<()> {
        let Some(active) = self.active.as_ref() else {
            return Ok(());
        };
        let Some(start) = active.start_at.as_ref().filter(|start| {
            start.watched
                && start
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
        }) else {
            return Ok(());
        };
        let retry = !active.software_recovery && active.load["settings"]["hwdec"] != false;
        let (waiting_for, error) = if start.require_video {
            ("decoded video", "Playback could not decode a video frame")
        } else {
            (
                "playback-restart",
                "Playback could not reach the requested start position",
            )
        };
        eprintln!(
            "LineUp: mpv pid={:?} generation={} start={:.3} timed out waiting for {waiting_for}; software_retry={retry}",
            mpv.child.id(),
            active.generation,
            start.target,
        );
        if retry {
            self.recover_decoder(tx).await;
        } else {
            self.fail(error, tx).await;
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "mpv start-position watchdog",
        ))
    }

    async fn process_lost(&mut self, output: &Output, exhausted: bool, tx: &mpsc::Sender<Value>) {
        self.reset_output();
        // Recover the display if possible, but do not reconnect background
        // camera audio after losing the core.
        if self.active.as_ref().is_some_and(Active::snapshot_audio) {
            self.fail("Live audio player stopped", tx).await;
        } else if exhausted && (*output != Output::Headless || self.active.is_some()) {
            // An unsuccessful headless warm-up isn't a playback failure.
            self.fail(
                "mpv is unavailable after three attempts; check installation and output permissions",
                tx,
            )
            .await;
        }
    }

    async fn load(&mut self, mpv: &mut Mpv, tx: &mpsc::Sender<Value>) -> io::Result<()> {
        if self.active.is_none() {
            return Ok(());
        }
        let (device, preferred) = self.audio_route(mpv);
        let same_device = !mpv.set_audio_route(device, preferred).await?;
        mpv.audio_fallback = if preferred {
            AudioFallback::Preferred(None)
        } else {
            AudioFallback::Off
        };
        self.clear_track_props();
        let active = self.active.as_mut().expect("loading an active file");
        if !active.audio_only() && std::mem::take(&mut self.software_after_stop) {
            active.software_recovery = true;
        }
        if let Some(target) = active.pending_seek.take().or(active.reopen_at) {
            active.position = target;
            if active.reopen_at.is_some() {
                active.reopen_at = Some(target);
            }
        }
        let display_video = mpv.output != Output::Headless && !active.audio_only();
        // Both replacement and stop clear the old playlist. The demux opener
        // lives independently and mpv can still adopt it for an exact URL.
        mpv.staged = None;
        let Some(mut command) = active.command(&mpv.output, &self.view["device"]) else {
            mpv.stop().await?;
            self.fail("No playable media track was supplied", tx).await;
            return Ok(());
        };
        mpv.watch_decoder_release(if active.reopen_at.is_some() {
            "seek"
        } else {
            "replace"
        });
        let drm_video = display_video && matches!(mpv.output, Output::Drm { .. });
        let require_video = drm_video && !active.live() && active.expects_external_audio(mpv);
        let requested_stateful = command[4]["hwdec"] == crate::hardware::V4L2_H264_CANDIDATES;
        active.start_at =
            (drm_video && (require_video || active.position > 0.0)).then_some(StartAt {
                target: active.position,
                deadline: None,
                watched: require_video || requested_stateful || active.software_recovery,
                require_video,
            });
        let preserve_audio =
            std::mem::take(&mut self.drained_audio) && active.warmed_split_start() && same_device;
        mpv.set_volume(self.volume).await?;
        active.audio_handoff = if preserve_audio {
            command[4]["gapless-audio"] = json!("weak");
            AudioHandoff::Retained
        } else {
            AudioHandoff::None
        };
        active.audio_clock_since = None;
        active.forced_mp4 = command[4]["demuxer-lavf-format"] == "mov";
        active.playback_probe = None;
        active.entry = None;
        active.refresh = None;
        active.diagnostics_refresh = None;
        active.started = false;
        active.loaded = false;
        active.keep_open = display_video && !active.live();
        active.native_prefetch = command[4]["keep-open"] == "always";
        active.pause_at_load = active.paused || active.keep_open;
        active.preroll = active.keep_open.then_some(Preroll::Waiting);
        active.limited_preroll_cache =
            !active.fully_cached() && command[4]["cache-secs"] == LOW_CONTENTION_CACHE_SECS;
        active.tracks_checked = false;
        active.restarted = false;
        if active.reopen_at.is_some() {
            self.holding |= active.picture;
        }
        active.picture = false;
        active.seek = None;
        active.seeking = false;
        active.eof_probe = None;
        active.played_position = false;
        active.subtitles = subtitles::Subtitles::default();
        if !active.keep_open {
            self.holding = false;
        }
        if display_video {
            // The persistent mpv keeps its OSD across files. Clear full-screen
            // artwork and shades before it can blend them into the first frame.
            self.tv.clear_overlays(mpv).await?;
        }
        if preserve_audio {
            // Non-gapless EOF means mpv has finished sending the old samples.
            // Keep the PCM running through the replacement, including its
            // remaining hardware-buffered tail.
            mpv.set("gapless-audio", json!("weak")).await?;
        }
        active.loading_since = Instant::now();
        let external_audio = active.startup.is_some() && active.expects_external_audio(mpv);
        if let Some(trace) = &mut active.startup {
            trace.mpv_load(active.loading_since, active.position, external_audio);
        }
        active.request = mpv.send(command).await?;
        if active.preroll.is_some() && mpv.window_requested.is_none() {
            self.tv
                .prepare_video_overlay(
                    &self.view,
                    self.queue
                        .as_deref()
                        .and_then(Value::as_array)
                        .map_or(&[], Vec::as_slice),
                    &active.load["item"],
                    !active.paused,
                    mpv,
                )
                .await?;
        }
        Ok(())
    }

    fn update_property(&mut self, name: &'static str, data: &Value) {
        // Some live formats report a duration or seekability for their sliding
        // window. Neither those values nor their playhead belong in our timeline.
        if matches!(name, "time-pos" | "duration" | "seeking" | "seekable")
            && self.active.as_ref().is_some_and(Active::live)
        {
            return;
        }
        if matches!(
            name,
            "current-vo"
                | "current-gpu-context"
                | "osd-dimensions"
                | "vo-configured"
                | "force-window"
                | "audio-device"
        ) || self.active.as_ref().is_some_and(|a| a.started)
        {
            if name == "time-pos" {
                if let (Some(a), Some(position)) = (&mut self.active, data.as_f64()) {
                    a.position = position.max(0.0);
                    a.played_position = true;
                }
            }
            if matches!(name, "paused-for-cache" | "seeking" | "core-idle") && data == true {
                self.tv.interrupt();
            }
            self.props.insert(name, data.clone());
        }
    }

    async fn ended(
        &mut self,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
        retained: bool,
    ) -> io::Result<()> {
        let active = self.active.as_ref().expect("active media at EOF");
        if active.live() {
            let error = if active.restarted {
                "Live stream disconnected"
            } else {
                "Live stream ended before playback started"
            };
            self.fail(error, tx).await;
            return Ok(());
        }
        let short = active.played_position
            && self.prop("duration").as_f64().is_some_and(|duration| {
                (duration - active.position) > (duration * 0.02).clamp(2.0, 5.0)
            });
        if !active.loaded || short {
            if retained {
                mpv.stop().await?;
            }
            self.fail("Media ended before playback completed", tx).await;
            return Ok(());
        }
        let generation = active.generation;
        self.holding = retained && active.picture;
        self.drained_audio = self.holding
            && matches!(mpv.output, Output::Drm { .. })
            && crate::library::youtube(&active.load["item"])
            && self.prop("current-ao") == "alsa"
            && !self.track("audio").is_null();
        if retained && !self.holding {
            // A source that did not actually present video has nothing to hold.
            mpv.stop().await?;
        }
        self.active = None;
        self.status = if self.holding { "loading" } else { "idle" };
        self.clear_track_props();
        self.tv.reset_track();
        let _ = tx
            .send(json!({"generation":generation,"event":"end"}))
            .await;
        Ok(())
    }

    async fn advance_playback(
        &mut self,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        let now = Instant::now();
        if self
            .active
            .as_ref()
            .and_then(Active::live_start_deadline)
            .is_some_and(|t| t <= now)
        {
            mpv.stop().await?;
            self.fail("Timed out waiting for live media from the source", tx)
                .await;
            return Ok(());
        }
        if let Some(seek) = self.active.as_mut().and_then(|active| active.seek.as_mut())
            && matches!(seek.phase, SeekPhase::Queued(deadline) if deadline <= now)
        {
            seek.phase = SeekPhase::Probe(mpv.send(json!(["get_property", "seeking"])).await?);
        }
        let Some(active) = self.active.as_ref().filter(|a| a.keep_open) else {
            self.finish_startup();
            return Ok(());
        };
        let video = self.track("video");
        let video = !video.is_null() && video["albumart"] != true;
        let audio = !self.track("audio").is_null();
        // mpv can keep the VO configured for an old picture, while video-params
        // can report container dimensions. In 0.42 video-dec-params has a
        // format only once this file's decoder wrapper has seen a frame.
        let frame = !active.picture
            && video
            && self.prop("vo-configured") == true
            && self.prop("video-dec-params")["pixelformat"].is_string();
        let buffering = self.prop("paused-for-cache") == true;
        let eof = self.prop("eof-reached") == true;
        let mpv_seeking = self.prop("seeking") == true;
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        let seeking = mpv_seeking || active.seeking_in_file();
        if active.tracks_checked && active.restarted && !seeking && frame {
            active.start_at = None;
            active.reopen_at = None;
            active.picture = true;
            self.holding = false;
        }
        let seeking = seeking || active.reopen_at.is_some();
        if let Some(preroll) = active.preroll
            && active.tracks_checked
            && !active.awaiting_start_frame()
        {
            if !video && audio {
                // The input was advertised as video but mpv selected audio only.
                mpv.set("keep-open", json!("no")).await?;
                active.keep_open = false;
                active.preroll = None;
                active.start_at = None;
                self.holding = false;
            } else if let Preroll::Leading(deadline) = preroll
                && !seeking
                && !buffering
                && (!audio || now >= deadline)
            {
                active.preroll = None;
            }
            if active.preroll.is_none() {
                if active.audio_handoff != AudioHandoff::None {
                    // Weak is only for selecting a compatible output. Before
                    // playback, restore drain-at-EOF for this track too.
                    mpv.set("gapless-audio", json!("no")).await?;
                    active.audio_handoff = AudioHandoff::None;
                }
                if !active.paused && (!eof || !active.keep_open) {
                    active.resume(mpv).await?;
                }
            }
        }
        if active.keep_open
            && active.loaded
            && active.restarted
            && !active.paused
            && active.preroll.is_none()
            && !seeking
            && eof
        {
            self.ended(mpv, tx, true).await?;
        }
        self.finish_startup();
        Ok(())
    }

    async fn tick(
        &mut self,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
        input_pending: bool,
    ) -> io::Result<()> {
        mpv.check_decoder_release()?;
        self.probe_audio_release(mpv).await?;
        self.watch_start_at(mpv, tx).await?;
        self.watch_playback(mpv).await?;
        if !input_pending
            && let Some(active) = self.active.as_mut().filter(|active| {
                active.loaded && active.restarted && active.diagnostics_refresh.is_none()
            })
        {
            // These are synchronous mpv core queries. Keep them out of the
            // first-frame path and behind any pending pause/seek/stop input.
            active.refresh_diagnostics(mpv).await?;
        }
        if self.active.is_none() {
            if input_pending {
                // Don't set up an idle surface or paint a stale menu ahead
                // of a queued load or output handoff.
                return Ok(());
            }
            // mpv can revert force-window to "no" if the previous DRM
            // owner is still releasing the display during a restart. A
            // successful IPC write alone doesn't mean a window exists.
            if self.prop("force-window") == false
                && self.prop("vo-configured") != true
                && mpv
                    .window_requested
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(2))
            {
                mpv.window_requested = None;
            }
            mpv.force_window().await?;
        }
        self.draw(mpv).await
    }

    async fn watch_playback(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        let playing = self.status() == "playing";
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        if !playing || !active.loaded || active.live() {
            active.playback_probe = None;
            return Ok(());
        }
        // Sample on the existing draw tick, not on every time-pos message.
        let now = Instant::now();
        match &mut active.playback_probe {
            Some(probe) if probe.position == active.position => {
                if now >= probe.deadline {
                    if probe.request.is_some() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    // A responsive core can be still; only a missing reply
                    // takes the bounded IPC recovery path.
                    probe.request = Some(mpv.send(json!(["get_property", "time-pos"])).await?);
                    probe.deadline = Instant::now() + PLAYBACK_STALL;
                }
            }
            probe => {
                *probe = Some(PlaybackProbe {
                    position: active.position,
                    deadline: now + PLAYBACK_STALL,
                    request: None,
                });
            }
        }
        Ok(())
    }

    async fn controls(
        &mut self,
        control: impl Into<Control>,
        mut mpv: Option<&mut Mpv>,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        let (command, startup) = match control.into() {
            Control::Command { value, startup } => (value, startup),
            Control::Photo(photo) => {
                self.tv.photo(photo);
                self.tv.set_photo_hold(&self.view["presentation"]);
                if let Some(mpv) = mpv {
                    self.draw(mpv).await?;
                }
                return Ok(());
            }
            Control::Still(frame) => {
                self.tv.set_still(Some(frame));
                return Ok(());
            }
            Control::AudioRelease(reply) => {
                self.audio_release = Some(AudioRelease { reply, probe: None });
                if let Some(mpv) = mpv {
                    self.probe_audio_release(mpv).await?;
                }
                return Ok(());
            }
            Control::View { state: view, queue } => {
                if view["player"]["live_still"] != "ready" {
                    self.tv.set_still(None);
                }
                if self.view["presentation"] != view["presentation"] {
                    // Pause the photo clock even if the display is temporarily
                    // unconfigured, or has been detached for standby.
                    self.tv.set_photo_hold(&view["presentation"]);
                }
                // The controller also sends snapshots for the regular playback
                // clock. Only TV interactions and presentation changes bypass
                // the draw timer; playback position/diagnostics stay periodic.
                let redraw = mpv
                    .as_ref()
                    .is_some_and(|mpv| mpv.output != Output::Headless)
                    && (["tv", "settings", "current", "base_url", "presentation"]
                        .into_iter()
                        .any(|field| self.view[field] != view[field])
                        || self.view["device"]["reason"] != view["device"]["reason"]
                        || (self.active.is_none()
                            && (self.view["client_count"] != view["client_count"]
                                || self.view["player"]["status"] != view["player"]["status"])));
                // Only audible presentation loads explicitly set silent=false.
                // Keep the file-local setting on a decoder restart as well.
                if let Some(boost) = view["settings"]["slideshow_audio_boost"].as_bool()
                    && let Some(active) = &mut self.active
                    && active.load["silent"] == false
                    && active.load["settings"]["slideshow_audio_boost"] != boost
                {
                    active.load["settings"]["slideshow_audio_boost"] = json!(boost);
                    if let Some(mpv) = &mut mpv {
                        mpv.set(
                            "file-local-options/af",
                            json!(if boost { SLIDESHOW_BOOST } else { "" }),
                        )
                        .await?;
                    }
                }
                let selection_changed = view["settings"]["audio_device"]
                    .as_str()
                    .is_some_and(|device| self.select_audio(device));
                let old_device = &self.view["device"];
                let new_device = &view["device"];
                let inventory_changed = old_device["audio_devices"] != new_device["audio_devices"];
                let preference_changed = self.device == "auto"
                    && inventory_changed
                    && crate::hardware::linux::preferred_hdmi(old_device)
                        != crate::hardware::linux::preferred_hdmi(new_device);
                if preference_changed {
                    self.failed_hdmi = None;
                }
                self.view = view;
                self.queue = queue;
                if let Some(mpv) = &mut mpv {
                    let mut route_changed = false;
                    if selection_changed || preference_changed {
                        let (device, preferred) = self.audio_route(mpv);
                        route_changed = mpv.set_audio_route(device, preferred).await?;
                    }
                    if route_changed {
                        self.audio_route_changed();
                    } else if inventory_changed && self.prop("current-ao") == "alsa" {
                        self.observe_pcm(mpv);
                    }
                }
                if redraw && let Some(mpv) = mpv {
                    self.draw(mpv).await?;
                }
                return Ok(());
            }
        };
        match command["op"].as_str().unwrap_or_default() {
            "stage" => {
                if let Some(mpv) = mpv.filter(|mpv| mpv.prefetch_guard)
                    && let Some(active) = self.active.as_ref()
                    && command["generation"].as_u64() == Some(active.generation)
                    && active.picture
                    && active.keep_open
                    && active.native_prefetch
                    && active.preroll.is_none()
                    && !active.paused
                    && !self.seeking()
                    && command["warmed"] == true
                    // A nonzero start is primed by the cache at its seek
                    // segment; mpv's speculative reads still start at zero.
                    && seconds(&command["start"]) == 0.0
                    && let Some(video) = prepared_split_video(&command)
                    && active.load["video"] != video
                {
                    mpv.stage(active.generation, video).await?;
                }
            }
            "unstage" => {
                if let Some(mpv) = mpv.as_mut()
                    && mpv.staged.as_ref().is_some_and(|(generation, _)| {
                        command["generation"].as_u64() == Some(*generation)
                    })
                {
                    mpv.unstage().await?;
                }
            }
            "load" => {
                if command["silent"] == false {
                    // A fresh audible presentation clip follows an audio
                    // handoff. Don't reuse another file's failed HDMI attempt.
                    self.failed_hdmi = None;
                }
                let mut active = Active::new(command);
                active.startup = startup;
                if let Some(trace) = &mut active.startup {
                    trace.begin_player();
                }
                active.paused = active.load["paused"].as_bool().unwrap_or(false);
                self.generation = active.generation;
                self.last = Value::Null;
                self.volume = volume(&active.load["settings"]["volume"], self.volume);
                if let Some(device) = active.load["settings"]["audio_device"].as_str() {
                    self.select_audio(device);
                }
                self.active = Some(active);
                self.clear_track_props();
                self.tv.reset_track();
                let _ = self.publish(tx).await;
                if let Some(mpv) = &mut mpv {
                    self.load(mpv, tx).await?;
                }
            }
            "transition" | "stop" => {
                if let Some(generation) = command["generation"].as_u64() {
                    self.generation = generation;
                }
                let transition = command["op"] == "transition";
                if !transition {
                    self.failed_hdmi = None;
                }
                let prepared_title = self.tv.has_prepared_title();
                // Only finite video can keep its frame across a selection.
                // A retired live connection must close while the next source opens.
                let had_picture =
                    self.holding || self.active.as_ref().is_some_and(|a| a.picture && !a.live());
                self.holding = transition && had_picture && mpv.is_some();
                self.drained_audio &= self.holding;
                self.active = None;
                self.status = if self.holding { "loading" } else { "idle" };
                self.clear_track_props();
                self.tv.reset_track();
                if let Some(mpv) = &mut mpv {
                    if self.holding {
                        mpv.set("pause", json!(true)).await?;
                        self.tv.clear_overlays(mpv).await?;
                    } else {
                        if prepared_title {
                            // A canceled cold load must not leave its queued
                            // title on the idle surface or its replacement.
                            self.tv.clear_overlays(mpv).await?;
                        }
                        mpv.staged = None;
                        mpv.stop().await?;
                    }
                }
                if !transition {
                    let _ = self.publish(tx).await;
                }
            }
            "pause" => {
                if let (Some(active), Some(paused)) =
                    (&mut self.active, command["paused"].as_bool())
                    && active.paused != paused
                    && (paused || !active.live())
                {
                    // For live media the controller resumes via a fresh load;
                    // unpausing this connection would show a stale packet queue.
                    active.paused = paused;
                    if paused {
                        self.tv.interrupt();
                    }
                    if let Some(mpv) = mpv {
                        if active.loaded && active.preroll.is_none() {
                            if paused {
                                mpv.set("pause", json!(true)).await?;
                            } else {
                                active.resume(mpv).await?;
                            }
                        }
                        self.advance_playback(mpv, tx).await?;
                        self.draw(mpv).await?;
                    }
                    let _ = self.publish(tx).await;
                }
            }
            "subtitle" => {
                if command["generation"].as_u64() != Some(self.generation) {
                    return Ok(());
                }
                let id = command["id"].as_str().unwrap_or_default();
                let Some(active) = self.active.as_mut().filter(|active| active.loaded) else {
                    subtitles::report(tx, self.generation, id, "Video is not loaded").await;
                    return Ok(());
                };
                let Some(mpv) = mpv.filter(|mpv| {
                    mpv.output != Output::Headless
                        && !active.audio_only()
                        && !active.live()
                        && crate::library::youtube(&active.load["item"])
                }) else {
                    subtitles::report(
                        tx,
                        self.generation,
                        id,
                        "Subtitles require YouTube video playback",
                    )
                    .await;
                    return Ok(());
                };
                active
                    .subtitles
                    .select(&command, mpv, self.generation, tx)
                    .await?;
            }
            "seek" => {
                // Stateful V4L2 can return pre-seek frames even for muxed A/V.
                // Reopen at the target to flush both hardware and mpv queues.
                let stateful_v4l2 = stateful_v4l2(self.prop("hwdec-current"));
                if let Some(target) = self.seek_target(&command)
                    && let Some(active) = &mut self.active
                {
                    self.tv.seek(target);
                    if command["reopen"] == true {
                        // run is retiring the old process. Keep the source lease and
                        // exact target while it releases the display and PCM.
                        active.pending_seek = None;
                        active.reopen_at = Some(target);
                        active.position = target;
                    } else if let Some(mpv) = mpv.filter(|_| active.loaded) {
                        if stateful_v4l2 || active.reopen_at.is_some() {
                            if crate::startup::enabled() && stateful_v4l2 {
                                eprintln!(
                                    "lineup_profile mpv_decoder_seek generation={} pid={:?} target={target:.3} event=replace",
                                    active.generation,
                                    mpv.child.id()
                                );
                            }
                            active.reopen_at = Some(target);
                            self.load(mpv, tx).await?;
                        } else {
                            active.seek(mpv, target).await?;
                        }
                    } else {
                        active.pending_seek = Some(target);
                    }
                    let _ = self.publish(tx).await;
                }
            }
            "volume" => {
                self.volume = volume(&command["volume"], self.volume);
                if let Some(mpv) = &mut mpv {
                    mpv.set_volume(self.volume).await?;
                }
            }
            _ => (),
        }
        Ok(())
    }

    async fn draw(&mut self, mpv: &mut Mpv) -> io::Result<()> {
        let osd = self.prop("osd-dimensions");
        let dims = (
            osd["w"].as_u64().unwrap_or(0) as u32,
            osd["h"].as_u64().unwrap_or(0) as u32,
        );
        let aspect = osd["aspect"].as_f64();
        if mpv.output == Output::Headless {
            self.tv.detach();
            return Ok(());
        }
        if self.prop("vo-configured") != true || dims.0 == 0 || dims.1 == 0 {
            // The VO may disappear between files, but mpv still owns the
            // overlays. Keep the shadow state so the next load can clear them.
            return self.tv.stop_photo_updates(mpv).await;
        }
        let status = self.status();
        let seekable = self.prop("seekable") == true;
        let duration = seconds(self.prop("duration"));
        let settled = status == "playing";
        let sample = settled
            && seekable
            && duration > 0.0
            && (self
                .active
                .as_ref()
                .and_then(|a| a.load["audio"].as_str())
                .is_some_and(|path| Path::new(path).is_absolute())
                || self.prop("demuxer-cache-state/eof-cached") == true
                || self
                    .prop("demuxer-cache-duration")
                    .as_f64()
                    .is_some_and(|n| n >= 3.0));
        let video = self.video_presentation();
        let fps = self.frame_rate(self.track("video"));
        let active = self.active.as_ref();
        let props = &self.props;
        self.tv
            .update(
                &self.view,
                self.queue
                    .as_deref()
                    .and_then(Value::as_array)
                    .map_or(&[], Vec::as_slice),
                active,
                tv::Playback {
                    status,
                    video,
                    duration,
                    volume: self.volume,
                    sample,
                    gpu: self.gpu
                        && matches!(self.prop("current-vo").as_str(), Some("gpu" | "gpu-next")),
                    settled,
                },
                tv::Display::new(dims, aspect),
                mpv,
                || {
                    tv::StreamInfo::for_playback(
                        active,
                        video,
                        props,
                        fps,
                        Language::from_settings(&self.view["settings"]),
                    )
                },
            )
            .await
    }
}

fn volume(value: &Value, fallback: f64) -> f64 {
    value.as_f64().unwrap_or(fallback).clamp(0.0, 100.0)
}

fn gl_path(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if [
        "llvmpipe",
        "softpipe",
        "swrast",
        "software rasterizer",
        "mesa x11",
    ]
    .iter()
    .any(|key| lower.contains(key))
    {
        "software"
    } else if [
        "v3d", "vc4", "intel", "radeon", "nvidia", "adreno", "mali", "apple",
    ]
    .iter()
    .any(|key| lower.contains(key))
    {
        "gpu"
    } else {
        "unknown"
    }
}

fn renderer(
    vo: Option<&str>,
    context: Option<&str>,
    gl: Option<&str>,
    drm_yu12: bool,
) -> (Cow<'static, str>, &'static str) {
    match vo {
        None | Some("null") => ("No active display output".into(), "none"),
        Some("drm") if drm_yu12 => ("DRM YUV plane · adaptive OSD".into(), "mixed"),
        Some(name @ ("drm" | "wlshm" | "x11")) => (format!("Software · {name}").into(), "software"),
        Some(vo) => {
            let name = gl.unwrap_or("unknown renderer");
            (
                format!("{name} · {vo}/{}", context.unwrap_or("unknown context")).into(),
                gl_path(name),
            )
        }
    }
}

pub(crate) struct ScreenRequest {
    pub(crate) preview: bool,
    pub(crate) reply: tokio::sync::oneshot::Sender<anyhow::Result<Vec<u8>>>,
}

struct ScreenJob {
    pid: u32,
    output: Output,
    dir: PathBuf,
    request: ScreenRequest,
}

// Keep the large readback and encoder allocations on just one worker. On
// small glibc systems each additional allocator arena can retain 14 MiB.
fn screen_worker(
    output: &Output,
    reading_display: Arc<AtomicBool>,
) -> io::Result<mpsc::Sender<ScreenJob>> {
    let yu12 = matches!(output, Output::Drm { yu12: true, .. });
    let (tx, mut rx) = mpsc::channel::<ScreenJob>(1);
    let handle = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("lineup-screen".into())
        .spawn(move || {
            // Linux nice is per thread. Never lower the priority of a pooled
            // runtime worker that may later service the player or audio stream.
            unsafe { libc::nice(12) };
            if yu12 {
                // DMA reads are paced separately. Let composition and JPEG use
                // idle cores instead of queuing behind every mpv scanout copy.
                // SAFETY: zero initializes the SCHED_IDLE priority and all musl
                // extension fields. If denied, nice still applies to this thread.
                unsafe {
                    let param = std::mem::zeroed::<libc::sched_param>();
                    libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
                }
            }
            while let Some(job) = rx.blocking_recv() {
                let ScreenRequest { preview, reply } = job.request;
                if reply.is_closed() {
                    continue;
                }
                if let Output::Drm {
                    device: Some(card), ..
                } = job.output
                {
                    // mpv cannot screenshot idle/audio windows. The real scanout
                    // also includes the TV overlays when no video file is open.
                    reading_display.store(true, Ordering::Relaxed);
                    let frame =
                        crate::scanout::capture(job.pid, Path::new(&card), &job.dir, preview);
                    reading_display.store(false, Ordering::Relaxed);
                    if reply.is_closed() {
                        continue;
                    }
                    match frame {
                        Ok(frame) => {
                            let start = crate::startup::enabled().then(Instant::now);
                            let result = capture::jpeg(&frame, preview);
                            if let Some(start) = start {
                                eprintln!(
                                    "lineup_profile screen preview={preview} jpeg_us={}",
                                    start.elapsed().as_micros()
                                );
                            }
                            let _ = reply.send(result);
                            continue;
                        }
                        Err(error) if preview && error.is::<crate::scanout::FrameChanged>() => {
                            // Yield to the display rather than taking an expensive
                            // full screenshot in mpv during navigation.
                            let _ = reply.send(Err(error));
                            continue;
                        }
                        Err(error) => eprintln!("LineUp DRM capture unavailable: {error:#}"),
                    }
                }
                let _ = reply.send(handle.block_on(capture::window(&job.dir.join("ipc"))));
            }
        })?;
    Ok(tx)
}

pub(crate) async fn run(
    mut rx: mpsc::Receiver<Control>,
    tx: mpsc::Sender<Value>,
    runtime: PathBuf,
    cache: Cache,
    mut captures: mpsc::Receiver<ScreenRequest>,
) {
    let mut worker = None;
    let exe = crate::hardware::linux::mpv_command();
    let mut session = Session::new(runtime.clone(), exe.clone(), cache);
    let mut process: Option<Mpv> = None;
    let mut starting = None;
    let mut retirement = Retirement::default();
    let mut hdmi_plan = None;
    let mut benchmark_handoff = None;
    let mut attempts = 0;
    let mut retry_at = Instant::now();
    let mut enabled = false;
    let mut output = Output::Headless;
    let mut hdmi = hdmi::Watchdog::default();
    let mut stalled_ipc_until = None;
    let mut tick = time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        if process.is_none()
            && starting.is_none()
            && retirement.started.is_none()
            && enabled
            && attempts < ATTEMPTS
            && Instant::now() >= retry_at
            && !hdmi.blocks(&output)
        {
            let exe = &exe;
            let runtime = &runtime;
            let output = output.clone();
            starting = Some(Box::pin(async move {
                // Keep processing controls during dynamic linking and IPC
                // setup. Only the currently requested output/media gets the
                // process when it becomes ready.
                let mut retirement = Retirement::default();
                let result = Mpv::start(exe, runtime, output.clone(), &mut retirement).await;
                (output, result, retirement)
            }));
        }
        let wake_at = process.as_ref().and_then(|_| session.wake_at());
        let photo_at = process
            .as_ref()
            .filter(|_| stalled_ipc_until.is_none())
            .and_then(|_| session.tv.photo_update_at());
        let result = tokio::select! {
            Some(request) = captures.recv() => {
                if stalled_ipc_until.is_none()
                    && let Some(mpv) = process.as_ref().filter(|m| m.output != Output::Headless)
                    && let Some(pid) = mpv.child.id()
                {
                    let job = ScreenJob {
                        pid, output: mpv.output.clone(), dir: mpv.dir.path().to_owned(), request
                    };
                    let sender = match &worker {
                        Some(sender) => sender,
                        None => match screen_worker(&mpv.output, session.tv.reading_display.clone()) {
                            Ok(sender) => worker.insert(sender),
                            Err(err) => {
                                let _ = job.request.reply.send(Err(err.into()));
                                continue;
                            }
                        },
                    };
                    if let Err(error) = sender.try_send(job) {
                        let _ = error.into_inner().request.reply.send(Err(anyhow::anyhow!("TV capture unavailable")));
                    }
                } else {
                    let _ = request.reply.send(Err(anyhow::anyhow!("No active LineUp display")));
                }
                Ok(())
            }
            command = rx.recv() => {
                let Some(command) = command else { break };
                if let Control::View { state, .. } = &command {
                    let handoff = state["benchmark_handoff"].as_u64();
                    if handoff != benchmark_handoff.map(|(token, _)| token) {
                        benchmark_handoff = handoff.map(|token| (token, false));
                    }
                    if let Some(next) = output.changed(&state["device"]) {
                        worker = None;
                        output = next;
                        hdmi.output_changed(&output);
                        hdmi_plan = None;
                        stalled_ipc_until = None;
                        if let Some(mpv) = process.take() { retirement.retire(mpv, "output-change"); }
                        session.reset_output();
                        attempts = 0;
                        retry_at = Instant::now();
                    }
                    // Warm headless mpv during resolution, but not while waiting
                    // for tools or an audio output, or when playback is idle.
                    let needed = handoff.is_none()
                        && (output != Output::Headless
                            || session.active.is_some()
                            || state["loading"] == true);
                    if needed && !enabled && attempts != 0 {
                        attempts = 0;
                        retry_at = Instant::now();
                    }
                    enabled = needed;
                } else if let Control::Command { value, .. } = &command && value["op"] == "load" {
                    enabled = true;
                    if (output == Output::Headless && session.active.is_none())
                        || (process.is_none() && attempts >= ATTEMPTS)
                    {
                        // Failures before the source arrived don't spend its retries.
                        attempts = 0;
                        retry_at = Instant::now();
                    }
                } else if let Control::Command { value, .. } = &command && value["op"] == "seek"
                    && value["reopen"] == true
                    && let Some(target) = session.seek_target(value)
                {
                    if session.active.as_ref().is_some_and(|active| {
                        active.software_recovery && active.reopen_at == Some(target)
                    }) {
                        // The release timer and transport timer may expire together.
                        continue;
                    }
                    // The controller couldn't confirm synchronized progress.
                    // Retire through IPC first, then wait for actual output release.
                    if let Some(mpv) = process.take() {
                        stalled_ipc_until = None;
                        if mpv.stateful
                            || mpv.decoder_release.is_some()
                            || session.active.as_ref().is_some_and(|active| {
                                active.reopen_at.is_some()
                                    && active.start_at.as_ref().is_some_and(|start| start.watched)
                            })
                        {
                            session.recover_decoder(&tx).await;
                        }
                        retirement.retire(mpv, "seek-watchdog");
                        session.reset_output();
                        attempts = 0;
                        retry_at = Instant::now();
                    }
                }
                let mpv = process.as_mut().filter(|_| stalled_ipc_until.is_none());
                session.controls(command, mpv, &tx).await
            }
            line = async {
                match &mut process {
                    Some(mpv) if stalled_ipc_until.is_none() => mpv.reader.next_line().await,
                    _ => std::future::pending().await,
                }
            } => {
                match line {
                    Ok(Some(line)) => {
                        if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                            let mpv = process.as_mut().expect("IPC reader is active");
                            match session.tv.photo_reply(&msg) {
                                Some(true) => session.draw(mpv).await,
                                Some(false) => Ok(()),
                                None if msg["event"] == "property-change"
                                    && msg["name"] == "vo-configured"
                                    && msg["data"] != true =>
                                {
                                    // Native pans have no movement timer to notice a lost VO.
                                    match session.tv.photo_vo_lost(mpv).await {
                                        Ok(()) => session.event(&msg, mpv, &tx).await,
                                        Err(err) => Err(err),
                                    }
                                }
                                None => session.event(&msg, mpv, &tx).await,
                            }
                        } else { Ok(()) }
                    }
                    Ok(None) => Err(io::ErrorKind::BrokenPipe.into()),
                    Err(err) => Err(err),
                }
            }
            _ = async {
                if stalled_ipc_until.is_none() && let Some(deadline) = wake_at {
                    time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(mpv) = &mut process {
                    session.advance_playback(mpv, &tx).await
                } else { Ok(()) }
            }
            _ = async {
                if let Some(deadline) = photo_at {
                    time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                session.tv.animate_photo(
                    Instant::now(),
                    process.as_mut().expect("photo update needs mpv"),
                ).await
            }
            released = retirement.released() => {
                if released && let Some(plan) = hdmi_plan.take() {
                    hdmi.recover(plan);
                }
                Ok(())
            }
            startup = async {
                match &mut starting {
                    Some(start) => start.await,
                    None => std::future::pending().await,
                }
            }, if rx.is_empty() => {
                starting = None;
                let (started_output, result, failed_start_retirement) = startup;
                retirement = failed_start_retirement;
                if !enabled || output != started_output {
                    if let Ok(mpv) = result {
                        retirement.retire(mpv, "superseded-start");
                    }
                    Ok(())
                } else {
                    match result {
                        Ok(mut mpv) => {
                            session.drm_yu12 = matches!(mpv.output, Output::Drm { yu12: true, .. });
                            let result = if session.active.is_some() {
                                session.load(&mut mpv, &tx).await
                            } else if rx.is_empty() && session.view["loading"] != true {
                                mpv.force_window().await
                            } else {
                                Ok(())
                            };
                            process = Some(mpv);
                            result
                        }
                        Err(err) => Err(err),
                    }
                }
            }
            _ = tick.tick() => {
                let plan = process.as_ref()
                    .and_then(|mpv| hdmi.check(mpv, stalled_ipc_until.is_none()));
                if let Some(plan) = plan {
                    retirement.retire(process.take().expect("HDMI probe belongs to mpv"), "hdmi-stall");
                    hdmi_plan = Some(plan);
                    stalled_ipc_until = None;
                    session.process_lost(&output, false, &tx).await;
                    attempts = 0;
                    retry_at = Instant::now();
                    Ok(())
                } else if !enabled && session.active.is_none() {
                    if let Some(mpv) = process.take() { retirement.retire(mpv, "idle"); }
                    stalled_ipc_until = None;
                    Ok(())
                } else if let Some(mpv) = &mut process {
                    if let Some(deadline) = stalled_ipc_until {
                        if Instant::now() >= deadline || !hdmi.pending(mpv) {
                            Err(io::ErrorKind::TimedOut.into())
                        } else { Ok(()) }
                    } else {
                        if mpv.started.elapsed() >= Duration::from_secs(30) { attempts = 0; }
                        session.tick(mpv, &tx, !rx.is_empty()).await
                    }
                } else {
                    if retirement.expired() && session.active.is_some() {
                        session.fail(OUTPUT_BUSY_ERROR, &tx).await;
                    }
                    Ok(())
                }
            }
            _ = tx.closed() => break,
        };
        if tx.is_closed() {
            break;
        }
        if let Err(error) = result {
            if error.kind() == io::ErrorKind::TimedOut
                && stalled_ipc_until.is_none()
                && process
                    .as_ref()
                    .is_some_and(|mpv| mpv.decoder_release.is_none() && hdmi.pending(mpv))
            {
                // A full IPC socket can be a symptom of the VC4 stall. Let
                // the in-flight kernel probe decide before killing its owner.
                stalled_ipc_until = Some(Instant::now() + Duration::from_secs(2));
            } else {
                stalled_ipc_until = None;
                if let Some(mpv) = process.take() {
                    let cause = if mpv.decoder_release.is_some() {
                        session.recover_decoder(&tx).await;
                        "decoder-release"
                    } else if error.kind() == io::ErrorKind::TimedOut {
                        "ipc-timeout"
                    } else {
                        "ipc-loss"
                    };
                    retirement.retire(mpv, cause);
                }
                attempts += 1;
                let exhausted = attempts >= ATTEMPTS;
                session.process_lost(&output, exhausted, &tx).await;
                if !exhausted {
                    retry_at = Instant::now() + Duration::from_millis(250 << (attempts - 1));
                }
            }
        }
        if process.is_none() && retirement.started.is_none() {
            // A child still starting cannot open audio until it is handed a
            // file; the earlier stop has already cleared the active file.
            session.audio_released();
        }
        if let Some((token, sent)) = &mut benchmark_handoff
            && !*sent
            && process.is_none()
            && starting.is_none()
            && retirement.started.is_none()
            && !hdmi.recovering()
        {
            *sent = true;
            let _ = tx
                .send(json!({"event":"output_released","token":token}))
                .await;
        }
        if session.active.is_some()
            && session.last_publish.elapsed() >= Duration::from_millis(250)
            && !session.publish(&tx).await
        {
            break;
        }
    }
    drop(worker);
    if let Some(mut mpv) = process {
        mpv.shutdown().await;
    } else if let Some(start) = starting
        && let (_, Ok(mut mpv), _) = start.await
    {
        mpv.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn loads_external_audio_with_scoped_options() {
        let load = Active::new(
            json!({"video":"https://v.example/test", "audio":"https://a.example/t:1",
            "start":14.25,"headers":{"X-Valid":"a,b", "X-Invalid":"a\r\nb"}}),
        );
        let command = load.command(&Output::X11, &Value::Null).unwrap();
        assert_eq!(command[0], "loadfile");
        assert_eq!(command[3], -1);
        assert_eq!(command[4]["audio-files-append"], "https://a.example/t:1");
        assert_eq!(command[4]["http-header-fields"], "X-Valid: a\\,b");
        assert_eq!(command[4]["start"], "14.25");
        assert_eq!(command[4]["pause"], "yes");
        assert_eq!(command[4]["keep-open"], "yes");
        let headless = load.command(&Output::Headless, &Value::Null).unwrap();
        assert_eq!(headless[1], "https://a.example/t:1");
        assert_eq!(headless[4]["vid"], "no");
        assert_eq!(headless[4]["pause"], "no");
        assert!(headless[4].get("keep-open").is_none());
        assert!(headless[4].get("audio-files-append").is_none());
    }

    #[test]
    fn only_a_verified_warmed_split_load_bypasses_container_detection() {
        let load = |video_mime, audio_mime, start, warmed| {
            Active::new(json!({
                "video":"video", "audio":"audio", "video_mime":video_mime,
                "audio_mime":audio_mime, "warmed":warmed, "start":start
            }))
        };

        for (mime, audio_demuxer) in [("audio/mp4", "lavf"), ("audio/webm", "mkv")] {
            for (start, warmed) in [(0.0, true), (27.668, false)] {
                let active = load(Some("video/mp4"), Some(mime), start, warmed);
                let video = active.command(&Output::X11, &Value::Null).unwrap();
                assert_eq!(video[4]["demuxer-lavf-format"], "mov");
                assert_eq!(video[4]["audio-demuxer"], audio_demuxer);
                assert_eq!(
                    video[4]["start"],
                    if warmed { Value::Null } else { json!("27.668") }
                );
                let headless = active.command(&Output::Headless, &Value::Null).unwrap();
                assert!(headless[4]["demuxer-lavf-format"].is_null());
                assert!(headless[4]["audio-demuxer"].is_null());
            }
        }

        let mut retargeted = load(Some("video/mp4"), Some("audio/webm"), 2.0, false);
        retargeted.position = 3.0;
        let mut reopened = load(Some("video/mp4"), Some("audio/webm"), 2.0, false);
        reopened.reopen_at = Some(2.0);
        let mut retried = load(Some("video/mp4"), Some("audio/webm"), 2.0, false);
        retried.request = 10;
        for active in [
            load(Some("video/mp4"), None, 0.0, true),
            load(Some("video/mp4"), Some("audio/mp4"), 0.0, false),
            load(None, Some("audio/webm"), 2.0, false),
            load(Some("video/mp4"), None, 2.0, false),
            load(Some("video/mp4"), Some("audio/ogg"), 2.0, false),
            retargeted,
            reopened,
            retried,
        ] {
            let video = active.command(&Output::X11, &Value::Null).unwrap();
            assert!(video[4]["demuxer-lavf-format"].is_null());
            assert!(video[4]["audio-demuxer"].is_null());
        }
    }

    #[test]
    fn zero_offset_load_uses_the_natural_start() {
        let start = Active::new(json!({"audio":"https://a.example/stream", "start":0.0}));
        for output in [Output::Headless, Output::X11] {
            let command = start.command(&output, &Value::Null).unwrap();
            assert!(command[4].get("start").is_none());
            assert!(command[4].get("keep-open").is_none());
            assert_eq!(command[4]["pause"], "no");
        }
    }

    #[test]
    fn drm_hotplug_updates_mode_and_drops_it_without_confirmed_hardware() {
        let mut device = json!({
            "display": true,
            "output": "drm",
            "drm_device": "/dev/dri/card0",
            "drm_connector": "HDMI-A-1",
            "drm_mode": "1920x1080@60",
            "render_devices": [
                {"status":"accessible", "driver":"../../../bus/platform/drivers/vc4-drm"}
            ],
            "video_devices": [
                {"status":"accessible", "driver":"bcm2835-codec", "coded_inputs":[
                    {"api":"stateful", "fourcc":"H264"}
                ]}
            ]
        });
        let output = Output::Headless.changed(&device).unwrap();
        assert!(matches!(
            &output,
            Output::Drm { optimized: true, mode: Some(mode), .. } if mode == "1920x1080@60"
        ));

        device["drm_mode"] = Value::Null;
        let output = output.changed(&device).unwrap();
        assert!(matches!(
            &output,
            Output::Drm {
                optimized: true,
                mode: None,
                yu12: false,
                ..
            }
        ));

        device["drm_yu12"] = json!(true);
        let output = output.changed(&device).unwrap();
        assert!(matches!(&output, Output::Drm { yu12: true, .. }));

        device["drm_mode"] = json!("1920x1080@60");
        device["video_devices"][0]["coded_inputs"][0]["api"] = json!("stateless");
        let output = output.changed(&device).unwrap();
        assert!(matches!(
            output,
            Output::Drm {
                optimized: false,
                mode: None,
                yu12: false,
                ..
            }
        ));
    }

    #[test]
    fn v4l2_copy_requires_a_verified_tier_and_hardware_permission() {
        let mut load = Active::new(json!({
            "video":"test.mp4","video_codec":"h264","video_width":1280,
            "video_height":720,"video_fps":30,"settings":{"hwdec":true}
        }));
        let mut device = json!({
            "video_devices":[{"status":"accessible","coded_inputs":[
                {"api":"stateless","name":"h264","fourcc":"S264"},
                {"api":"stateful","name":"h264","fourcc":"AVC1"},
                {"api":"stateful","name":"vp9","fourcc":"VP90"}
            ]}],
            "tests":[
                {"name":"h264","width":1280,"height":720,"fps":30,"status":"passed","hwdec":"v4l2m2m-copy"}
            ]
        });
        assert!(!crate::hardware::needs_h264_check(&device));
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "auto-safe"
        );

        device["video_devices"][0]["coded_inputs"][1]["fourcc"] = json!("H264");
        assert!(!crate::hardware::needs_h264_check(&device));
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "h264_v4l2m2m-v4l2m2m-copy,auto-safe"
        );
        device["tests"][0]["hwdec"] = Value::Null;
        assert!(crate::hardware::needs_h264_check(&device));
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "auto-safe"
        );
        device["tests"] = json!([
            {"name":"h264","width":1920,"height":1080,"fps":30,"status":"failed","hwdec":"v4l2m2m-copy"}
        ]);
        device["h264_verified"] = json!(true);
        assert!(!crate::hardware::needs_h264_check(&device));
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "h264_v4l2m2m-v4l2m2m-copy,auto-safe"
        );

        for (width, height, fps) in [
            (Some(1280), 721, 30.0),
            (Some(1281), 720, 30.0),
            (Some(1280), 720, 30.01),
            (None, 720, 30.0),
            (Some(1280), 720, 0.0),
        ] {
            load.load["video_width"] = json!(width);
            load.load["video_height"] = json!(height);
            load.load["video_fps"] = json!(fps);
            assert_eq!(
                load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
                "auto-safe"
            );
        }
        load.load["video_fps"] = json!(29.97);
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "h264_v4l2m2m-v4l2m2m-copy,auto-safe"
        );
        device["tests"][0]["height"] = json!(720);
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "auto-safe"
        );
        device["tests"] = json!([]);
        assert_eq!(
            load.command(&Output::Headless, &device).unwrap()[4]["hwdec"],
            "no"
        );
        load.load["settings"]["hwdec"] = json!(false);
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "no"
        );

        load.load["settings"]["hwdec"] = json!(true);
        device["video_devices"][0]["status"] = json!("permission denied");
        assert_eq!(
            load.command(&Output::X11, &device).unwrap()[4]["hwdec"],
            "auto-safe"
        );
    }

    fn v4l2_queue_device() -> Value {
        json!({
            "model": "Raspberry Pi 3 Model B Plus Rev 1.3",
            "display": true,
            "output": "drm",
            "drm_yu12": true,
            "render_devices":[{"status":"accessible","driver":"vc4-drm"}],
            "video_devices":[{"status":"accessible","driver":"bcm2835-codec","coded_inputs":[
                {"api":"stateful","fourcc":"H264"}
            ]}],
            "tests":[
                {"name":"h264","width":1920,"height":1080,"fps":60,"status":"passed","hwdec":"v4l2m2m-copy"}
            ]
        })
    }

    #[test]
    fn v4l2_color_workaround_requires_an_unambiguous_broadcom_decoder() {
        let mut device = v4l2_queue_device();
        let output = Output::Headless.changed(&device).unwrap();
        let mut load = Active::new(json!({
            "video":"test.mp4","video_codec":"h264",
            "video_width":1920,"video_height":1080,"video_fps":30
        }));
        let option = |load: &Active, output: &Output, device: &Value| {
            load.command(output, device).unwrap()[4]["hwdec-v4l2-bcm2835-color"].clone()
        };

        assert_eq!(option(&load, &output, &device), "yes");
        assert!(option(&load, &Output::X11, &device).is_null());
        load.software_recovery = true;
        assert!(option(&load, &output, &device).is_null());
        load.software_recovery = false;

        device["video_devices"].as_array_mut().unwrap().push(json!({
            "status":"accessible","driver":"other-codec",
            "coded_inputs":[{"api":"stateful","fourcc":"H264"}]
        }));
        assert!(option(&load, &output, &device).is_null());
    }

    #[test]
    fn frame_queue_requires_high_rate_hd_and_the_bcm_yu12_path() {
        let mut device = v4l2_queue_device();
        let v4l2 = crate::hardware::V4L2_H264_CANDIDATES;
        for (width, height, fps) in [(1920, 1080, 60.0), (1920, 800, 59.94)] {
            assert!(v4l2_frame_queue(&device, v4l2, width, height, fps));
        }
        for (width, height, fps) in [
            (1280, 720, 60.0),
            (1920, 1080, 30.0),
            (1921, 1080, 60.0),
            (1920, 1081, 60.0),
            (1920, 1080, 60.01),
            (1920, 1080, f64::NAN),
        ] {
            assert!(!v4l2_frame_queue(&device, v4l2, width, height, fps));
        }
        for hwdec in ["no", "auto-safe", "v4l2m2m-copy"] {
            assert!(!v4l2_frame_queue(&device, hwdec, 1920, 1080, 60.0));
        }
        device["drm_yu12"] = json!(false);
        assert!(!v4l2_frame_queue(&device, v4l2, 1920, 1080, 60.0));
        device["drm_yu12"] = json!(true);
        device["video_devices"][0]["driver"] = json!("other-codec");
        assert!(!v4l2_frame_queue(&device, v4l2, 1920, 1080, 60.0));
    }

    #[test]
    fn load_scopes_the_bounded_queue_to_verified_displayed_h264() {
        let mut device = v4l2_queue_device();
        let output = Output::Headless.changed(&device).unwrap();
        let mut load = Active::new(json!({
            "video":"test.mp4","audio":"test.m4a","video_codec":"avc1.64002a",
            "video_width":1920,"video_height":1080,"video_fps":60,
            "settings":{"hwdec":true}
        }));
        let command = load.command(&output, &device).unwrap();
        assert_eq!(command[0], "loadfile");
        assert_eq!(command[4]["pause"], "yes");
        assert_eq!(command[4]["vd-queue-enable"], "yes");
        assert_eq!(command[4]["vd-queue-max-samples"], "6");
        assert_eq!(command[4]["vd-queue-max-bytes"], "24MiB");
        assert!(command[4]["vd-lavc-o"].is_null());

        load.load["video_fps"] = json!(24.0);
        let command = load.command(&output, &device).unwrap();
        assert!(command[4]["vd-queue-enable"].is_null());
        load.load["video_fps"] = json!(60.0);

        let no_queue = |load: &Active, output: &Output, device: &Value| {
            let command = load.command(output, device).unwrap();
            for key in [
                "vd-queue-enable",
                "vd-queue-max-samples",
                "vd-queue-max-bytes",
            ] {
                assert!(command[4].get(key).is_none());
            }
        };

        no_queue(&load, &Output::Headless, &device);
        no_queue(&load, &Output::Wayland, &device);
        no_queue(&load, &Output::X11, &device);
        load.load["settings"]["hwdec"] = json!(false);
        no_queue(&load, &output, &device);
        load.load["settings"]["hwdec"] = json!(true);
        load.load["video_fps"] = json!(30);
        no_queue(&load, &output, &device);
        load.load["video_fps"] = json!(60);
        load.load["video_codec"] = json!("vp09.00.41.08");
        no_queue(&load, &output, &device);
        load.load["video_codec"] = json!("h264");
        let audio = Active::new(json!({"audio":"test.m4a"}));
        no_queue(&audio, &output, &device);
        device["tests"] = json!([]);
        no_queue(&load, &output, &device);
    }

    #[test]
    fn slideshow_audio_boost_never_changes_music_or_unmutes_silent_clips() {
        let mut load = json!({"video":"clip.mp4","settings":{"slideshow_audio_boost":true}});
        let options = |load: &Value| {
            let cmd = Active::new(load.clone())
                .command(&Output::X11, &Value::Null)
                .unwrap();
            cmd[4].clone()
        };
        assert!(options(&load).get("af").is_none());
        load["silent"] = json!(true);
        assert_eq!(options(&load)["aid"], "no");
        assert!(options(&load).get("af").is_none());
        load["silent"] = json!(false);
        assert!(options(&load)["af"].is_string());
        load["settings"]["slideshow_audio_boost"] = json!(false);
        assert!(options(&load).get("af").is_none());
    }

    #[test]
    fn verified_local_video_keeps_the_drm_decoder_queue_when_resumed() {
        let mut device = v4l2_queue_device();
        let output = Output::Headless.changed(&device).unwrap();
        let mut load = json!({
            "item":{"local":true},"video":"/samples/local.mp4","video_codec":"h264",
            "video_width":1920,"video_height":1080,"video_fps":59.94,
            "settings":{"hwdec":true}
        });
        for start in [0.0, 12.25] {
            load["start"] = json!(start);
            let command = Active::new(load.clone()).command(&output, &device).unwrap();
            assert_eq!(command[1], "/samples/local.mp4");
            assert_eq!(command[4]["hwdec"], crate::hardware::V4L2_H264_CANDIDATES);
            assert_eq!(command[4]["vd-queue-enable"], "yes");
            assert_eq!(command[4]["access-references"], "no");
            if start == 0.0 {
                assert!(command[4]["start"].is_null());
            } else {
                assert_eq!(command[4]["start"], "12.25");
            }
        }

        for (field, value, hwdec) in [
            ("video_codec", json!("vp9"), "auto-safe"),
            ("video_codec", Value::Null, "auto-safe"),
            ("video_fps", Value::Null, "auto-safe"),
            ("video_fps", json!(60.01), "auto-safe"),
            ("settings", json!({"hwdec":false}), "no"),
        ] {
            let mut other = load.clone();
            other[field] = value;
            let command = Active::new(other).command(&output, &device).unwrap();
            assert_eq!(command[4]["hwdec"], hwdec, "{field}");
            assert!(command[4]["vd-queue-enable"].is_null(), "{field}");
        }
        device["tests"][0]["status"] = json!("failed");
        let command = Active::new(load).command(&output, &device).unwrap();
        assert_eq!(command[4]["hwdec"], "auto-safe");
        assert!(command[4]["vd-queue-enable"].is_null());
    }

    #[test]
    fn warmed_low_rate_broadcom_video_runs_ahead_only_on_its_initial_play() {
        let device = v4l2_queue_device();
        let output = Output::Headless.changed(&device).unwrap();
        let mut active = Active::new(json!({
            "video":"test.mp4","audio":"test.m4a","video_codec":"avc1.640028",
            "video_width":1280,"video_height":720,"video_fps":24,"warmed":true
        }));
        let frames = |active: &Active, output: &Output, device: &Value| {
            active.command(output, device).unwrap()[4]["vd-queue-max-samples"].clone()
        };
        assert_eq!(frames(&active, &output, &device), "2");
        assert!(frames(&active, &Output::Headless, &device).is_null());
        assert!(frames(&active, &Output::X11, &device).is_null());

        active.load["warmed"] = json!(false);
        assert!(frames(&active, &output, &device).is_null());
        active.load["cache_status"] = json!("cached");
        assert_eq!(frames(&active, &output, &device), "2");

        active.position = 2.0;
        assert!(frames(&active, &output, &device).is_null());
        active.position = 0.0;
        active.request = 10;
        assert!(frames(&active, &output, &device).is_null());
        active.request = 0;
        active.software_recovery = true;
        assert!(frames(&active, &output, &device).is_null());
    }

    #[test]
    fn renderer_reports_the_active_output() {
        assert_eq!(
            renderer(Some("gpu"), Some("drm"), Some("llvmpipe (LLVM 21)"), false).1,
            "software"
        );
        assert_eq!(renderer(Some("gpu"), Some("drm"), None, false).1, "unknown");
        assert_eq!(renderer(Some("drm"), None, None, false).1, "software");
        let (name, path) = renderer(Some("drm"), None, None, true);
        assert_eq!(name, "DRM YUV plane · adaptive OSD");
        assert_eq!(path, "mixed");
        assert_eq!(
            renderer(Some("gpu"), Some("drm"), Some("VC4 V3D 2.1"), true).1,
            "gpu"
        );
    }

    async fn read_mpv_commands(lines: &mut Lines<BufReader<UnixStream>>, count: u64) -> Vec<Value> {
        time::timeout(Duration::from_secs(1), async {
            let mut commands = Vec::new();
            for _ in 0..count {
                let line = lines.next_line().await.unwrap().unwrap();
                let mut request: Value = serde_json::from_str(&line).unwrap();
                commands.push(request["command"].take());
            }
            commands
        })
        .await
        .unwrap()
    }

    fn fake_mpv(runtime: &Path) -> (Mpv, Lines<BufReader<UnixStream>>) {
        fake_mpv_with_child(
            runtime,
            Command::new("true").kill_on_drop(true).spawn().unwrap(),
        )
    }

    fn fake_mpv_with_child(runtime: &Path, child: Child) -> (Mpv, Lines<BufReader<UnixStream>>) {
        let (ipc, peer) = UnixStream::pair().unwrap();
        let (reader, writer) = ipc.into_split();
        let mpv = Mpv {
            child,
            dir: tempfile::tempdir_in(runtime).unwrap(),
            reader: BufReader::new(reader).lines(),
            writer,
            started: Instant::now(),
            output: Output::X11,
            serial: 0,
            audio_device: "auto".into(),
            audio_fallback: AudioFallback::Off,
            null_audio: false,
            volume: 100.0,
            prefetch_guard: false,
            staged: None,
            entry: None,
            stateful: false,
            decoder_release: None,
            window_requested: Some(Instant::now()),
        };
        (mpv, BufReader::new(peer).lines())
    }

    fn child_waiting_for_quit() -> (Child, tokio::process::ChildStdin) {
        let mut child = Command::new("sh")
            .args(["-c", "read -r command && [ \"$command\" = quit ]"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        (child, stdin)
    }

    #[tokio::test]
    async fn shutdown_requests_quit_and_reaps_the_released_player() {
        let runtime = tempfile::tempdir().unwrap();
        let (child, mut stdin) = child_waiting_for_quit();
        let (mut mpv, mut lines) = fake_mpv_with_child(runtime.path(), child);
        tokio::join!(mpv.shutdown(), async {
            assert_eq!(read_mpv_commands(&mut lines, 1).await, [json!(["quit"])]);
            stdin.write_all(b"quit\n").await.unwrap();
        });
        assert!(mpv.child.id().is_none());
        assert!(mpv.child.try_wait().unwrap().unwrap().success());
    }

    #[tokio::test]
    async fn shutdown_kills_and_reaps_an_unresponsive_player() {
        let runtime = tempfile::tempdir().unwrap();
        let (child, _stdin) = child_waiting_for_quit();
        let (mut mpv, _peer) = fake_mpv_with_child(runtime.path(), child);
        time::timeout(Duration::from_secs(5), mpv.shutdown())
            .await
            .expect("shutdown must not wait indefinitely for IPC or child exit");
        assert!(mpv.child.id().is_none());
        assert_eq!(
            mpv.child.try_wait().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
    }

    #[tokio::test]
    async fn output_handoff_waits_for_child_exit_after_quit() {
        let runtime = tempfile::tempdir().unwrap();
        let (child, mut stdin) = child_waiting_for_quit();
        let (mpv, mut lines) = fake_mpv_with_child(runtime.path(), child);
        let mut retirement = Retirement::default();
        retirement.retire(mpv, "test");
        assert_eq!(read_mpv_commands(&mut lines, 1).await, [json!(["quit"])]);
        assert!(
            time::timeout(Duration::ZERO, retirement.released())
                .await
                .is_err()
        );
        stdin.write_all(b"quit\n").await.unwrap();
        assert!(
            time::timeout(Duration::from_secs(1), retirement.released())
                .await
                .unwrap()
        );
    }

    async fn test_cache(runtime: &Path) -> Cache {
        Cache::open(runtime.join("cache")).await.unwrap()
    }

    #[tokio::test]
    async fn player_fps_belongs_to_the_selected_video() {
        let runtime = tempfile::tempdir().unwrap();
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut active = Active::new(json!({"video":"test.mp4","video_fps":25.0}));
        active.loaded = true;
        active.tracks_checked = true;
        session.active = Some(active);
        session.props.insert(
            "track-list",
            json!([{"type":"video","selected":true,"demux-fps":59.94}]),
        );
        session.props.insert("container-fps", json!(23.976));
        assert_eq!(session.player()["fps"], 23.976);

        session.props.insert("container-fps", json!(0.0));
        assert_eq!(session.player()["fps"], 59.94);

        session
            .props
            .insert("track-list", json!([{"type":"video","selected":true}]));
        session.props.insert("estimated-vf-fps", json!(29.97));
        assert_eq!(session.player()["fps"], 25.0);
        session.active.as_mut().unwrap().load["video_fps"] = Value::Null;
        assert_eq!(session.player()["fps"], 30.0);
        session.props.insert("estimated-vf-fps", json!(30.01));
        assert_eq!(session.player()["fps"], 30.0);

        session.props.insert(
            "track-list",
            json!([{"type":"video","selected":false}, {"type":"audio","selected":true}]),
        );
        assert!(session.player()["fps"].is_null());
        session.props.insert(
            "track-list",
            json!([{"type":"video","selected":true,"albumart":true}]),
        );
        assert!(session.player()["fps"].is_null());
    }

    #[tokio::test]
    async fn headless_startup_failure_is_not_reported_before_media_arrives() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                Control::View {
                    state: json!({"loading":true}),
                    queue: None,
                },
                None,
                &tx,
            )
            .await
            .unwrap();
        session.process_lost(&Output::Headless, true, &tx).await;
        assert!(rx.try_recv().is_err());

        session
            .controls(
                json!({"op":"load","generation":7,"audio":"test.wav"}),
                None,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap()["player"]["status"], "loading");
        session.process_lost(&Output::Headless, true, &tx).await;
        assert_eq!(rx.try_recv().unwrap()["player"]["status"], "error");
        let failure = rx.try_recv().unwrap();
        assert_eq!(failure["event"], "error");
        assert_eq!(failure["generation"], 7);
    }

    #[tokio::test]
    async fn seeking_to_zero_during_media_load_still_seeks_explicitly() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(4);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load","audio":"test.wav","start":4.0}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert_eq!(commands.last().unwrap()[4]["start"], "4");
        session
            .controls(json!({"op":"seek","position":0.0}), Some(&mut mpv), &tx)
            .await
            .unwrap();

        let request = mpv.serial;
        for message in [
            json!({"request_id":request,"data":{"playlist_entry_id":1}}),
            json!({"event":"start-file","playlist_entry_id":1}),
            json!({"event":"file-loaded"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        let commands = read_mpv_commands(&mut ipc, mpv.serial - request).await;
        assert_eq!(commands.last().unwrap(), &json!(["set", "time-pos", "0"]));
    }

    #[tokio::test]
    async fn tv_interactions_redraw_without_a_tick_but_clock_views_do_not() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(4);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut active = Active::new(json!({"video":"test.mp4", "item":{"title":"Current video"}}));
        active.loaded = true;
        active.restarted = true;
        session.active = Some(active);
        session.props.insert("duration", json!(60.0));
        session.props.insert("vo-configured", json!(true));
        session
            .props
            .insert("osd-dimensions", json!({"w":1280,"h":720}));
        session
            .props
            .insert("track-list", json!([{"type":"video", "selected":true}]));

        let queue = Arc::new(json!([{"key":"queued","title":"A different queued video"}]));
        let display = |state: &Value| Control::View {
            state: state.clone(),
            queue: Some(queue.clone()),
        };
        let mut view = json!({
            "settings":{"reduced_motion":true},
            "tv":{"visible":true,"interacting":true,"focus":-1,"control":"toggle"},
            "player":{"status":"playing","position":0.0}
        });
        session
            .controls(display(&view), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let shown = read_mpv_commands(&mut ipc, mpv.serial).await;
        let title_overlay = shown
            .iter()
            .find(|command| {
                command["data"]
                    .as_str()
                    .is_some_and(|ass| ass.contains("Current video"))
            })
            .unwrap();

        for (paused, action, status) in [(true, "}Play", "paused"), (false, "}Pause", "playing")] {
            let before = mpv.serial;
            session
                .controls(json!({"op":"pause","paused":paused}), Some(&mut mpv), &tx)
                .await
                .unwrap();
            let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
            assert!(commands.iter().any(|command| {
                command["data"]
                    .as_str()
                    .is_some_and(|ass| ass.lines().any(|line| line.ends_with(action)))
            }));
            assert_eq!(rx.try_recv().unwrap()["player"]["status"], status);
        }

        let before = mpv.serial;
        session.active.as_mut().unwrap().position = 30.0;
        view["player"]["position"] = json!(30.0);
        session
            .controls(display(&view), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            mpv.serial, before,
            "clock-only views leave progress to the timer"
        );

        view["tv"]["focus"] = json!(0);
        session
            .controls(display(&view), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let focused = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert!(focused.iter().any(|command| {
            command["data"]
                .as_str()
                .is_some_and(|ass| ass.contains("A different queued video"))
        }));

        view["tv"]["interacting"] = json!(false);
        view["tv"]["visible"] = json!(false);
        let before = mpv.serial;
        session
            .controls(display(&view), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let hidden = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert!(hidden.iter().any(|command| {
            command["id"] == title_overlay["id"] && command["format"] == "none"
        }));
    }

    fn property(name: &str, data: Value) -> Value {
        let id = observed_properties().position(|prop| prop == name).unwrap() + 1;
        json!({"event":"property-change", "id":id, "data":data})
    }

    const TEST_HDMI: &str = "alsa/plughw:CARD=vc4hdmi,DEV=0";
    const TEST_HEADPHONES: &str = "alsa/plughw:CARD=Headphones,DEV=0";

    fn audio_test_device() -> Value {
        json!({"display":false,"audio_devices":[
            {"id":TEST_HEADPHONES,"name":"Headphones","node":"/dev/snd/pcmC0D0p",
             "status":"available (not opened)"},
            {"id":TEST_HDMI,"name":"HDMI TV","node":"/dev/snd/pcmC1D0p",
             "status":"available (not opened)","hdmi_state":"connected"}
        ]})
    }

    fn audio_test_view(device: &Value, selection: &str) -> Control {
        Control::View {
            state: json!({"device":device,"settings":{"audio_device":selection}}),
            queue: None,
        }
    }

    #[test]
    fn audio_sink_requires_ownership_by_the_player_or_one_of_its_threads() {
        let procfs = tempfile::tempdir().unwrap();
        let devices = audio_test_device();
        for (card, owner) in [(0, 29), (1, 42)] {
            let pcm = procfs.path().join(format!("asound/card{card}/pcm0p/sub0"));
            std::fs::create_dir_all(&pcm).unwrap();
            std::fs::write(
                pcm.join("status"),
                format!("state: RUNNING\nowner_pid   : {owner}\n"),
            )
            .unwrap();
        }
        let devices = &devices["audio_devices"];
        assert_eq!(active_pcm(procfs.path(), 41, devices), None);
        std::fs::create_dir_all(procfs.path().join("41/task/42")).unwrap();
        assert_eq!(
            active_pcm(procfs.path(), 41, devices),
            Some(("HDMI TV", true))
        );
        assert_eq!(
            active_pcm(procfs.path(), 29, devices),
            Some(("Headphones", true))
        );
    }

    #[tokio::test]
    async fn audio_handoff_waits_for_mpv_to_finish_stopping() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Headless;
        session
            .controls(
                json!({"op":"load","audio":"song.m4a","paused":true}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;

        let (release, mut released) = oneshot::channel();
        session
            .controls(json!({"op":"stop"}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        session
            .controls(Control::AudioRelease(release), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 2).await,
            [json!(["stop"]), json!(["get_property", "idle-active"])]
        );
        let first = mpv.serial;
        session
            .event(&json!({"request_id":first,"data":false}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );

        session
            .event(&json!({"event":"idle"}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await,
            [json!(["get_property", "idle-active"])]
        );
        let current = mpv.serial;
        session
            .event(&json!({"request_id":current,"data":true}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(released.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn audio_route_prefers_hdmi_on_start_and_output_restart() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut device = audio_test_device();
        session
            .controls(audio_test_view(&device, "auto"), None, &tx)
            .await
            .unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Headless;
        session
            .controls(
                json!({"op":"load","audio":"song.m4a","start":4.0}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert_eq!(
            commands[0],
            json!(["set_property", "audio-fallback-to-null", true])
        );
        assert_eq!(
            commands[1],
            json!(["set_property", "audio-device", TEST_HDMI])
        );
        assert_eq!(commands.last().unwrap()[0], "loadfile");
        assert!(session.player()["audio_sink"].is_null());

        session.reset_output();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        session.load(&mut mpv, &tx).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert_eq!(
            commands[1],
            json!(["set_property", "audio-device", TEST_HDMI])
        );
        assert_eq!(commands.last().unwrap()[4]["start"], "4");

        device["audio_devices"][1]["hdmi_state"] = json!("disconnected");
        let before = mpv.serial;
        session
            .controls(audio_test_view(&device, "auto"), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, mpv.serial - before).await,
            [
                json!(["set_property", "audio-fallback-to-null", false]),
                json!(["set_property", "audio-device", "auto"]),
            ]
        );
    }

    #[tokio::test]
    async fn audio_route_honors_manual_and_intentional_null_output() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let device = audio_test_device();
        session
            .controls(audio_test_view(&device, "auto"), None, &tx)
            .await
            .unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        session
            .controls(
                json!({"op":"load","audio":"song.m4a","settings":{"audio_device":TEST_HEADPHONES}}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert_eq!(
            commands[0],
            json!(["set_property", "audio-device", TEST_HEADPHONES])
        );
        let before = mpv.serial;
        session
            .controls(audio_test_view(&device, "auto"), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, mpv.serial - before).await,
            [
                json!(["set_property", "audio-fallback-to-null", true]),
                json!(["set_property", "audio-device", TEST_HDMI]),
            ]
        );

        let before = mpv.serial;
        session
            .controls(audio_test_view(&device, TEST_HDMI), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, mpv.serial - before).await,
            [
                json!(["set_property", "audio-fallback-to-null", false]),
                json!(["ao-reload"])
            ]
        );

        let before = mpv.serial;
        session
            .controls(json!({"op":"volume","volume":31}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, mpv.serial - before).await,
            [json!(["set_property", "volume", 31.0])]
        );
        assert_eq!(mpv.audio_device, TEST_HDMI);

        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.null_audio = true;
        session.load(&mut mpv, &tx).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert!(!commands.iter().any(|cmd| {
            matches!(
                cmd[1].as_str(),
                Some("audio-device" | "audio-fallback-to-null")
            )
        }));
        file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 1).await;
        let before = mpv.serial;
        session
            .event(&property("current-ao", json!("null")), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(mpv.serial, before);
        assert_eq!(session.player()["audio"], "null");
        assert!(session.player()["audio_sink"].is_null());
    }

    #[tokio::test]
    async fn audio_route_fallback_keeps_the_current_entry_and_sticks_across_handoffs() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.view["device"] = audio_test_device();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Headless;
        session
            .controls(
                json!({"op":"load","generation":1,"audio":"song.m4a","paused":true,"start":5.0}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 1).await;
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();

        let ao_null = property("current-ao", json!("null"));
        for observed in ["alsa", "null"] {
            let before = mpv.serial;
            for _ in 0..2 {
                session.event(&ao_null, &mut mpv, &tx).await.unwrap();
            }
            assert_eq!(mpv.serial, before + 1);
            assert_eq!(
                read_mpv_commands(&mut ipc, 1).await,
                [json!(["get_property", "current-ao"])]
            );
            let probe = mpv.serial;
            session
                .event(&json!({"request_id":probe,"data":observed}), &mut mpv, &tx)
                .await
                .unwrap();
            if observed == "alsa" {
                assert_eq!(mpv.serial, probe);
            } else {
                assert_eq!(
                    read_mpv_commands(&mut ipc, mpv.serial - probe).await,
                    [
                        json!(["set_property", "audio-fallback-to-null", false]),
                        json!(["set_property", "audio-device", "auto"]),
                    ]
                );
            }
        }
        assert_eq!(session.player()["position"], 5.0);
        assert_eq!(session.player()["status"], "paused");
        assert!(session.player()["audio_sink"].is_null());

        let before = mpv.serial;
        session
            .controls(
                json!({"op":"load","generation":2,"audio":"next.m4a"}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(mpv.serial, before + 1);
        assert_eq!(read_mpv_commands(&mut ipc, 1).await[0][0], "loadfile");

        // A muted clip leaves the failed route alone and never opens its
        // audio track. The next audible clip must try HDMI again.
        mpv.output = Output::X11;
        for silent in [true, false] {
            let before = mpv.serial;
            session
                .controls(
                    json!({"op":"load","generation":3,"video":"clip.mp4","silent":silent}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
            let load = commands.iter().find(|cmd| cmd[0] == "loadfile").unwrap();
            if silent {
                assert_eq!(load[4]["aid"], "no");
                assert_eq!(mpv.audio_device, "auto");
            } else {
                assert_ne!(load[4]["aid"], "no");
                assert!(commands.contains(&json!(["set_property", "audio-device", TEST_HDMI])));
            }
        }
    }

    #[tokio::test]
    async fn audio_route_reloads_at_the_playhead_once_if_mpv_ends_on_hdmi_failure() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.view["device"] = audio_test_device();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        session
            .controls(
                json!({"op":"load","generation":1,"audio":"song.m4a","paused":true}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 1).await;
        session
            .event(&property("time-pos", json!(7.5)), &mut mpv, &tx)
            .await
            .unwrap();
        let error = |entry| {
            json!({"event":"end-file","reason":"error","playlist_entry_id":entry,
                                    "file_error":"audio output initialization failed"})
        };
        let before = mpv.serial;
        session.event(&error(1), &mut mpv, &tx).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert_eq!(
            commands[0],
            json!(["set_property", "audio-fallback-to-null", false])
        );
        assert_eq!(commands[1], json!(["set_property", "audio-device", "auto"]));
        assert_eq!(commands[2][4]["start"], "7.5");
        assert_eq!(commands[2][4]["pause"], "yes");

        file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 2).await;
        let before = mpv.serial;
        session.event(&error(2), &mut mpv, &tx).await.unwrap();
        assert_eq!(mpv.serial, before);
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|event| { event["event"] == "error" && event["generation"] == 1 })
        );
    }

    async fn file_loaded(
        session: &mut Session,
        mpv: &mut Mpv,
        ipc: &mut Lines<BufReader<UnixStream>>,
        tx: &mpsc::Sender<Value>,
        generation: u64,
    ) -> u64 {
        let request = mpv.serial;
        for message in [
            json!({"request_id":request,"data":{"playlist_entry_id":generation}}),
            json!({"event":"start-file","playlist_entry_id":generation}),
            json!({"event":"file-loaded"}),
        ] {
            session.event(&message, mpv, tx).await.unwrap();
        }
        read_mpv_commands(ipc, mpv.serial - request).await;
        request
            + LOAD_PROPERTIES
                .iter()
                .position(|p| *p == "track-list")
                .unwrap() as u64
            + 1
    }

    #[tokio::test]
    async fn video_diagnostics_are_seeded_after_the_initial_restart() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.active = Some(Active::new(json!({"video":"test.mp4"})));
        session.load(&mut mpv, &tx).await.unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;

        let load = mpv.serial;
        for message in [
            json!({"request_id":load,"data":{"playlist_entry_id":1}}),
            json!({"event":"start-file","playlist_entry_id":1}),
            json!({"event":"file-loaded"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        let probes = read_mpv_commands(&mut ipc, mpv.serial - load).await;
        assert!(probes.contains(&json!(["get_property", "track-list"])));
        assert!(probes.contains(&json!(["get_property", "hwdec-current"])));
        assert!(!probes.contains(&json!(["get_property", "hwdec-interop"])));

        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        let after_restart = mpv.serial;
        session.tick(&mut mpv, &tx, true).await.unwrap();
        assert_eq!(mpv.serial, after_restart);
        session.tick(&mut mpv, &tx, false).await.unwrap();
        let probes = read_mpv_commands(&mut ipc, mpv.serial - after_restart).await;
        let interop = probes
            .iter()
            .position(|command| command == &json!(["get_property", "hwdec-interop"]))
            .unwrap() as u64;
        session
            .event(
                &json!({"request_id":after_restart + interop + 1,
                    "error":"success","data":"test-interop"}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(session.player()["hwdec_interop"], "test-interop");
    }

    #[tokio::test]
    async fn a_cold_stateful_start_that_cannot_restart_retries_in_software_at_its_target() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let output = Output::Drm {
            device: None,
            connector: None,
            optimized: false,
            mode: None,
            yu12: false,
        };
        mpv.output = output.clone();
        let (tx, _rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.active = Some(Active::new(json!({"video":"test.mp4","start":124.45})));
        session.load(&mut mpv, &tx).await.unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 7).await;
        session
            .event(
                &property("hwdec-current", json!("v4l2m2m-copy")),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        session
            .event(&property("time-pos", json!(0.54)), &mut mpv, &tx)
            .await
            .unwrap();
        let start = session.active.as_mut().unwrap().start_at.as_mut().unwrap();
        start.deadline = Some(Instant::now());

        assert_eq!(
            session.watch_start_at(&mpv, &tx).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        session.process_lost(&output, false, &tx).await;
        let (mut replacement, mut ipc) = fake_mpv(runtime.path());
        replacement.output = output;
        session.load(&mut replacement, &tx).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, replacement.serial).await;
        assert_eq!(commands.last().unwrap()[4]["start"], "124.45");
        assert_eq!(commands.last().unwrap()[4]["hwdec"], "no");
    }

    #[tokio::test]
    async fn split_drm_does_not_release_audio_until_the_new_decoder_outputs_video() {
        let runtime = tempfile::tempdir().unwrap();
        let output = Output::Drm {
            device: None,
            connector: None,
            optimized: true,
            mode: None,
            yu12: true,
        };
        for (start, selected, gets_frame) in [
            (0.0, true, true),
            (0.0, true, false),
            (124.45, false, false),
        ] {
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            mpv.output = output.clone();
            let (tx, _rx) = mpsc::channel(8);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );
            session.holding = true;
            session.props.insert("vo-configured", json!(true));
            session.props.insert(
                "video-dec-params",
                json!({"w":1920,"h":1080,"pixelformat":"yuv420p"}),
            );
            session.active = Some(Active::new(json!({
                "video":"video.mp4","audio":"audio.webm","start":start
            })));
            session.load(&mut mpv, &tx).await.unwrap();
            read_mpv_commands(&mut ipc, mpv.serial).await;
            let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 7).await;
            let before = mpv.serial;
            for message in [
                json!({"request_id":tracks,"error":"success","data":[
                    {"type":"video","selected":selected,"demux-w":1920,"demux-h":1080},
                    {"type":"audio","external":true,"selected":true}
                ]}),
                json!({"event":"playback-restart"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            *lead_deadline(&mut session) = Instant::now();
            session.advance_playback(&mut mpv, &tx).await.unwrap();
            assert_eq!(mpv.serial, before);
            assert_eq!(session.status(), "loading");
            assert!(matches!(
                session.video_presentation(),
                tv::Video::Loading { hint: false }
            ));
            assert!(session.wake_at().is_none());

            if gets_frame {
                session
                    .event(
                        &property(
                            "video-dec-params",
                            json!({"w":1920,"h":1080,"pixelformat":"yuv420p"}),
                        ),
                        &mut mpv,
                        &tx,
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    read_mpv_commands(&mut ipc, mpv.serial - before).await,
                    [json!(["set_property", "pause", false])]
                );
                assert!(matches!(session.video_presentation(), tv::Video::Ready));
            } else {
                let pending = session.active.as_mut().unwrap().start_at.as_mut().unwrap();
                assert!(pending.deadline.unwrap() <= Instant::now() + START_FRAME_GRACE);
                pending.deadline = Some(Instant::now());
                assert_eq!(
                    session.watch_start_at(&mpv, &tx).await.unwrap_err().kind(),
                    io::ErrorKind::TimedOut
                );
                session.process_lost(&output, false, &tx).await;
                let (mut replacement, mut ipc) = fake_mpv(runtime.path());
                replacement.output = output.clone();
                session.load(&mut replacement, &tx).await.unwrap();
                let commands = read_mpv_commands(&mut ipc, replacement.serial).await;
                let opts = &commands.last().unwrap()[4];
                assert_eq!(opts["hwdec"], "no");
                assert_eq!(
                    opts["start"],
                    if start == 0.0 {
                        Value::Null
                    } else {
                        json!("124.45")
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn stopping_a_paused_stateful_entry_requires_its_own_teardown_event() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut active = Active::new(json!({"video":"test.mp4"}));
        active.paused = true;
        active.entry = Some(7);
        session.active = Some(active);
        for event in [
            json!({"event":"start-file","playlist_entry_id":7}),
            property("hwdec-current", json!("v4l2m2m-copy")),
        ] {
            session.event(&event, &mut mpv, &tx).await.unwrap();
        }
        session
            .controls(json!({"op":"stop"}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(read_mpv_commands(&mut ipc, 1).await, [json!(["stop"])]);
        mpv.decoder_release.as_mut().unwrap().deadline = Instant::now();
        session
            .event(
                &json!({"event":"end-file","reason":"stop","playlist_entry_id":6}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            mpv.check_decoder_release().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        session
            .event(
                &json!({"event":"end-file","reason":"stop","playlist_entry_id":7}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert!(mpv.check_decoder_release().is_ok());
    }

    async fn video_tracks(
        session: &mut Session,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
        request: u64,
        audio: bool,
    ) {
        let mut tracks = vec![json!({"type":"video", "selected":true})];
        if audio {
            tracks.push(json!({"type":"audio", "selected":true}));
        }
        for message in [
            json!({"request_id":request,"error":"success","data":tracks}),
            property("vo-configured", json!(true)),
            property(
                "video-dec-params",
                json!({"w":1280,"pixelformat":"yuv420p"}),
            ),
        ] {
            session.event(&message, mpv, tx).await.unwrap();
        }
    }

    #[tokio::test]
    async fn transition_holds_the_picture_without_resuming_the_replaced_file() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let load = |generation| json!({"op":"load", "video":"clip.mp4", "generation":generation});
        session
            .controls(load(7), Some(&mut mpv), &tx)
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 7).await;
        video_tracks(&mut session, &mut mpv, &tx, tracks, false).await;
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["set_property", "pause", false])
        );
        assert_eq!(session.status(), "playing");

        session
            .controls(json!({"op":"transition"}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["set_property", "pause", true])
        );
        let before = mpv.serial;
        session
            .props
            .insert("osd-dimensions", json!({"w":1280, "h":720}));
        session.view = json!({"tv":{"dimmed":true}});
        session.draw(&mut mpv).await.unwrap();
        let overlays = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert!(!overlays.iter().any(|command| {
            command["name"] == "overlay-add" || command["format"] == "ass-events"
        }));

        let before = mpv.serial;
        session
            .controls(load(8), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let replacement = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert_eq!(replacement.last().unwrap()[4]["pause"], "yes");
        assert!(!replacement.iter().any(|command| {
            command == &json!(["set_property", "pause", false]) || command == &json!(["stop"])
        }));
        for stale in [
            property("eof-reached", json!(true)),
            json!({"event":"end-file", "playlist_entry_id":7,"reason":"eof"}),
        ] {
            session.event(&stale, &mut mpv, &tx).await.unwrap();
        }
        session
            .controls(json!({"op":"stop","generation":8}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(read_mpv_commands(&mut ipc, 1).await[0], json!(["stop"]));
        assert!(matches!(session.video_presentation(), tv::Video::None));
        while let Ok(event) = rx.try_recv() {
            assert_ne!(event["event"], "end");
        }
    }

    #[tokio::test]
    async fn eof_is_generation_scoped_and_truncation_releases_instead_of_advancing() {
        let runtime = tempfile::tempdir().unwrap();
        for (position, natural, observed) in
            [(0.3, true, true), (0.3, true, false), (5.0, false, true)]
        {
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            let (tx, mut rx) = mpsc::channel(16);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );
            session
                .controls(
                    json!({"op":"load","generation":42,"video":"test.mp4"}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            read_mpv_commands(&mut ipc, mpv.serial).await;
            let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 42).await;
            video_tracks(&mut session, &mut mpv, &tx, tracks, false).await;
            for message in [
                json!({"event":"playback-restart"}),
                property("duration", json!(if natural { 0.35 } else { 60.0 })),
                property("time-pos", json!(position)),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            read_mpv_commands(&mut ipc, 1).await;
            if !observed {
                session
                    .event(&property("pause", json!(true)), &mut mpv, &tx)
                    .await
                    .unwrap();
                assert_eq!(
                    read_mpv_commands(&mut ipc, 1).await[0],
                    json!(["get_property", "eof-reached"])
                );
            }
            let before = mpv.serial;
            let eof = property("eof-reached", json!(true));
            let first = if observed {
                eof.clone()
            } else {
                json!({"request_id":before,"error":"success","data":true})
            };
            for message in [
                first,
                eof,
                json!({"event":"end-file","reason":"eof","playlist_entry_id":42}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            let terminal = std::iter::from_fn(|| rx.try_recv().ok())
                .find(|event| matches!(event["event"].as_str(), Some("end" | "error")))
                .unwrap();
            assert_eq!(terminal["generation"], 42);
            assert!(rx.try_recv().is_err());
            if natural {
                assert_eq!(terminal["event"], "end");
                assert!(matches!(
                    session.video_presentation(),
                    tv::Video::Loading { .. }
                ));
                // Native EOF does not unload the file or send it through idle.
                assert_eq!(mpv.serial, before);
            } else {
                assert_eq!(terminal["event"], "error");
                assert_eq!(read_mpv_commands(&mut ipc, 1).await[0], json!(["stop"]));
                assert!(matches!(session.video_presentation(), tv::Video::None));
            }
        }
    }

    #[tokio::test]
    async fn stage_leaves_output_at_eof_until_the_exact_successor_is_authorized() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Drm {
            device: None,
            connector: None,
            optimized: true,
            mode: None,
            yu12: true,
        };
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load","generation":1,"video":"outgoing.mp4"}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let initial = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert_eq!(initial.last().unwrap()[4]["keep-open"], "always");
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 1).await;
        video_tracks(&mut session, &mut mpv, &tx, tracks, false).await;
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, 1).await;

        let video = "http://127.0.0.1:8800/media/new-video";
        let audio = "http://127.0.0.1:8800/media/new-audio";
        let mut next = json!({
            "op":"stage", "generation":1, "start":0.0, "warmed":true,
            "video":video, "audio":audio, "video_mime":"video/mp4", "audio_mime":"audio/webm"
        });
        let before = mpv.serial;
        session
            .controls(next.clone(), Some(&mut mpv), &tx)
            .await
            .unwrap();
        // An mpv build that could not install the unload guard must never
        // get a successor it might auto-play on a fatal error.
        assert_eq!(mpv.serial, before);
        session
            .event(
                &json!({"event":"property-change","id":PREFETCH_GUARD_ID,"data":true}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        next["start"] = json!(27.668);
        session
            .controls(next.clone(), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(mpv.serial, before);
        next["start"] = json!(0.0);
        session
            .controls(next.clone(), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await,
            [json!(["loadfile", video, "append"])]
        );

        let before = mpv.serial;
        for generation in [2, 1] {
            session
                .controls(
                    json!({"op":"unstage","generation":generation}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            assert_eq!(mpv.serial - before, u64::from(generation == 1));
        }
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await,
            [json!(["playlist-clear"])]
        );
        session
            .controls(next.clone(), Some(&mut mpv), &tx)
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, 1).await;
        let before = mpv.serial;
        session
            .event(&property("eof-reached", json!(true)), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(mpv.serial, before);
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| event["event"] == "end"));

        next["op"] = json!("load");
        next["generation"] = json!(2);
        // An intro skip determined after staging is still an exact file seek.
        next["start"] = json!(27.668);
        session.controls(next, Some(&mut mpv), &tx).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        let load = commands.last().unwrap();
        assert_eq!(load[1], video);
        assert_eq!(load[2], "replace");
        assert_eq!(load[4]["start"], "27.668");
        assert_eq!(load[4]["audio-files-append"], audio);
        assert!(load[4]["demuxer"].is_null());
    }

    #[tokio::test]
    async fn idle_photo_display_recovers_if_mpv_reverts_its_window_request() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.view = json!({"presentation":{"active":true,"layout":"pan"}});
        session.update_property("vo-configured", &json!(false));
        session.update_property("force-window", &json!(false));
        mpv.window_requested = Some(Instant::now() - Duration::from_secs(3));
        session.tick(&mut mpv, &tx, false).await.unwrap();
        session.tick(&mut mpv, &tx, false).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        let requests = commands
            .iter()
            .filter(|cmd| cmd[1] == "force-window")
            .collect::<Vec<_>>();
        assert_eq!(
            requests,
            [&json!(["set_property", "force-window", "immediate"])]
        );
    }

    #[tokio::test]
    async fn queued_cold_video_prepares_its_title_without_an_idle_window() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Drm {
            device: None,
            connector: None,
            optimized: true,
            mode: Some("1920x1080@59.94".into()),
            yu12: true,
        };
        mpv.window_requested = None;
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.tick(&mut mpv, &tx, true).await.unwrap();
        session
            .controls(
                json!({"op":"load","generation":1,"video":"test.mp4",
                    "item":{"key":"queued","title":"First clip"}}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert!(!commands.iter().any(|command| command[1] == "force-window"));
        let [.., load, title] = commands.as_slice() else {
            panic!("expected a load followed by the prepared title");
        };
        assert_eq!(load[0], "loadfile");
        assert_eq!(load[4]["pause"], "yes");
        assert_eq!(title["hidden"], false);
        assert!(title["data"].as_str().unwrap().contains("First clip"));

        let request = session.active.as_ref().unwrap().request;
        let before = mpv.serial;
        for message in [
            json!({"request_id":request,"data":{"playlist_entry_id":1}}),
            json!({"event":"start-file","playlist_entry_id":1}),
            json!({"event":"file-loaded"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert_eq!(
            commands[0],
            json!(["set_property", "force-window", "immediate"])
        );
    }

    #[tokio::test]
    async fn high_rate_drm_limits_read_ahead_without_a_burst_on_cached_resume() {
        let runtime = tempfile::tempdir().unwrap();
        for (cached, paused) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            let device = v4l2_queue_device();
            mpv.output = Output::Headless.changed(&device).unwrap();
            let (tx, _rx) = mpsc::channel(16);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );
            session.view["device"] = device;
            let mut command = json!({"op":"load", "generation":1, "paused":paused,
                "video":"http://127.0.0.1:8800/media/video",
                "audio":"http://127.0.0.1:8800/media/audio",
                "video_codec":"avc1.640028","video_width":1920,"video_height":1080,"video_fps":59.94});
            if cached {
                // Complete replay does not carry the warm-header hints.
                command["cache_status"] = json!("cached");
            } else {
                command["start"] = json!(27.668);
                command["video_mime"] = json!("video/mp4");
                command["audio_mime"] = json!("audio/webm");
            }
            session
                .controls(command, Some(&mut mpv), &tx)
                .await
                .unwrap();
            let load = read_mpv_commands(&mut ipc, mpv.serial).await;
            let opts = &load.last().unwrap()[4];
            assert_eq!(
                opts["start"],
                if cached { Value::Null } else { json!("27.668") }
            );
            assert_eq!(opts["cache-secs"], LOW_CONTENTION_CACHE_SECS);
            let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 1).await;
            let before = mpv.serial;
            for message in [
                json!({"request_id":tracks,"error":"success","data":[
                    {"type":"video","selected":true},
                    {"type":"audio","external":true,"selected":true}
                ]}),
                property("vo-configured", json!(true)),
                property(
                    "video-dec-params",
                    json!({"w":1920,"pixelformat":"yuv420p"}),
                ),
                property("paused-for-cache", json!(true)),
                json!({"event":"playback-restart"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            *lead_deadline(&mut session) = Instant::now();
            assert_eq!(mpv.serial, before);
            session
                .event(&property("paused-for-cache", json!(false)), &mut mpv, &tx)
                .await
                .unwrap();
            if paused {
                assert_eq!(mpv.serial, before);
                session
                    .controls(json!({"op":"pause","paused":false}), Some(&mut mpv), &tx)
                    .await
                    .unwrap();
            }
            let release = read_mpv_commands(&mut ipc, mpv.serial - before).await;
            let unpause = json!(["set_property", "pause", false]);
            if cached {
                assert_eq!(release, [unpause]);
            } else {
                assert_eq!(
                    release,
                    [
                        json!(["set_property", "cache-secs", PLAYBACK_CACHE_SECS]),
                        unpause,
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn warm_video_keeps_only_drained_audio_and_skips_the_lead_only_if_reused() {
        let runtime = tempfile::tempdir().unwrap();
        for (start, reopened_output) in [(0.0, false), (0.0, true), (27.668, false)] {
            let retain_output = start == 0.0;
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            mpv.output = Output::Drm {
                device: None,
                connector: None,
                optimized: true,
                mode: None,
                yu12: false,
            };
            let (tx, mut rx) = mpsc::channel(16);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );

            session.view["device"] = audio_test_device();

            session
                .controls(
                    json!({"op":"load","generation":1,"video":"outgoing.mp4","start":9.125}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            let cold = read_mpv_commands(&mut ipc, mpv.serial).await;
            assert_eq!(cold.last().unwrap()[4]["gapless-audio"], "no");
            let request = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 1).await;
            video_tracks(&mut session, &mut mpv, &tx, request, true).await;
            for message in [
                json!({"event":"seek"}),
                property("paused-for-cache", json!(true)),
                json!({"event":"playback-restart"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            *lead_deadline(&mut session) = Instant::now();
            session
                .event(&property("paused-for-cache", json!(false)), &mut mpv, &tx)
                .await
                .unwrap();
            read_mpv_commands(&mut ipc, 1).await;
            for message in [
                property("current-ao", json!("alsa")),
                property("duration", json!(12.0)),
                property("time-pos", json!(12.0)),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|e| e["event"] != "end"));

            let before = mpv.serial;
            session
                .event(&property("eof-reached", json!(true)), &mut mpv, &tx)
                .await
                .unwrap();
            assert_eq!(rx.try_recv().unwrap()["event"], "end");
            assert_eq!(mpv.serial, before);
            session
                .controls(json!({"op":"transition"}), Some(&mut mpv), &tx)
                .await
                .unwrap();
            read_mpv_commands(&mut ipc, mpv.serial - before).await;

            let before = mpv.serial;
            session
                .controls(
                    json!({"op":"load","generation":2,"video":"next.mp4","audio":"next.webm",
                        "start":start,"warmed":retain_output,
                        "video_mime":"video/mp4","audio_mime":"audio/webm"}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            let warm = read_mpv_commands(&mut ipc, mpv.serial - before).await;
            let load_options = &warm.last().unwrap()[4];
            if retain_output {
                assert_eq!(
                    warm[warm.len() - 2],
                    json!(["set_property", "gapless-audio", "weak"])
                );
                assert_eq!(load_options["gapless-audio"], "weak");
                assert!(load_options.get("start").is_none());
            } else {
                assert_eq!(load_options["gapless-audio"], "no");
                assert_eq!(load_options["start"], "27.668");
                assert!(load_options["hr-seek"].is_null());
                assert!(
                    !warm
                        .iter()
                        .any(|cmd| { cmd == &json!(["set_property", "gapless-audio", "weak"]) })
                );
            }
            assert_eq!(load_options["pause"], "yes");
            assert!(!warm.iter().any(|cmd| {
                cmd[0] == "set_property"
                    && matches!(cmd[1].as_str(), Some("audio-device" | "volume"))
            }));

            let load_id = mpv.serial;
            for message in [
                json!({"request_id":load_id,"data":{"playlist_entry_id":2}}),
                json!({"event":"start-file","playlist_entry_id":2}),
                json!({"event":"audio-reconfig"}), // mpv created a new chain, not a new output.
                json!({"event":"file-loaded"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            let refresh = read_mpv_commands(&mut ipc, mpv.serial - load_id).await;
            assert_eq!(
                refresh[0],
                json!(["set_property", "demuxer-lavf-format", ""])
            );
            let tracks = load_id
                + 1
                + refresh
                    .iter()
                    .position(|cmd| cmd == &json!(["get_property", "track-list"]))
                    .unwrap() as u64;
            if reopened_output {
                session
                    .event(&json!({"event":"audio-reconfig"}), &mut mpv, &tx)
                    .await
                    .unwrap();
            }
            let before = mpv.serial;
            let restart = Instant::now();
            for message in [
                property("vo-configured", json!(true)),
                property(
                    "video-dec-params",
                    json!({"w":1920,"pixelformat":"yuv420p"}),
                ),
                property("paused-for-cache", json!(true)),
                json!({"event":"playback-restart"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            assert_eq!(mpv.serial, before);
            let verified_tracks = json!({"request_id":tracks,"error":"success","data":[
                {"type":"video","selected":true},
                {"type":"audio","selected":true,"external":true}
            ]});
            let buffered = property("paused-for-cache", json!(false));
            if reopened_output || !retain_output {
                // A fresh device or a nonzero start needs the full lead, even
                // when both tracks are verified and the cache has stopped pausing.
                let deadline = lead_deadline(&mut session);
                assert!(*deadline >= restart + AUDIO_PREROLL);
                *deadline = Instant::now() + Duration::from_secs(30);
                session
                    .event(&verified_tracks, &mut mpv, &tx)
                    .await
                    .unwrap();
                assert_eq!(mpv.serial, before);
                session.event(&buffered, &mut mpv, &tx).await.unwrap();
                assert_eq!(mpv.serial, before);
                *lead_deadline(&mut session) = Instant::now();
                session.advance_playback(&mut mpv, &tx).await.unwrap();
            } else {
                session.event(&buffered, &mut mpv, &tx).await.unwrap();
                assert_eq!(mpv.serial, before);
                session
                    .event(&verified_tracks, &mut mpv, &tx)
                    .await
                    .unwrap();
            }
            let release = read_mpv_commands(&mut ipc, mpv.serial - before).await;
            if retain_output {
                assert_eq!(
                    release,
                    [
                        json!(["set_property", "gapless-audio", "no"]),
                        json!(["set_property", "pause", false]),
                    ]
                );
            } else {
                assert_eq!(release, [json!(["set_property", "pause", false])]);
            }
        }
    }

    #[tokio::test]
    async fn stalled_playback_requires_an_unanswered_probe_and_recovers_at_last_position() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(4);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut active = Active::new(json!({"video":"test.mp4","start":66.0}));
        active.started = true;
        active.loaded = true;
        active.restarted = true;
        session.active = Some(active);
        let expire = |session: &mut Session| {
            session
                .active
                .as_mut()
                .unwrap()
                .playback_probe
                .as_mut()
                .unwrap()
                .deadline = Instant::now();
        };

        session.watch_playback(&mut mpv).await.unwrap();
        expire(&mut session);
        session
            .event(&property("time-pos", json!(68.208)), &mut mpv, &tx)
            .await
            .unwrap();
        session.watch_playback(&mut mpv).await.unwrap();
        assert_eq!(mpv.serial, 0);

        expire(&mut session);
        session.watch_playback(&mut mpv).await.unwrap();
        let request = mpv.serial;
        session.watch_playback(&mut mpv).await.unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, mpv.serial).await,
            [json!(["get_property", "time-pos"])]
        );
        session
            .event(
                &json!({"request_id":request,"error":"success","data":68.208}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        session.watch_playback(&mut mpv).await.unwrap();
        assert_eq!(mpv.serial, request);

        expire(&mut session);
        session.watch_playback(&mut mpv).await.unwrap();
        let request = mpv.serial;
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["get_property", "time-pos"])
        );
        session
            .event(
                &json!({"request_id":request + 1,"error":"success"}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        expire(&mut session);
        let error = session.watch_playback(&mut mpv).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(mpv.serial, request);

        session.process_lost(&Output::X11, false, &tx).await;
        let (mut replacement, mut ipc) = fake_mpv(runtime.path());
        session.load(&mut replacement, &tx).await.unwrap();
        let commands = read_mpv_commands(&mut ipc, replacement.serial).await;
        assert_eq!(commands.last().unwrap()[4]["start"], "68.208");
    }

    fn lead_deadline(session: &mut Session) -> &mut Instant {
        match &mut session.active.as_mut().unwrap().preroll {
            Some(Preroll::Leading(deadline)) => deadline,
            _ => panic!("the lead must start at playback-restart"),
        }
    }

    #[tokio::test]
    async fn preroll_waits_for_restart_and_buffer_and_respects_pause_and_seek() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load","generation":7,"video":"test.mp4","paused":true}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 7).await;
        let before = mpv.serial;
        session
            .event(&property("track-list", json!([])), &mut mpv, &tx)
            .await
            .unwrap();
        video_tracks(&mut session, &mut mpv, &tx, tracks, true).await;
        session
            .controls(json!({"op":"pause","paused":false}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(session.status(), "loading");
        assert_eq!(mpv.serial, before);

        for message in [
            property("paused-for-cache", json!(true)),
            json!({"event":"playback-restart"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        assert!(session.wake_at().is_none());
        let deadline = Instant::now() + Duration::from_secs(30);
        *lead_deadline(&mut session) = deadline;
        session
            .event(&property("paused-for-cache", json!(false)), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(session.wake_at(), Some(deadline));

        session
            .controls(json!({"op":"seek","position":4.0}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["set", "time-pos", "4"])
        );
        for message in [
            json!({"request_id":mpv.serial,"error":"success"}),
            property("eof-reached", json!(true)), // Old playhead; a seek is queued.
            json!({"event":"seek"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        let before = mpv.serial;
        session.advance_playback(&mut mpv, &tx).await.unwrap();
        assert_eq!(mpv.serial, before);
        assert!(session.wake_at().is_none());

        session
            .controls(json!({"op":"pause","paused":true}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        *lead_deadline(&mut session) = Instant::now();
        session.advance_playback(&mut mpv, &tx).await.unwrap();
        assert_eq!(session.status(), "paused");
        assert_eq!(mpv.serial, before);

        session
            .controls(json!({"op":"pause","paused":false}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["set_property", "pause", false])
        );
        assert_eq!(session.status(), "playing");
    }

    #[tokio::test]
    async fn cache_and_track_waits_overlap_the_first_frame_lead() {
        let runtime = tempfile::tempdir().unwrap();
        for cache_last in [true, false] {
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            let (tx, _rx) = mpsc::channel(4);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );
            session
                .controls(
                    json!({"op":"load","generation":7,"video":"test.mp4"}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            read_mpv_commands(&mut ipc, mpv.serial).await;
            let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 7).await;
            let before = mpv.serial;
            for message in [
                property("paused-for-cache", json!(true)),
                json!({"event":"playback-restart"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            // Let the entire lead elapse with both gates still closed.
            *lead_deadline(&mut session) = Instant::now();
            let buffered = property("paused-for-cache", json!(false));
            if cache_last {
                video_tracks(&mut session, &mut mpv, &tx, tracks, true).await;
            } else {
                session.event(&buffered, &mut mpv, &tx).await.unwrap();
            }
            assert_eq!(mpv.serial, before);
            assert!(session.wake_at().is_none());
            if cache_last {
                session.event(&buffered, &mut mpv, &tx).await.unwrap();
            } else {
                video_tracks(&mut session, &mut mpv, &tx, tracks, true).await;
            }
            assert_eq!(
                read_mpv_commands(&mut ipc, mpv.serial - before).await,
                [json!(["set_property", "pause", false])]
            );
            assert_eq!(session.status(), "playing");
        }
    }

    #[tokio::test]
    async fn seek_waits_for_the_latest_restart_even_with_cache_and_a_paused_core() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut active = Active::new(json!({"audio":"track.m4a","start":12.0}));
        active.started = true;
        active.loaded = true;
        active.restarted = true;
        session.active = Some(active);
        session.props.insert("demuxer-cache-duration", json!(8.0));

        session
            .controls(json!({"op":"seek","position":20.25}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let first = mpv.serial;
        let command: Value =
            serde_json::from_str(&ipc.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(command["async"], true);
        assert_eq!(command["command"], json!(["set", "time-pos", "20.25"]));
        assert_eq!(rx.try_recv().unwrap()["player"]["status"], "buffering");

        session
            .controls(json!({"op":"seek","position":31.5}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let second = mpv.serial;
        for message in [
            json!({"request_id":first,"error":"success"}),
            json!({"event":"seek"}),
            property("time-pos", json!(20.25)),
            json!({"event":"playback-restart"}),
            json!({"request_id":second,"error":"success"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
            assert_eq!(session.player()["seeking"], true);
            assert_eq!(session.status(), "buffering");
        }
        for message in [
            json!({"event":"seek"}),
            property("time-pos", json!(31.5)),
            property("core-idle", json!(true)),
            property("paused-for-cache", json!(false)),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        assert_eq!(session.status(), "buffering");
        assert_eq!(session.player()["seeking"], true);
        session
            .controls(json!({"op":"pause","paused":true}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(session.status(), "paused");
        assert_eq!(session.player()["seeking"], true);
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(session.status(), "paused");
        assert_eq!(session.player()["seeking"], false);

        session
            .controls(json!({"op":"pause","paused":false}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(session.status(), "buffering");
        session
            .event(&property("core-idle", json!(false)), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(session.status(), "playing");
    }

    #[tokio::test]
    async fn a_rejected_seek_or_a_responsive_noop_does_not_leave_playback_buffering() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let mut active = Active::new(json!({"audio":"test.wav","start":15}));
        active.started = true;
        active.loaded = true;
        active.restarted = true;
        session.active = Some(active);
        for accepted in [false, true] {
            session
                .controls(json!({"op":"seek","position":50.0}), Some(&mut mpv), &tx)
                .await
                .unwrap();
            let request = mpv.serial;
            let error = if accepted {
                "success"
            } else {
                "error running command"
            };
            read_mpv_commands(&mut ipc, 1).await;
            session
                .event(&json!({"request_id":request,"error":error}), &mut mpv, &tx)
                .await
                .unwrap();
            if accepted {
                let seek = session.active.as_mut().unwrap().seek.as_mut().unwrap();
                seek.phase = SeekPhase::Queued(Instant::now());
                session.advance_playback(&mut mpv, &tx).await.unwrap();
                assert_eq!(
                    read_mpv_commands(&mut ipc, 1).await[0],
                    json!(["get_property", "seeking"])
                );
                assert_eq!(
                    session.status(),
                    "buffering",
                    "the grace timeout cannot imply playback"
                );
                let request = mpv.serial;
                session
                    .event(
                        &json!({"request_id":request,"error":"success","data":false}),
                        &mut mpv,
                        &tx,
                    )
                    .await
                    .unwrap();
            }
            assert_eq!(session.status(), "playing");
            assert_eq!(session.player()["seeking"], false);
            assert_eq!(session.player()["position"], 15.0);
        }
    }

    #[tokio::test]
    async fn v4l2_seek_reopens_at_the_latest_target_without_releasing_pause() {
        for split in [false, true] {
            check_v4l2_seek(split).await;
        }
    }

    async fn check_v4l2_seek(split: bool) {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        let tracks = json!([
            {"type":"video","selected":true},
            {"type":"audio","selected":true,"external":split}
        ]);
        let audio = split.then_some("dub.m4a");
        let mut active = Active::new(json!({"video":"video.mp4","audio":audio,"generation":11}));
        active.entry = Some(6);
        active.loaded = true;
        active.started = true;
        active.restarted = true;
        active.paused = true;
        active.picture = true;
        session.active = Some(active);
        session.generation = 11;
        session.props.insert("hwdec-current", json!("v4l2m2m-copy"));
        session.props.insert("track-list", tracks.clone());

        for target in [18.0, 25.0, 32.25] {
            session
                .controls(json!({"op":"seek","position":target}), Some(&mut mpv), &tx)
                .await
                .unwrap();
        }
        let first = read_mpv_commands(&mut ipc, mpv.serial).await;
        assert!(!first.iter().any(|cmd| cmd[0] == "stop" || cmd[0] == "set"));
        let command = first.last().unwrap();
        assert_eq!(command[0], "loadfile");
        assert_eq!(command[1], "video.mp4");
        assert_eq!(command[4]["start"], "18");
        assert_eq!(command[4]["audio-files-append"].as_str(), audio);
        assert_eq!(command[4]["pause"], "yes");
        assert_eq!(session.player()["seeking"], true);

        let request = mpv.serial;
        for message in [
            json!({"event":"end-file","reason":"eof","playlist_entry_id":6}),
            json!({"request_id":request,"data":{"playlist_entry_id":7}}),
            json!({"event":"start-file","playlist_entry_id":7}),
            json!({"event":"file-loaded"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        let replacement = read_mpv_commands(&mut ipc, mpv.serial - request).await;
        assert_eq!(replacement.last().unwrap()[4]["start"], "32.25");
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|e| e["event"] == "state"));

        let request = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 8).await;
        session
            .event(
                &json!({"request_id":request,"error":"success","data":tracks}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        // The controller restores the selected subtitle on this same-generation event.
        assert_eq!(
            rx.try_recv().unwrap(),
            json!({"event":"loaded","generation":11})
        );
        assert_eq!(session.player()["seeking"], true);
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        let before = mpv.serial;
        *lead_deadline(&mut session) = Instant::now();
        session.advance_playback(&mut mpv, &tx).await.unwrap();
        assert_eq!(mpv.serial, before);
        assert_eq!(session.status(), "paused");
        assert_eq!(session.player()["seeking"], false);
    }

    #[tokio::test]
    async fn a_canceled_preroll_cannot_unpause_or_emit_end() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load", "video":"test.mp4", "generation":17}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 17).await;
        video_tracks(&mut session, &mut mpv, &tx, tracks, true).await;
        session
            .event(&json!({"event":"playback-restart"}), &mut mpv, &tx)
            .await
            .unwrap();
        session
            .controls(json!({"op":"stop","generation":17}), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(read_mpv_commands(&mut ipc, 1).await[0], json!(["stop"]));
        let before = mpv.serial;
        for message in [
            property("eof-reached", json!(true)),
            json!({"event":"end-file","reason":"stop","playlist_entry_id":17}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        session.advance_playback(&mut mpv, &tx).await.unwrap();
        assert_eq!(session.status(), "idle");
        assert_eq!(mpv.serial, before);
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|event| event["event"] != "end"));
    }

    #[tokio::test]
    async fn audio_fallback_does_not_wait_for_video_preroll_or_hold_at_eof() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Drm {
            device: None,
            connector: None,
            optimized: false,
            mode: None,
            yu12: false,
        };
        let (tx, mut rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load","video":"audio-only.mp4","generation":9}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 9).await;
        session
            .event(
                &json!({"request_id":tracks,"error":"success","data":[{"type":"audio","selected":true}]}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 2).await,
            vec![
                json!(["set_property", "keep-open", "no"]),
                json!(["set_property", "pause", false]),
            ]
        );
        session
            .event(
                &json!({"event":"end-file","reason":"eof","playlist_entry_id":9}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap()["event"], "state");
        assert_eq!(rx.try_recv().unwrap()["event"], "loaded");
        assert_eq!(
            rx.try_recv().unwrap(),
            json!({"event":"end","generation":9})
        );
        assert_eq!(session.status(), "idle");
    }

    #[test]
    fn youtube_live_mpv_opens_one_relay_source_without_a_vod_timeline() {
        let source = "http://127.0.0.1:9911/opaque.m3u8";
        for audio_only in [false, true] {
            let active = Active::new(json!({
                "video": (!audio_only).then_some(source),
                "audio": audio_only.then_some(source),
                "start": 60.,
                "item": {"id":"abcdefghijk", "youtube_live":true},
                "live_max_pixels": 12,
            }));
            assert_eq!(active.position, 0.);
            let command = active.command(&Output::X11, &Value::Null).unwrap();
            assert_eq!(command[1], source);
            let options = &command[4];
            assert_eq!(options["demuxer-lavf-format"], "hls");
            assert_eq!(options["vid"], if audio_only { "no" } else { "auto" });
            assert_eq!(options["cache"], "no");
            assert_eq!(options["demuxer-seekable-cache"], "no");
            assert_eq!(options["keep-open"], "no");
            assert!(options.get("start").is_none());
            assert!(options.get("audio-files-append").is_none());
            assert!(options.get("vd-lavc-o").is_none());
        }
    }

    #[tokio::test]
    async fn live_video_without_audio_holds_without_seeking_or_retaining_on_switch() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        mpv.output = Output::Drm {
            device: None,
            connector: None,
            optimized: false,
            mode: None,
            yu12: false,
        };
        let (tx, _rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load", "video":"http://camera.example/live",
                    "item":{"provider":"live"}, "generation":9}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 9).await;
        video_tracks(&mut session, &mut mpv, &tx, tracks, false).await;
        for message in [
            property("time-pos", json!(5.0)),
            property("duration", json!(30.0)),
            property("seekable", json!(true)),
            property("seeking", json!(true)),
            json!({"event":"playback-restart"}),
        ] {
            session.event(&message, &mut mpv, &tx).await.unwrap();
        }
        assert_eq!(session.status(), "playing");
        assert!(matches!(session.video_presentation(), tv::Video::Ready));
        assert_eq!(session.player()["duration"], 0.0);
        assert_eq!(session.player()["position"], 0.0);
        assert!(!session.seeking());

        let before = mpv.serial;
        for control in [
            json!({"op":"seek","generation":9,"position":1.0}),
            json!({"op":"pause","paused":true}),
            json!({"op":"pause","paused":false}),
        ] {
            session
                .controls(control, Some(&mut mpv), &tx)
                .await
                .unwrap();
        }
        assert_eq!(session.status(), "paused");
        let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
        assert!(commands.contains(&json!(["set_property", "pause", true])));
        assert!(!commands.contains(&json!(["set_property", "pause", false])));
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c[0].as_str(), Some("seek" | "set")))
        );

        let before = mpv.serial;
        session
            .controls(
                json!({"op":"transition","generation":10}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, mpv.serial - before).await,
            [json!(["stop"])]
        );
        session
            .event(
                &json!({"event":"end-file","reason":"eof","playlist_entry_id":9}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(session.status(), "idle");
    }

    #[tokio::test]
    async fn live_pause_during_opening_publishes_paused_state() {
        let runtime = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load","audio":"http://radio.example/stream",
                    "item":{"provider":"live"}, "generation":9}),
                None,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap()["player"]["status"], "loading");
        session
            .controls(json!({"op":"pause","paused":true}), None, &tx)
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap()["player"]["status"], "paused");
    }

    #[tokio::test]
    async fn live_errors_do_not_advance_the_queue_or_expose_the_endpoint() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        for (generation, reason, explanation) in [
            (8, "error", "mpv could not open the live stream"),
            (9, "eof", "Live stream ended before playback started"),
        ] {
            let before = mpv.serial;
            session
                .controls(
                    json!({"op":"load","audio":"http://user:secret@radio.example/stream?ticket=private",
                        "item":{"provider":"live"},"generation":generation}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            read_mpv_commands(&mut ipc, mpv.serial - before).await;
            for message in [
                json!({"request_id":mpv.serial,"data":{"playlist_entry_id":generation}}),
                json!({"event":"start-file","playlist_entry_id":generation}),
                json!({"event":"end-file","reason":reason,"playlist_entry_id":generation,
                    "file_error":"loading failed","text":"do not forward: secret ticket=private"}),
            ] {
                session.event(&message, &mut mpv, &tx).await.unwrap();
            }
            for status in ["loading", "error"] {
                let state = rx.try_recv().unwrap();
                assert_eq!(state["player"]["status"], status);
                assert!(!state.to_string().contains("secret"));
            }
            assert_eq!(
                rx.try_recv().unwrap(),
                json!({"event":"error","generation":generation,"error":explanation}),
            );
            assert_eq!(session.status(), "error");
        }
    }

    #[tokio::test]
    async fn silent_camera_that_never_starts_is_stopped_and_reported() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load", "video":"rtsp://camera.example/live",
                "item":{"provider":"live"}, "generation":9}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let active = session.active.as_mut().unwrap();
        active.loading_since = Instant::now() - Duration::from_secs(21);
        assert!(session.wake_at().unwrap() <= Instant::now());
        session.advance_playback(&mut mpv, &tx).await.unwrap();
        assert_eq!(read_mpv_commands(&mut ipc, 1).await, [json!(["stop"])]);
        assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| {
            event["event"] == "error" && crate::library::text(&event, "error").contains("Timed out")
        }));
    }

    #[tokio::test]
    async fn capped_live_video_refuses_4k_even_when_audio_remains_playable() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(16);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .controls(
                json!({"op":"load", "video":"rtsp://camera.example/live",
                    "item":{"provider":"live"}, "generation":9, "live_max_pixels":2228224}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let commands = read_mpv_commands(&mut ipc, mpv.serial).await;
        let load = commands.iter().find(|c| c[0] == "loadfile").unwrap();
        assert_eq!(load[4]["hwdec"], "no");
        assert_eq!(load[4]["vd-lavc-o"], "max_pixels=2228224");
        let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 9).await;
        session
            .event(
                &json!({"request_id":tracks,"error":"success","data":[
                    {"type":"audio","selected":true},
                    {"type":"video","selected":false,"demux-w":3840,"demux-h":2160},
                ]}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(read_mpv_commands(&mut ipc, 1).await, [json!(["stop"])]);
        assert_eq!(session.status(), "error");
        let error = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|event| event["event"] == "error")
            .unwrap();
        assert_eq!(error["error"], LIVE_VIDEO_LIMIT_ERROR);
        assert_eq!(error["oversized"], true);
    }

    #[test]
    fn snapshot_audio_disables_video_before_track_detection() {
        for source in [
            "rtsp://camera.example/live",
            "http://127.0.0.1:8080/live.ts",
        ] {
            let audio = Active::new(json!({
                "audio":source, "snapshot_audio":true, "item":{"provider":"live"}
            }));
            let command = audio.command(&Output::X11, &Value::Null).unwrap();
            let opts = &command[4];
            assert_eq!(command[1], source);
            assert_eq!(opts["vid"], "no");
            assert_eq!(opts["hwdec"], "no");
            assert_eq!(opts["aid"], "auto");
            assert_eq!(opts["cache"], "no");
            assert!(opts.get("start").is_none());
            let lavf = opts["demuxer-lavf-o"].as_str().unwrap();
            let allowlist = lavf.split("codec_whitelist=[").nth(1).unwrap();
            let mut codecs = allowlist.split(']').next().unwrap().split(',');
            assert!(codecs.clone().any(|codec| codec == "aac"));
            assert!(!codecs.any(|codec| matches!(codec, "h264" | "hevc")));
            assert_eq!(
                lavf.contains("allowed_media_types=audio"),
                source.starts_with("rtsp://")
            );
        }
    }

    #[tokio::test]
    async fn snapshot_audio_keeps_the_still_view_with_or_without_a_track() {
        let runtime = tempfile::tempdir().unwrap();
        for present in [true, false] {
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            let (tx, mut rx) = mpsc::channel(16);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );
            session
                .controls(
                    json!({"op":"load", "audio":"rtsp://camera.example/live",
                        "item":{"provider":"live","title":"Front camera"}, "snapshot_audio":true,
                        "generation":10}),
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            read_mpv_commands(&mut ipc, mpv.serial).await;
            let tracks = file_loaded(&mut session, &mut mpv, &mut ipc, &tx, 10).await;
            let before = mpv.serial;
            let mut list = vec![json!({"type":"video","demux-w":3840,"selected":false})];
            if present {
                list.push(json!({"type":"audio","selected":true,"codec":"aac"}));
            }
            session
                .event(
                    &json!({"request_id":tracks,"data":list,"error":"success"}),
                    &mut mpv,
                    &tx,
                )
                .await
                .unwrap();
            if present {
                for event in [
                    property("current-ao", json!("alsa")),
                    json!({"event":"playback-restart"}),
                ] {
                    session.event(&event, &mut mpv, &tx).await.unwrap();
                }
                let player = session.player();
                assert_eq!(player["status"], "playing");
                assert_eq!(player["audio"], "alsa");
                assert_eq!(player["audio_codec"], "aac");
            } else {
                assert_eq!(
                    read_mpv_commands(&mut ipc, mpv.serial - before).await,
                    [json!(["stop"])]
                );
                assert!(session.active.is_none());
                assert!(session.player()["audio"].is_null());
                assert!(session.player()["audio_codec"].is_null());
                assert!(std::iter::from_fn(|| rx.try_recv().ok()).all(|event| {
                    event["event"] != "end" && event["player"]["status"] != "playing"
                }));
            }

            session.props.insert("vo-configured", json!(true));
            session
                .props
                .insert("osd-dimensions", json!({"w":1280,"h":720}));
            let before = mpv.serial;
            session
                .controls(
                    Control::View {
                        queue: Some(Arc::new(json!([{"key":"cam","title":"Front camera"}]))),
                        state: json!({"current":"cam","player":{"status":"playing","live_still":"pending"}}),
                    },
                    Some(&mut mpv),
                    &tx,
                )
                .await
                .unwrap();
            let commands = read_mpv_commands(&mut ipc, mpv.serial - before).await;
            assert!(commands.iter().any(|command| {
                command["data"]
                    .as_str()
                    .is_some_and(|ass| ass.contains("Waiting for a still frame"))
            }));
        }
    }

    fn caption(generation: u64, id: &str, path: &str) -> Value {
        json!({"op":"subtitle", "generation":generation, "id":id, "path":path})
    }

    fn vtt_fixture(runtime: &Path) -> PathBuf {
        let path = runtime.join("captions; English.vtt");
        std::fs::write(&path, "WEBVTT\n\n00:00:00.000 --> 00:01:00.000\nCaptions\n").unwrap();
        path.canonicalize().unwrap()
    }

    #[tokio::test]
    async fn split_video_only_becomes_ready_with_its_requested_audio() {
        let runtime = tempfile::tempdir().unwrap();
        for present in [false, true] {
            let (mut mpv, mut ipc) = fake_mpv(runtime.path());
            let (tx, mut rx) = mpsc::channel(4);
            let mut session = Session::new(
                runtime.path().into(),
                "mpv".into(),
                test_cache(runtime.path()).await,
            );
            let mut active =
                Active::new(json!({"video":"video.mp4","audio":"dub.m4a","generation":7}));
            active.started = true;
            session.generation = 7;
            session.active = Some(active);
            session
                .event(&json!({"event":"file-loaded"}), &mut mpv, &tx)
                .await
                .unwrap();
            assert!(rx.try_recv().is_err());
            let requests = read_mpv_commands(&mut ipc, mpv.serial).await;
            let id = requests
                .iter()
                .position(|command| command[1] == "track-list")
                .unwrap()
                + 1;
            let mut tracks = vec![json!({"type":"video","selected":true})];
            if present {
                tracks.push(json!({"type":"audio","external":true,"selected":true}));
            }
            session
                .event(
                    &json!({"request_id":id,"data":tracks,"error":"success"}),
                    &mut mpv,
                    &tx,
                )
                .await
                .unwrap();
            let event = rx.try_recv().unwrap();
            if present {
                assert_eq!(event, json!({"event":"loaded","generation":7}));
            } else {
                assert_eq!(event["player"]["status"], "error");
                assert_eq!(rx.try_recv().unwrap()["event"], "error");
                assert_eq!(read_mpv_commands(&mut ipc, 1).await[0], json!(["stop"]));
            }
        }
    }

    #[tokio::test]
    async fn subtitle_commands_require_the_loaded_generation_and_a_local_vtt() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.generation = 7;
        session.active = Some(Active::new(json!({"generation":7, "video":"video.mp4"})));
        let vtt = vtt_fixture(runtime.path());
        let path = vtt.to_str().unwrap();

        session
            .controls(caption(6, "en", path), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        session
            .controls(caption(7, "en", path), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_ne!(rx.try_recv().unwrap()["error"], "");
        assert_eq!(mpv.serial, 0);

        session.active.as_mut().unwrap().started = true;
        session
            .event(&json!({"event":"file-loaded"}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            json!({"event":"loaded","generation":7})
        );
        read_mpv_commands(&mut ipc, mpv.serial).await;
        let before = mpv.serial;
        for path in [
            "https://example.test/stream.vtt",
            "file:///tmp/stream.vtt",
            "captions.vtt",
        ] {
            session
                .controls(caption(7, "en", path), Some(&mut mpv), &tx)
                .await
                .unwrap();
            let reply = rx.try_recv().unwrap();
            assert_eq!(reply["event"], "subtitle");
            assert_eq!(reply["id"], "en");
            assert_ne!(reply["error"], "");
        }
        assert_eq!(mpv.serial, before);
    }

    #[tokio::test]
    async fn paused_subtitle_changes_wait_for_mpv_and_remove_the_exact_track() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut ipc) = fake_mpv(runtime.path());
        let (tx, mut rx) = mpsc::channel(8);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session.generation = 7;
        let mut active = Active::new(json!({"generation":7, "video":"video.mp4"}));
        active.paused = true;
        active.loaded = true;
        active.tracks_checked = true;
        session.active = Some(active);
        let vtt = vtt_fixture(runtime.path());
        let path = vtt.to_str().unwrap();

        let mut command = caption(7, "en", path);
        command["label"] = json!("English (automatic)");
        session
            .controls(command, Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["sub-add", path, "select"])
        );
        let add = mpv.serial;
        session
            .event(&json!({"request_id":add, "error":"success"}), &mut mpv, &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["get_property", "track-list"])
        );
        assert!(rx.try_recv().is_err());
        let verify = mpv.serial;
        let tracks = json!([
            {"type":"sub", "id":2, "selected":false},
            {"type":"sub", "id":4, "selected":true, "external":true, "external-filename":path}
        ]);
        session
            .event(
                &json!({"request_id":verify, "error":"success", "data":tracks}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            json!({"event":"subtitle", "generation":7, "id":"en", "error":""}),
        );
        let mut props = HashMap::from([("track-list", tracks)]);
        let info = |session: &Session, props: &HashMap<_, _>| {
            tv::StreamInfo::for_playback(
                session.active.as_ref(),
                tv::Video::Ready,
                props,
                None,
                Language::En,
            )
        };
        assert_eq!(info(&session, &props).subtitles, "English (automatic)");
        props.insert(
            "track-list",
            json!([
                {"type":"sub", "id":4, "selected":false},
                {"type":"sub", "id":2, "selected":true, "lang":"de"}
            ]),
        );
        assert_eq!(info(&session, &props).subtitles, "de");

        session
            .controls(caption(7, "es", path), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert_eq!(
            read_mpv_commands(&mut ipc, 1).await[0],
            json!(["sub-remove", 4])
        );
        session
            .controls(caption(7, "", ""), Some(&mut mpv), &tx)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        let remove = mpv.serial;
        session
            .event(
                &json!({"request_id":remove, "error":"success"}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            json!({"event":"subtitle", "generation":7, "id":"", "error":""}),
        );
        assert_eq!(mpv.serial, remove, "superseded subtitles must not be added");
        assert_eq!(session.status(), "paused");

        session
            .controls(caption(7, "en", path), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let add = mpv.serial;
        session
            .event(
                &json!({"request_id":add, "error":"error running command"}),
                &mut mpv,
                &tx,
            )
            .await
            .unwrap();
        let reply = rx.try_recv().unwrap();
        assert_eq!(reply["id"], "en");
        assert_ne!(reply["error"], "");
        assert_eq!(mpv.serial, add);

        session
            .controls(caption(7, "en", path), Some(&mut mpv), &tx)
            .await
            .unwrap();
        let add = mpv.serial;
        session.load(&mut mpv, &tx).await.unwrap();
        let before = mpv.serial;
        session
            .event(&json!({"request_id":add, "error":"success"}), &mut mpv, &tx)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(
            mpv.serial, before,
            "the old file's reply must not read the new track list"
        );
    }

    #[tokio::test]
    async fn video_load_clears_the_tv_before_playback_and_waits_for_confirmed_audio() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut mpv, mut messages) = fake_mpv(runtime.path());
        let (tx, _rx) = mpsc::channel(4);
        let mut session = Session::new(
            runtime.path().into(),
            "mpv".into(),
            test_cache(runtime.path()).await,
        );
        session
            .props
            .insert("osd-dimensions", json!({"w":1280,"h":720}));
        session.props.insert("vo-configured", json!(true));
        session.view = json!({"tv":{"dimmed":true}});
        session.draw(&mut mpv).await.unwrap();
        let idle = read_mpv_commands(&mut messages, mpv.serial).await;
        let welcome = idle
            .iter()
            .find(|command| command["format"] == "ass-events")
            .unwrap();
        let shade = idle
            .iter()
            .find(|command| command["name"] == "overlay-add")
            .unwrap();

        // The VO can go away while the persistent process still owns the overlays.
        session.props.insert("vo-configured", json!(false));
        session.draw(&mut mpv).await.unwrap();
        let before = mpv.serial;
        session
            .controls(
                json!({"op":"load", "video":"video.mp4", "item":{"title":"Requested video"}}),
                Some(&mut mpv),
                &tx,
            )
            .await
            .unwrap();
        let transition = read_mpv_commands(&mut messages, mpv.serial - before).await;
        let load = transition
            .iter()
            .position(|command| command[0] == "loadfile")
            .unwrap();
        assert!(transition[..load].iter().any(|command| {
            command["name"] == "osd-overlay"
                && command["id"] == welcome["id"]
                && command["format"] == "none"
        }));
        assert!(
            transition[..load]
                .iter()
                .any(|command| { command[0] == "overlay-remove" && command[1] == shade["id"] })
        );

        session.props.insert("vo-configured", json!(true));
        session
            .props
            .insert("track-list", json!([{"type":"audio", "selected":true}]));
        let active = session.active.as_mut().unwrap();
        active.loaded = true;
        active.loading_since = Instant::now() - Duration::from_secs(2);
        let before = mpv.serial;
        session.draw(&mut mpv).await.unwrap();
        let pending = read_mpv_commands(&mut messages, mpv.serial - before).await;
        assert!(pending.iter().any(|command| {
            command["data"]
                .as_str()
                .is_some_and(|ass| ass.contains("Loading video"))
        }));
        assert!(!pending.iter().any(|command| {
            command["name"] == "overlay-add"
                || command["data"]
                    .as_str()
                    .is_some_and(|ass| ass.contains("LISTENING"))
        }));

        session.active.as_mut().unwrap().restarted = true;
        let before = mpv.serial;
        session.draw(&mut mpv).await.unwrap();
        let fallback = read_mpv_commands(&mut messages, mpv.serial - before).await;
        assert!(fallback.iter().any(|command| {
            command["data"]
                .as_str()
                .is_some_and(|ass| ass.contains("LISTENING"))
        }));
    }

    fn pcm_fixture() -> Vec<u8> {
        let data = [0u8; 64_000]; // 4 seconds of 8 kHz 16-bit mono.
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(
            b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data",
        );
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        wav
    }

    async fn await_event(rx: &mut mpsc::Receiver<Value>, done: impl Fn(&Value) -> bool) -> Value {
        time::timeout(Duration::from_secs(8), async {
            loop {
                let event = rx.recv().await.expect("player event channel closed");
                assert_ne!(event["event"], "error", "{event}");
                if done(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("mpv did not reach the expected state")
    }

    async fn await_mpv_socket(runtime: &Path) -> PathBuf {
        time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(path) = std::fs::read_dir(runtime)
                    .unwrap()
                    .filter_map(Result::ok)
                    .map(|entry| entry.path().join("ipc"))
                    .find(|path| path.exists())
                {
                    return path;
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("mpv was not started ahead of the media")
    }

    #[tokio::test]
    #[ignore = "requires mpv 0.41 and LINEUP_NULL_AUDIO=1"]
    async fn mpv_plays_http_live_audio_and_reports_a_disconnect() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut peer);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() != 0 && line != "\r\n" {
                line.clear();
            }
            let wav = pcm_fixture();
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                wav.len(),
            );
            peer.write_all(headers.as_bytes()).await.unwrap();
            peer.write_all(&wav).await.unwrap();
        });
        let (cmd, input) = mpsc::channel(16);
        let (output, mut rx) = mpsc::channel(32);
        let (_screen, requests) = mpsc::channel(1);
        let task = tokio::spawn(run(
            input,
            output,
            runtime.path().into(),
            test_cache(runtime.path()).await,
            requests,
        ));
        cmd.send(
            json!({
                "op":"load","audio":format!("http://{address}/live.wav?ticket=private"),
                "item":{"provider":"live"},"generation":1,"live_max_pixels":2228224,
            })
            .into(),
        )
        .await
        .unwrap();
        let playing = await_event(&mut rx, |event| event["player"]["status"] == "playing").await;
        assert_eq!(playing["player"]["duration"], 0.0);
        time::timeout(Duration::from_secs(8), async {
            loop {
                let event = rx.recv().await.unwrap();
                assert_ne!(event["event"], "end");
                if event["event"] == "error" {
                    assert_eq!(event["error"], "Live stream disconnected");
                    break;
                }
            }
        })
        .await
        .expect("mpv did not report the disconnected stream");
        server.await.unwrap();
        drop(cmd);
        task.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires mpv 0.41 and LINEUP_NULL_AUDIO=1"]
    async fn mpv_headless_resumes_after_exit_and_reports_only_current_eof() {
        let runtime = tempfile::tempdir().unwrap();
        let fixture = runtime.path().join("test.wav");
        std::fs::write(&fixture, pcm_fixture()).unwrap();
        let (cmd, input) = mpsc::channel(16);
        let (output, mut rx) = mpsc::channel(32);
        let (screen, requests) = mpsc::channel(1);
        let task = tokio::spawn(run(
            input,
            output,
            runtime.path().into(),
            test_cache(runtime.path()).await,
            requests,
        ));
        let (reply, result) = tokio::sync::oneshot::channel();
        screen
            .send(crate::player::ScreenRequest {
                preview: false,
                reply,
            })
            .await
            .unwrap();
        assert!(result.await.unwrap().is_err());
        let load = |generation, start| {
            json!({"op":"load", "generation":generation, "audio":fixture,
            "start":start,"settings":{"volume":42, "hwdec":false},"item":{"duration":4.0}})
        };
        let view = |loading| Control::View {
            state: json!({"device":{"display":false},"loading":loading}),
            queue: None,
        };
        cmd.send(view(true)).await.unwrap();
        let canceled = await_mpv_socket(runtime.path()).await;
        cmd.send(view(false)).await.unwrap();
        time::timeout(Duration::from_secs(3), async {
            while canceled.exists() {
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("mpv stayed up after resolution was canceled");
        cmd.send(view(true)).await.unwrap();
        let old_socket = await_mpv_socket(runtime.path()).await;
        cmd.send(load(1, 0.5).into()).await.unwrap();
        cmd.send(view(false)).await.unwrap();
        let playing = await_event(&mut rx, |s| {
            s["generation"] == 1
                && s["player"]["status"] == "playing"
                && s["player"]["position"].as_f64().is_some_and(|p| p > 0.6)
        })
        .await;
        assert_eq!(playing["player"]["audio"], "null");
        assert_eq!(playing["player"]["render_path"], "none");
        cmd.send(json!({"op":"pause","paused":true}).into())
            .await
            .unwrap();
        let paused = await_event(&mut rx, |s| {
            s["generation"] == 1 && s["player"]["status"] == "paused"
        })
        .await;
        let mut ipc = UnixStream::connect(&old_socket).await.unwrap();
        ipc.write_all(b"{\"command\":[\"quit\"]}\n").await.unwrap();
        await_event(&mut rx, |s| {
            s["generation"] == 1 && s["player"]["status"] == "loading"
        })
        .await;
        let recovered = await_event(&mut rx, |s| {
            s["generation"] == 1 && matches!(s["event"].as_str(), Some("end"))
                || (s["generation"] == 1 && s["player"]["status"] == "paused")
        })
        .await;
        assert_eq!(recovered["event"], "state");
        let delta =
            seconds(&recovered["player"]["position"]) - seconds(&paused["player"]["position"]);
        assert!(delta.abs() < 0.1, "resume moved by {delta:.3} seconds");
        assert!(!old_socket.exists());

        let recovered_socket = await_mpv_socket(runtime.path()).await;
        cmd.send(json!({"op":"seek","generation":1,"position":2.5,"reopen":true}).into())
            .await
            .unwrap();
        await_event(&mut rx, |s| {
            s["generation"] == 1
                && s["player"]["status"] == "paused"
                && s["player"]["seeking"] == false
                && (seconds(&s["player"]["position"]) - 2.5).abs() < 0.1
        })
        .await;
        assert!(!recovered_socket.exists());

        cmd.send(load(2, 0.0).into()).await.unwrap();
        cmd.send(json!({"op":"seek","position":3.0}).into())
            .await
            .unwrap();
        await_event(&mut rx, |s| {
            s["generation"] == 2 && s["player"]["position"].as_f64().is_some_and(|p| p >= 3.0)
        })
        .await;
        let end = await_event(&mut rx, |s| s["event"] == "end").await;
        assert_eq!(end["generation"], 2);
        cmd.send(load(3, 0.0).into()).await.unwrap();
        await_event(&mut rx, |s| {
            s["generation"] == 3 && s["player"]["status"] == "playing"
        })
        .await;
        cmd.send(json!({"op":"stop","generation":3}).into())
            .await
            .unwrap();
        await_event(&mut rx, |s| {
            s["generation"] == 3 && s["player"]["status"] == "idle"
        })
        .await;
        assert!(
            time::timeout(Duration::from_millis(300), async {
                loop {
                    if rx.recv().await.unwrap()["event"] == "end" {
                        break;
                    }
                }
            })
            .await
            .is_err()
        );
        drop(cmd);
        task.await.unwrap();
    }
}

use std::{
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{MODEL, benchmark, cec, decode, linux, node_status, stateful_h264_nodes};

const DRM_SYSFS: &str = "/sys/class/drm";
const DRI_DEVICES: &str = "/dev/dri";

pub(crate) async fn playback() -> String {
    let player = linux::mpv();
    let mut report = format!("LineUp playback verification — {}\n", MODEL.escape_debug());
    if let Some(exe) = &player {
        writeln!(report, "mpv: {exe:?}").unwrap();
    }
    h264(&mut report, player.as_deref()).await;
    if let Some(exe) = &player {
        match render_sample(exe).await {
            Ok(()) => report.push_str("Rendering: mpv produced a 1280×720 preview frame.\n"),
            Err(err) => writeln!(report, "Preview rendering failed: {err}").unwrap(),
        }
    }
    rendering(&mut report);
    hdmi_audio(&mut report, &linux::passive_audio());
    writeln!(
        report,
        "HDMI-CEC: {}. Bus and TV response untested (no messages sent).",
        cec::status().escape_debug()
    )
    .unwrap();
    history(&mut report);
    report.push_str("To test actual picture and sound, turn on the TV and open Hardware → Test playback in the controller.\n");
    report
}

async fn h264(report: &mut String, exe: Option<&Path>) {
    let Some(exe) = exe else {
        report.push_str("H.264 decoding: UNTESTED — no executable mpv found.\n");
        return;
    };
    if let Some(reason) = decoder_blocker(Path::new("/proc"), exe, std::process::id()) {
        writeln!(report, "H.264 decoding: UNTESTED — {reason}.").unwrap();
        return;
    }
    let (nodes, _) = linux::decoders(&mut Vec::new());
    if stateful_h264_nodes(&nodes).next().is_none() {
        report.push_str("H.264 decoding: UNTESTED — no accessible stateful H.264 V4L2 decoder was discovered; other hardware APIs were not probed.\n");
        for node in &nodes {
            if let Some(status) = field(node, "status").filter(|status| *status != "accessible") {
                writeln!(
                    report,
                    "  {}: {status}",
                    field(node, "node").unwrap_or("V4L2 device").escape_debug(),
                )
                .unwrap();
            }
        }
        return;
    }
    match decode::smoke(exe).await {
        Ok(decode::Smoke::Verified) => report.push_str(
            "H.264 decoding: VERIFIED — 720p30 sample advanced through v4l2m2m-copy to mpv’s null video output.\n",
        ),
        Ok(decode::Smoke::TimedOut) => report.push_str(
            "H.264 decoding: FAILED — the null-output smoke test timed out without confirming hardware decoding.\n",
        ),
        Ok(decode::Smoke::NoWitness(output)) => {
            let detail = benchmark::smoke_detail(&output)
                .unwrap_or("mpv did not confirm advancing frames with hardware decoding");
            writeln!(
                report,
                "H.264 decoding: FAILED — {detail} ({}).",
                output.status
            )
            .unwrap();
        }
        Err(err) => writeln!(
            report,
            "H.264 decoding: UNTESTED — could not complete the smoke check: {}.",
            format!("{err:#}").escape_debug()
        )
        .unwrap(),
    }
}

fn player_name(comm: &str, exe: &Path) -> bool {
    // Linux limits proc comm to 15 bytes; also recognize a custom LINEUP_MPV.
    let selected = exe.file_name().is_some_and(|name| {
        let bytes = name.as_encoded_bytes();
        comm.as_bytes() == &bytes[..bytes.len().min(15)]
    });
    selected
        || matches!(
            comm.split(['-', '.']).next(),
            Some("lineup" | "mpv" | "vlc" | "kodi" | "ffplay" | "mplayer")
        )
        || comm.starts_with("gst-play-")
}

// A V4L2 mem-to-mem device can accept a second open even while another client
// streams. Don't try a second decode job when we can see a player or owner.
// This is best effort: another user's fds may be hidden, and opens can race.
fn decoder_blocker(proc: &Path, exe: &Path, self_pid: u32) -> Option<String> {
    let Ok(processes) = fs::read_dir(proc) else {
        return Some("could not check for running players".into());
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    let expired = || Instant::now() >= deadline;
    let timed_out = || Some("checking for running players took too long".into());
    for process in processes.flatten() {
        if expired() {
            return timed_out();
        }
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let path = process.path();
        if let Some(comm) = linux::text(path.join("comm")).filter(|comm| player_name(comm, exe)) {
            let zombie = linux::text(path.join("stat"))
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .map(|(_, rest)| rest.starts_with("Z "))
                })
                .unwrap_or(false);
            if !zombie {
                return Some(format!(
                    "player or controller {} is running",
                    comm.escape_debug()
                ));
            }
        }
        for fd in fs::read_dir(path.join("fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if expired() {
                return timed_out();
            }
            if let Ok(target) = fs::read_link(fd.path())
                && target.parent() == Some(Path::new("/dev"))
                && target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_prefix("video"))
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            {
                return Some(format!("another process has {target:?} open"));
            }
        }
    }
    None
}

fn connected_drm(sysfs: &Path) -> Vec<(u32, String, PathBuf)> {
    let mut connectors: Vec<_> = fs::read_dir(sysfs)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (card, connector) = name.split_once('-')?;
            let card = card.strip_prefix("card")?.parse().ok()?;
            let path = entry.path();
            (!connector.starts_with("Writeback-")
                && linux::text(path.join("status")).as_deref() == Some("connected"))
            .then_some((card, name, path))
        })
        .collect();
    connectors.sort_unstable();
    connectors
}

fn node_access(path: &Path) -> &'static str {
    match linux::device_access(path) {
        Ok(()) => "read/write permission OK",
        Err(err) => node_status(&err),
    }
}

fn driver(sysfs: &Path, name: &str) -> Option<PathBuf> {
    fs::read_link(sysfs.join(name).join("device/driver")).ok()
}

// Exercise the preview renderer without taking DRM master, opening an audio
// device or competing with another process for the hardware decoder.
async fn render_sample(exe: &Path) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("sample.mp4");
    tokio::fs::write(&input, super::H264_720P30.bytes).await?;
    let mut command = tokio::process::Command::new(exe);
    command
        .current_dir(dir.path())
        // mpv resolves relative paths against PWD, which current_dir does not update.
        .env("PWD", dir.path())
        .stdin(std::process::Stdio::null())
        .args([
            "--no-config",
            "--no-ytdl",
            "--no-load-scripts",
            "--no-osc",
            "--no-audio",
            "--sub=no",
            "--hwdec=no",
            "--vd-lavc-threads=1",
            "--vo=image",
            "--vo-image-format=jpg",
            "--frames=1",
            "--",
        ])
        .arg(input);
    // On a fresh install the first mpv invocation can fault the entire media
    // stack in from an SD card. This is a functional check, not a speed test.
    let output = benchmark::process::execute(&mut command, Duration::from_secs(8))
        .await?
        .ok_or_else(|| anyhow::anyhow!("mpv timed out after 8 seconds"))?;
    anyhow::ensure!(output.status.success(), "mpv exited with {}", output.status);
    let sample = super::H264_720P30;
    anyhow::ensure!(
        image::image_dimensions(dir.path().join("00000001.jpg"))? == (sample.width, sample.height),
        "unexpected frame size"
    );
    Ok(())
}

fn rendering(report: &mut String) {
    report.push_str("Display connections and permissions (no picture sent):\n");
    // Opening a primary DRM device can acquire master implicitly, and the
    // last close can restore the console mode. Use only kernel state and access checks.
    let sysfs = Path::new(DRM_SYSFS);
    let connectors = connected_drm(sysfs);
    if connectors.is_empty() {
        report.push_str("  No connected DRM display connector found.\n");
    }
    for (card, name, connector) in connectors {
        let card = format!("card{card}");
        let node = Path::new(DRI_DEVICES).join(&card);
        let enabled = linux::text(connector.join("enabled"));
        let modes = linux::text(connector.join("modes"));
        let mode = modes.as_deref().and_then(|modes| modes.lines().next());
        let driver = driver(sysfs, &card);
        write!(
            report,
            "  DRM {}: connected, {}; {node:?}: {}",
            name.escape_debug(),
            enabled
                .as_deref()
                .unwrap_or("enable state unknown")
                .escape_debug(),
            node_access(&node),
        )
        .unwrap();
        driver_suffix(report, driver.as_deref());
        if let Some(mode) = mode {
            write!(report, "; advertised mode {}", mode.escape_debug()).unwrap();
        }
        report.push('\n');
    }
    let render_nodes = linux::numbered(DRI_DEVICES, "renderD");
    if render_nodes.is_empty() {
        report.push_str("  No GPU render node found; a DRM scanout path can work without one.\n");
    }
    for node in render_nodes {
        let driver = node
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| driver(sysfs, name));
        write!(report, "  GPU render node {node:?}: {}", node_access(&node)).unwrap();
        driver_suffix(report, driver.as_deref());
        report.push('\n');
    }
}

fn driver_suffix(report: &mut String, driver: Option<&Path>) {
    if let Some(name) = driver.and_then(Path::file_name) {
        write!(report, " ({name:?})").unwrap();
    }
}

fn hdmi_audio(report: &mut String, devices: &[Value]) {
    report.push_str("HDMI audio connections and permissions (no sound played):\n");
    let mut detected = false;
    for pcm in devices {
        let sink = match field(pcm, "hdmi_state") {
            Some("connected") => "connected HDMI sink (ELD)",
            Some("active_display") => "active display advertising PCM audio (EDID)",
            Some("disconnected") => "HDMI/DP sink disconnected (ELD)",
            Some("unknown") => "HDMI sink not confirmed",
            _ => continue,
        };
        detected = true;
        let route = field(pcm, "id");
        let access = if route.is_some() {
            "PCM and control read/write permissions OK"
        } else {
            field(pcm, "status").unwrap_or("access unknown")
        };
        write!(
            report,
            "  {}: {sink}; {}",
            field(pcm, "node").unwrap_or("ALSA device").escape_debug(),
            access.escape_debug(),
        )
        .unwrap();
        if let Some(route) = route {
            write!(report, " ({})", route.escape_debug()).unwrap();
        }
        report.push('\n');
    }
    if !detected {
        report.push_str("  No HDMI PCM or connected HDMI audio sink could be identified.\n");
    }
}

fn field<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row[key]
        .as_str()
        .filter(|s| !matches!(*s, "" | "no" | "null"))
}

fn last_observed<'a>(history: &'a [Value], backend: &str) -> Option<&'a Value> {
    history.iter().find_map(|run| {
        run["tests"]
            .as_array()?
            .iter()
            .filter(|row| field(row, backend).is_some())
            .max_by_key(|row| row["status"] == "passed")
    })
}

fn history(report: &mut String) {
    let history = benchmark::previous_runs();
    let video = last_observed(&history, "vo");
    let audio = last_observed(&history, "audio");
    if video.is_none() && audio.is_none() {
        return;
    }
    report
        .push_str("Previous Playback Tests (historical; not checked against the current setup):\n");
    if let Some(row) = video {
        writeln!(
            report,
            "  Video driver: {}; renderer: {}; GPU context: {}",
            field(row, "vo").unwrap_or("unknown").escape_debug(),
            field(row, "renderer").unwrap_or("unknown").escape_debug(),
            field(row, "gpu_context")
                .unwrap_or("none reported")
                .escape_debug(),
        )
        .unwrap();
    }
    if let Some(row) = audio {
        writeln!(
            report,
            "  Audio driver: {}; device: {}",
            field(row, "audio").unwrap_or("unknown").escape_debug(),
            field(row, "audio_device")
                .unwrap_or("none reported")
                .escape_debug(),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::{io, os::unix::fs::symlink};

    use serde_json::json;

    use super::*;

    #[test]
    fn visible_player_or_capture_process_defers_the_decoder_smoke_test() -> io::Result<()> {
        let proc = tempfile::tempdir()?;
        let proc_path = proc.path();
        let other = proc_path.join("10");
        let exe = Path::new("/usr/bin/mpv-drm-yu12");
        fs::create_dir_all(other.join("fd"))?;
        fs::write(other.join("comm"), "mpv-drm-yu12\n")?;
        assert!(
            decoder_blocker(proc_path, exe, 12)
                .unwrap()
                .contains("running")
        );
        assert_eq!(decoder_blocker(proc_path, exe, 10), None);

        fs::write(other.join("comm"), "capture-worker\n")?;
        symlink("/dev/video10", other.join("fd/4"))?;
        assert!(
            decoder_blocker(proc_path, exe, 12)
                .unwrap()
                .contains("/dev/video10")
        );
        Ok(())
    }

    #[test]
    fn disconnected_and_writeback_connectors_are_not_display_evidence() -> io::Result<()> {
        let drm = tempfile::tempdir()?;
        for (name, state) in [
            ("card2-HDMI-A-1", "connected"),
            ("card1-HDMI-A-1", "disconnected"),
            ("card2-Writeback-1", "connected"),
        ] {
            let connector = drm.path().join(name);
            fs::create_dir(&connector)?;
            fs::write(connector.join("status"), state)?;
        }
        assert_eq!(
            connected_drm(drm.path()),
            vec![(
                2,
                "card2-HDMI-A-1".into(),
                drm.path().join("card2-HDMI-A-1")
            )]
        );
        Ok(())
    }

    #[test]
    fn historical_outputs_exclude_null_and_prefer_a_completed_trial() {
        let history = [
            json!({"tests":[{"status":"passed","vo":"null","audio":"null"}]}),
            json!({"tests":[
                {"status":"passed","vo":"drm","audio":"alsa"},
                {"status":"failed","vo":"gpu","audio":"pulse"}
            ]}),
        ];
        assert_eq!(last_observed(&history, "vo").unwrap()["vo"], "drm");
        assert_eq!(last_observed(&history, "audio").unwrap()["audio"], "alsa");
    }
}

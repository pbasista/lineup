use std::{
    fs::{File, Metadata, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::Mutex,
    time::{Instant, timeout_at},
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPORT_BYTES: u64 = 1024;
const REPORTED: i32 = 42;
const SCRIPT: &str = r#"
local mp = require 'mp'
local utils = require 'mp.utils'
mp.add_hook('on_preloaded', 50, function()
    local tracks = mp.get_property_native('track-list')
    if not tracks then return end
    local result = {audio = false, videos = 0}
    for _, track in ipairs(tracks) do
        if track.type == 'audio' then
            result.audio = true
        elseif track.type == 'video' and not track.albumart then
            result.videos = result.videos + 1
            if result.videos == 1 and not track.image then
                result.codec = track.codec
                result.width = track['demux-w']
                result.height = track['demux-h']
                result.fps = track['demux-fps']
            end
        end
    end
    local report = utils.format_json(result)
    if not report then return end
    io.stdout:write(report)
    io.stdout:flush()
    mp.commandv('quit', '42')
end)
"#;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Probe {
    Audio,
    Video {
        codec: String,
        width: u64,
        height: u64,
        fps: f64,
    },
}

#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn regular(metadata: &Metadata) -> Option<Self> {
        metadata.is_file().then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

pub(super) struct Sample {
    path: PathBuf,
    probe: Mutex<Option<(Stamp, Option<Probe>)>>,
}

impl Sample {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            probe: Mutex::new(None),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) async fn probe(&self) -> Option<Probe> {
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let mut previous = timeout_at(deadline, self.probe.lock()).await.ok()?;
        let path = self.path.clone();
        let (file, stamp) = timeout_at(
            deadline,
            tokio::task::spawn_blocking(move || open_regular(&path)),
        )
        .await
        .ok()?
        .ok()??;
        if let Some((old, found)) = previous.as_ref()
            && old == &stamp
        {
            return found.clone();
        }
        let found = timeout_at(deadline, inspect(file)).await.ok().flatten();
        if found.is_some() {
            // Playback opens the administrator's canonical path independently.
            // Do not hand it evidence collected from a file changed mid-probe.
            let current = timeout_at(deadline, tokio::fs::symlink_metadata(&self.path))
                .await
                .ok()?
                .ok()?;
            if Stamp::regular(&current).as_ref() != Some(&stamp) {
                return None;
            }
        }
        // Negative results are also tied to this version of the file. A bad
        // header or missing tool must not cost a new timeout on every Play.
        *previous = Some((stamp, found.clone()));
        found
    }
}

fn open_regular(path: &Path) -> Option<(File, Stamp)> {
    // Pin and inspect the inode before opening it for real I/O. A replaced
    // symlink, FIFO or device node must not be opened by the probe.
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let stamp = Stamp::regular(&handle.metadata().ok()?)?;
    Some((handle, stamp))
}

async fn inspect(handle: File) -> Option<Probe> {
    let (file, work) = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/proc/self/fd/{}", handle.as_raw_fd()))?;
        let work = tempfile::Builder::new().prefix("lineup-local-").tempdir()?;
        std::fs::write(work.path().join("probe.lua"), SCRIPT)?;
        Ok((file, work))
    })
    .await
    .ok()?
    .ok()?;
    let mut script = std::ffi::OsString::from("--script=");
    script.push(work.path().join("probe.lua"));
    let exe = std::env::var_os("LINEUP_MPV").unwrap_or_else(|| "mpv".into());
    let mut command = Command::new(exe);
    command
        // Avoid reserving a separate glibc arena per mpv worker under
        // RLIMIT_AS. The probe reads headers only; it has no decoder threads.
        .env("MALLOC_ARENA_MAX", "1")
        .kill_on_drop(true)
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "--no-config",
            "--no-terminal",
            "--no-ytdl",
            "--no-osc",
            "--no-load-scripts",
            "--no-load-auto-profiles",
            "--no-resume-playback",
            "--no-access-references",
            "--no-autoload-files",
            "--vo=null",
            "--ao=null",
            "--vid=no",
            "--aid=no",
            "--sid=no",
            "--hwdec=no",
            // Probe container headers before track selection; never decode to
            // guess a missing property or interpret a playlist or reference.
            "--demuxer=lavf",
            "--demuxer-lavf-probe-info=no",
            "--demuxer-lavf-probesize=256KiB",
            concat!(
                "--demuxer-lavf-o=protocol_whitelist=none,max_streams=32,",
                "format_whitelist=[mov,matroska,webm,avi,mpegts,mpeg,flv,ogg,wav,mp3,flac,aac]"
            ),
        ])
        .arg(script)
        .arg("--")
        .arg("fd://0");
    // Cap malformed container indexes and metadata independently of the
    // elapsed timeout. No core dump of potentially private media data.
    unsafe {
        command.pre_exec(|| {
            for (resource, cap) in [
                (libc::RLIMIT_AS, 512 * 1024 * 1024),
                (libc::RLIMIT_DATA, 128 * 1024 * 1024),
                (libc::RLIMIT_CPU, 2),
                (libc::RLIMIT_CORE, 0),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: cap,
                    rlim_max: cap,
                };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let mut report = Vec::new();
    child
        .stdout
        .take()?
        .take(MAX_REPORT_BYTES)
        .read_to_end(&mut report)
        .await
        .ok()?;
    if report.len() as u64 == MAX_REPORT_BYTES || child.wait().await.ok()?.code() != Some(REPORTED)
    {
        return None;
    }
    parse(&report)
}

fn parse(report: &[u8]) -> Option<Probe> {
    let report: Value = serde_json::from_slice(report).ok()?;
    match report["videos"].as_u64()? {
        0 if report["audio"] == true => Some(Probe::Audio),
        1 => {
            let codec = report["codec"].as_str().filter(|s| !s.is_empty())?;
            let width = report["width"].as_u64().filter(|&n| n > 0)?;
            let height = report["height"].as_u64().filter(|&n| n > 0)?;
            let fps = report["fps"]
                .as_f64()
                .filter(|n| n.is_finite() && *n > 0.0)?;
            Some(Probe::Video {
                codec: codec.into(),
                width,
                height,
                fps,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_requires_a_single_non_image_video_track_with_complete_metadata() {
        let report =
            br#"{"videos":1,"codec":"h264","width":1920,"height":1080,"fps":59.94,"audio":true}"#;
        assert_eq!(
            parse(report),
            Some(Probe::Video {
                codec: "h264".into(),
                width: 1920,
                height: 1080,
                fps: 59.94,
            })
        );
        assert_eq!(parse(br#"{"videos":0,"audio":true}"#), Some(Probe::Audio));
        for report in [
            br#"{"videos":0,"audio":false}"#.as_slice(),
            br#"{"videos":1,"audio":true}"#,
            br#"{"videos":1,"width":1920,"height":1080,"fps":60}"#,
            br#"{"videos":1,"codec":"h264","width":0,"height":1080,"fps":60}"#,
            br#"{"videos":1,"codec":"h264","width":1920,"height":1080,"fps":0}"#,
            br#"{"videos":2,"codec":"h264","width":1920,"height":1080,"fps":60}"#,
        ] {
            assert_eq!(parse(report), None);
        }
    }

    #[test]
    fn local_probe_rejects_replaced_symlinks_and_special_files() {
        let work = tempfile::tempdir().unwrap();
        let file = work.path().join("sample");
        let link = work.path().join("link");
        std::fs::write(&file, b"sample").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(open_regular(&link).is_none());
        assert!(open_regular(Path::new("/dev/null")).is_none());
    }

    #[test]
    fn local_probe_does_not_reuse_evidence_for_an_atomically_replaced_file() {
        let work = tempfile::tempdir().unwrap();
        let file = work.path().join("sample");
        let replacement = work.path().join("replacement");
        std::fs::write(&file, b"old").unwrap();
        std::fs::write(&replacement, b"new").unwrap();
        let (_old_handle, old) = open_regular(&file).unwrap();
        std::fs::rename(&replacement, &file).unwrap();
        let (_, new) = open_regular(&file).unwrap();
        assert!(old != new);
    }

    #[tokio::test]
    #[ignore = "requires mpv with Lua support"]
    async fn seekable_mpv_probe_detects_the_included_h264_fixture() {
        let sample = Sample::new(PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/samples/h264-1080p60.mp4"
        )));
        assert_eq!(
            sample.probe().await,
            Some(Probe::Video {
                codec: "h264".into(),
                width: 1920,
                height: 1080,
                fps: 60.,
            })
        );
    }
}

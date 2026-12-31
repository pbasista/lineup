mod worker;

use std::{
    io,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    sync::{Semaphore, mpsc},
    time::timeout,
};

pub(super) use super::youtube::policy::Profile;
pub(super) use worker::Primer;

use super::{clean_playlist_title, item, network, playlist_import_name, video_id, youtube::policy};

const MAX_VIDEO_OUTPUT: usize = 6 * 1024 * 1024;
const MAX_ENTRY_OUTPUT: usize = 64 * 1024;
const MAX_STDERR: usize = 128 * 1024;
pub(super) const VIDEO_TIMEOUT: Duration = Duration::from_secs(75);
pub(super) const QUICK_TRACK_TIMEOUT: Duration = Duration::from_secs(3);
// Leave most of the resolution deadline for the normal JS-capable fallback.
pub(super) const RECOVERY_TIMEOUT: Duration = Duration::from_secs(17);
// Let the controller see one item beyond its 1000-video limit.
const MAX_ENTRIES: usize = 1001;
const SYSTEM_PATH: &str = "/usr/bin:/bin";
const PLAYLIST_FIELDS: &str = "%(.{id,ie_key,title,channel,uploader,duration,availability,thumbnail,thumbnails,live_status,upload_date,view_count,like_count,dislike_count,playlist_title,playlist_channel,playlist_uploader})j";
const VIDEO_FIELDS: &str = "%(.{id,ie_key,title,fulltitle,channel,uploader,duration,availability,age_limit,has_drm,thumbnail,thumbnails,live_status,upload_date,view_count,like_count,dislike_count,subtitles,automatic_captions})j";
const FORMAT_FIELDS: &str = "%(formats.:.{format_id,format_note,url,protocol,ext,acodec,vcodec,width,height,fps,filesize,abr,tbr,language,language_preference,http_headers,dynamic_range,has_drm,is_from_start,rows,columns,fragments})j";
static PLAYBACK: Semaphore = Semaphore::const_new(1);
static IMPORT: Semaphore = Semaphore::const_new(1);

enum Mode {
    Video(Profile),
    Live,
    Playlist,
}

#[derive(Debug)]
pub(super) struct NoFormats;

impl std::fmt::Display for NoFormats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("YouTube returned no usable formats")
    }
}

impl std::error::Error for NoFormats {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Terminal(&'static str);

impl Terminal {
    pub(super) const RATE_LIMITED: Self = Self("YouTube is rate-limiting requests");
    const BOT_SIGN_IN: Self =
        Self("YouTube requires this player to sign in to confirm it isn't a bot.");
    pub(super) const RESTRICTED: Self = Self("This YouTube item is unavailable or restricted");
    pub(super) const LIVE_UNAVAILABLE: Self =
        Self("YouTube has not provided a compatible direct stream for this live or upcoming item");

    pub(super) fn limits_speculation(self) -> bool {
        matches!(self, Self::BOT_SIGN_IN | Self::RATE_LIMITED)
    }
}

impl std::fmt::Display for Terminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Terminal {}

struct Extractor(Child);

impl Extractor {
    fn kill_group(&self) {
        if let Some(pid) = self.0.id() {
            // Cancel the extractor and its JS runtime together, even if a pipe was full.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

impl Drop for Extractor {
    fn drop(&mut self) {
        self.kill_group();
    }
}

fn executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn runtime(tool: &Path, name: &str) -> Option<PathBuf> {
    // The updater may pin Deno or a symlink to a verified system runtime in the same bundle.
    let adjacent = tool.with_file_name(name);
    if executable(&adjacent) {
        return Some(adjacent);
    }
    SYSTEM_PATH
        .split(':')
        .chain(["/usr/local/bin"])
        .find_map(|dir| {
            let dir = Path::new(dir);
            let path = dir.join(name).canonicalize().ok()?;
            (executable(&path)
                && path.ancestors().chain(dir.ancestors()).all(|entry| {
                    entry
                        .metadata()
                        .is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
                }))
            .then_some(path)
        })
}

async fn canonical_tool(tool: &Path) -> Result<PathBuf> {
    tokio::fs::canonicalize(tool)
        .await
        .context("YouTube extractor is not installed")
}

struct Job {
    listener: TcpListener,
    process: Extractor,
    _work: tempfile::TempDir,
}

async fn prepare(
    tool: &Path,
    mode: Mode,
    worker: bool,
) -> Result<(tempfile::TempDir, TcpListener, Command)> {
    let work = tempfile::tempdir().context("Create a private extractor directory")?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Start YouTube egress guard")?;
    let mut command = Command::new(tool);
    command
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("HOME", work.path())
        .env("TMPDIR", work.path())
        .env("XDG_CACHE_HOME", work.path())
        .env("DENO_DIR", work.path().join("deno"))
        .env("DENO_NO_UPDATE_CHECK", "1")
        .env("PYTHONUTF8", "1")
        .current_dir(work.path())
        .args([
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-js-runtimes",
            "--no-remote-components",
            "--no-cache-dir",
            "--no-update",
            "--no-progress",
            "--skip-download",
            "--simulate",
            "--no-check-formats",
            "--xff",
            "never",
            "--socket-timeout",
            "8",
            "--extractor-retries",
            if matches!(mode, Mode::Video(Profile::Recovery)) {
                "0"
            } else {
                "1"
            },
            "--use-extractors",
            if worker {
                "lineup:input,youtube,youtube:tab"
            } else {
                "youtube,youtube:tab"
            },
            "--proxy",
        ])
        .arg(format!("http://{}", listener.local_addr()?));
    match mode {
        Mode::Video(_) | Mode::Live => {
            let (profile, hls) = match mode {
                Mode::Video(profile) => (profile, false),
                _ => (Profile::Full, true),
            };
            if profile != Profile::Fast {
                // Discovery can find captions even without a direct stream.
                command.arg("--ignore-no-formats-error");
            }
            if profile == Profile::Full {
                for name in ["deno", "node"] {
                    if let Some(path) = runtime(tool, name) {
                        let mut arg = std::ffi::OsString::from(format!("{name}:"));
                        arg.push(path);
                        command.arg("--js-runtimes").arg(arg);
                    }
                }
            }
            command.args([
                "--no-playlist",
                // Select any single A/V format for yt-dlp's simulated download.
                // The print template still sees all formats; LineUp picks the tracks.
                "--format",
                "best*",
                "--extractor-args",
                match profile {
                    // This built-in client can supply direct formats without JS.
                    // yt-dlp still enforces the client's normal playback checks.
                    Profile::Fast => "youtube:player_client=visionos;skip=hls,dash",
                    // The built-in iOS Producer client offers direct H.264/AAC
                    // without a JS runtime. Recovery checks the selected tracks.
                    Profile::Recovery => "youtube:player_client=ios_producer;skip=hls,dash",
                    Profile::Full if hls => "youtube:skip=dash",
                    Profile::Full => "youtube:skip=hls,dash",
                },
                "--print",
                VIDEO_FIELDS,
                "--print",
                FORMAT_FIELDS,
            ]);
        }
        Mode::Playlist => {
            command
                .args([
                    "--yes-playlist",
                    "--flat-playlist",
                    "--lazy-playlist",
                    "--playlist-end",
                ])
                .arg(MAX_ENTRIES.to_string())
                .args(["--print", PLAYLIST_FIELDS]);
        }
    }
    command
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    Ok((work, listener, command))
}

impl Job {
    async fn start(tool: &Path, url: &str, mode: Mode) -> Result<Self> {
        let (work, listener, mut command) = prepare(tool, mode, false).await?;
        let process = command
            .args(["--", url])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("Start the YouTube extractor")?;
        Ok(Self {
            listener,
            process: Extractor(process),
            _work: work,
        })
    }

    async fn run<T>(
        mut self,
        stdout: impl AsyncFnOnce(tokio::process::ChildStdout) -> Result<T>,
    ) -> Result<(T, Vec<u8>, ExitStatus)> {
        let child = &mut self.process.0;
        let out = child.stdout.take().expect("piped stdout");
        let err = child.stderr.take().expect("piped stderr");
        tokio::select! {
            result = async {
                let (out, err) = tokio::try_join!(stdout(out), bounded(err, MAX_STDERR))?;
                // Keep the process group ID until neither pipe can be held by a descendant.
                let status = child.wait().await.context("Wait for the YouTube extractor")?;
                Ok((out, err, status))
            } => result,
            result = network::serve(self.listener) => {
                result.context("YouTube egress guard failed")?;
                unreachable!("egress guard only returns on failure")
            }
        }
    }
}

pub(super) async fn prime(primer: &Primer, tool: &Path) -> Result<()> {
    let (Ok(_playback), Ok(_import)) = (PLAYBACK.try_acquire(), IMPORT.try_acquire()) else {
        return Ok(());
    };
    primer.start(tool).await
}

async fn bounded(reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut buffer)
        .await?;
    ensure!(
        buffer.len() <= limit,
        "YouTube extraction exceeded its output limit"
    );
    Ok(buffer)
}

fn terminal_diagnostic(message: &str) -> Option<Terminal> {
    let contains = |needles: &[&str]| needles.iter().any(|needle| message.contains(needle));
    if contains(&[
        "http error 429",
        "rate-limited by youtube",
        "this content isn't available, try again later",
    ]) {
        Some(Terminal::RATE_LIMITED)
    } else if contains(&[
        "sign in to confirm you're not a bot",
        "sign in to confirm you’re not a bot",
    ]) {
        Some(Terminal::BOT_SIGN_IN)
    } else if contains(&[
        "private video",
        "video is private",
        "video unavailable",
        "video is unavailable",
        "has been removed",
        "members-only",
        "not available in your country",
        "not made this video available in your country",
        "sign in to confirm",
        "being asked to sign in",
        "age-restricted",
        "verify your age",
        "drm protected",
        "captcha challenge before playback",
        "this playlist does not exist",
        "this playlist is not available",
    ]) {
        Some(Terminal::RESTRICTED)
    } else {
        None
    }
}

pub(super) fn retryable_formats(info: &Value, stderr: &[u8]) -> bool {
    !policy::restricted(info)
        && terminal_diagnostic(&String::from_utf8_lossy(stderr).to_ascii_lowercase()).is_none()
}

pub(super) fn diagnostic(stderr: &[u8]) -> Option<anyhow::Error> {
    diagnostic_message(&String::from_utf8_lossy(stderr).to_ascii_lowercase())
}

fn diagnostic_message(message: &str) -> Option<anyhow::Error> {
    if let Some(error) = terminal_diagnostic(message) {
        return Some(error.into());
    }
    let contains = |needles: &[&str]| needles.iter().any(|needle| message.contains(needle));
    let reason = if contains(&[
        "tunnel connection failed: 403",
        "connect tunnel failed, response 403",
    ]) {
        "The YouTube egress guard blocked a connection"
    } else if message.contains("http error 403") {
        "YouTube refused the request (HTTP 403)"
    } else if contains(&[
        "certificate verify failed",
        "certificate verification failed",
    ]) {
        "Could not verify YouTube's HTTPS certificate"
    } else if contains(&["no such option", "unrecognized option"]) {
        "The installed YouTube extractor does not support the required options"
    } else if contains(&[
        "no supported javascript runtime",
        "no javascript runtime",
        "no usable challenge solver",
    ]) {
        "YouTube playback needs a supported Deno or Node runtime and the bundled challenge solver"
    } else if message.contains("javascript heap out of memory") {
        "The YouTube JavaScript runtime ran out of memory"
    } else if contains(&[
        "timed out",
        "connection refused",
        "connection reset",
        "unable to download webpage",
        "network is unreachable",
        "temporary failure",
        "name or service not known",
        "502 bad gateway",
        "504 gateway timeout",
        "response 502",
        "response 504",
        "http error 503",
    ]) {
        "Could not reach YouTube"
    } else if contains(&["error running node process", "error running deno process"]) {
        "The YouTube JavaScript runtime failed while preparing playback"
    } else if contains(&[
        "signature solving failed",
        "n challenge solving failed",
        "po token",
    ]) {
        "YouTube did not provide compatible formats; the extractor may need an update"
    } else {
        return None;
    };
    Some(anyhow!(reason))
}

fn decode<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T> {
    // serde_json's error can include the actual value; never expose extractor output.
    serde_json::from_slice(data)
        .map_err(|_| anyhow!("Invalid structured output from the YouTube extractor"))
}

fn video_status(stderr: &[u8], profile: Profile, success: bool, exited: bool) -> Result<()> {
    // Older yt-dlp builds can fall back to their own default client after
    // warning about an unsupported client. That is not alternate recovery.
    if profile == Profile::Recovery
        && String::from_utf8_lossy(stderr).contains("Skipping unsupported client \"ios_producer\"")
    {
        return Err(diagnostic(stderr)
            .filter(|error| error.is::<Terminal>())
            .unwrap_or_else(|| NoFormats.into()));
    }
    if !success {
        let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
        let failure = diagnostic_message(&message);
        if profile != Profile::Full
            && exited
            && failure
                .as_ref()
                .is_none_or(|error| profile == Profile::Fast && !error.is::<Terminal>())
            && message
                .lines()
                .filter(|line| line.starts_with("error:"))
                .any(|line| {
                    line.contains("requested format is not available")
                        || line.contains("no video formats found")
                })
        {
            return Err(NoFormats.into());
        }
        return Err(failure.unwrap_or_else(|| {
            if !exited {
                anyhow!("The YouTube extractor was terminated")
            } else {
                anyhow!("YouTube extraction failed; the extractor may need an update")
            }
        }));
    }
    Ok(())
}

pub(super) async fn video(
    tool: &Path,
    url: &str,
    profile: Profile,
    primer: &Primer,
) -> Result<(Value, Vec<u8>)> {
    timeout(VIDEO_TIMEOUT, async {
        let _slot = PLAYBACK.acquire().await?;
        let mut trace = (profile != Profile::Full)
            .then(worker::FastTrace::new)
            .flatten();
        let result = async {
            let tool = canonical_tool(tool).await?;
            if profile != Profile::Full
                && let Some(result) = primer.video(&tool, url, profile, trace.as_mut()).await
            {
                return result;
            }
            video_cli(&tool, url, Mode::Video(profile), profile).await
        }
        .await;
        if let Some(trace) = trace.as_mut() {
            trace.finish(result.is_ok());
        }
        result
    })
    .await
    .context("YouTube extraction timed out")?
}

pub(super) async fn live_video(tool: &Path, url: &str) -> Result<(Value, Vec<u8>)> {
    let _slot = PLAYBACK.acquire().await?;
    let tool = canonical_tool(tool).await?;
    video_cli(&tool, url, Mode::Live, Profile::Full).await
}

async fn video_cli(
    tool: &Path,
    url: &str,
    mode: Mode,
    profile: Profile,
) -> Result<(Value, Vec<u8>)> {
    let (output, stderr, status) = Job::start(tool, url, mode)
        .await?
        .run(async |reader| bounded(reader, MAX_VIDEO_OUTPUT).await)
        .await?;
    video_status(&stderr, profile, status.success(), status.code().is_some())?;
    decode_video(&output, stderr)
}

fn decode_video(output: &[u8], stderr: Vec<u8>) -> Result<(Value, Vec<u8>)> {
    let mut lines = output
        .split(|b| *b == b'\n')
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty());
    let meta = lines.next().ok_or_else(|| {
        diagnostic(&stderr).unwrap_or_else(|| anyhow!("YouTube returned no video metadata"))
    })?;
    let mut info: Value = decode(meta)?;
    let Some(info_map) = info.as_object_mut() else {
        bail!("Invalid YouTube video metadata")
    };
    let formats: Vec<Value> = match lines.next() {
        Some(b"NA") | None => Vec::new(),
        Some(line) => decode(line)?,
    };
    ensure!(
        lines.next().is_none(),
        "Unexpected extra YouTube extractor output"
    );
    // yt-dlp appends a download timestamp to the title of a live broadcast.
    if info_map.get("live_status").is_some_and(|s| s == "is_live")
        && let Some(title) = info_map.remove("fulltitle").filter(|v| v.is_string())
    {
        info_map.insert("title".into(), title);
    }
    info_map.insert("formats".into(), Value::Array(formats));
    Ok((info, stderr))
}

async fn entries(stdout: impl AsyncRead + Unpin, tx: &mpsc::Sender<Value>) -> Result<usize> {
    let mut stdout = BufReader::new(stdout);
    let mut buffer = Vec::new();
    let mut emitted = 0;
    for _ in 0..MAX_ENTRIES {
        buffer.clear();
        let size = (&mut stdout)
            .take((MAX_ENTRY_OUTPUT + 1) as u64)
            .read_until(b'\n', &mut buffer)
            .await?;
        if size == 0 {
            return Ok(emitted);
        }
        ensure!(
            size <= MAX_ENTRY_OUTPUT,
            "YouTube playlist entry exceeded its output limit"
        );
        if buffer.trim_ascii().is_empty() {
            continue;
        }
        let entry: Value = decode(&buffer)?;
        if entry["ie_key"].as_str().is_some_and(|key| key != "Youtube") {
            continue;
        }
        if let Some(id) = entry["id"].as_str().filter(|id| video_id(id)) {
            let mut item = item(id, &entry, 0.0);
            if emitted == 0
                && let Some(title) = entry["playlist_title"]
                    .as_str()
                    .and_then(clean_playlist_title)
            {
                let owner = ["playlist_channel", "playlist_uploader"]
                    .into_iter()
                    .find_map(|field| entry[field].as_str().and_then(clean_playlist_title));
                item["_playlist_name"] = Value::String(playlist_import_name(title, owner));
            }
            tx.send(item)
                .await
                .map_err(|_| io::Error::other("Playlist import cancelled"))?;
            emitted += 1;
        }
    }
    ensure!(
        stdout.fill_buf().await?.is_empty(),
        "YouTube playlist exceeded its item limit"
    );
    Ok(emitted)
}

pub(super) async fn playlist(tool: &Path, url: &str, tx: &mpsc::Sender<Value>) -> Result<()> {
    tokio::select! {
        biased;
        _ = tx.closed() => Ok(()),
        result = timeout(Duration::from_secs(90), async {
            // Startup priming also holds this permit. Queue behind it just as
            // foreground playback does, without losing cancellation or the deadline.
            let _slot = IMPORT.acquire().await?;
            let tool = canonical_tool(tool).await?;
            let (len, stderr, status) = Job::start(&tool, url, Mode::Playlist).await?
                .run(async |reader| entries(reader, tx).await).await?;
            ensure!(status.success() && len > 0, diagnostic(&stderr).unwrap_or_else(|| {
                if status.success() { anyhow!("YouTube returned no playlist entries") }
                else { anyhow!("YouTube playlist import could not finish") }
            }));
            Ok(())
        }) => result.context("YouTube playlist import timed out")?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn playlist_during_warmup_waits_and_can_be_cancelled() {
        let _warming_up = IMPORT.acquire().await.unwrap();
        let (tx, rx) = mpsc::channel(1);
        let import = playlist(
            Path::new("yt-dlp"),
            "https://www.youtube.com/playlist?list=PL123",
            &tx,
        );
        tokio::pin!(import);
        tokio::select! {
            biased;
            result = &mut import => panic!("import did not wait for warm-up: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        drop(rx);
        timeout(Duration::from_secs(1), import)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn playlist_emits_before_eof_and_preserves_duplicate_and_unavailable_entries() {
        let (mut writer, reader) = tokio::io::duplex(512);
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(async move { entries(reader, &tx).await.unwrap() });
        writer
            .write_all(br#"{"id":"invalid","playlist_title":"Invalid entry"}
{"id":"abcdefghijk","ie_key":"Other","playlist_title":"Other extractor"}
{"id":"abcdefghijk","title":"First","channel":"Clip uploader","ie_key":"Youtube","upload_date":"20240229","view_count":0,"playlist_title":" \tThe\n playlist ","playlist_channel":"\t","playlist_uploader":" Curator "}
"#)
            .await
            .unwrap();
        let first = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        writer
            .write_all(
                br#"{"id":"abcdefghijk","title":"First","playlist_title":"The playlist"}
{"id":"lmnopqrstuv","title":"[Deleted video]","playlist_title":"The playlist"}
"#,
            )
            .await
            .unwrap();
        let second = rx.recv().await.unwrap();
        let third = rx.recv().await.unwrap();
        drop(writer);
        assert_eq!(task.await.unwrap(), 3);
        assert_eq!(first["id"], second["id"]);
        assert_ne!(first["key"], second["key"]);
        assert_eq!(first["upload_date"], "2024-02-29");
        assert_eq!(first["view_count"], 0);
        assert!(first.get("like_count").is_none());
        assert_eq!(first["_playlist_name"], "Curator - The playlist");
        assert_eq!(first["channel"], "Clip uploader");
        assert!(second.get("view_count").is_none());
        assert!(second.get("_playlist_name").is_none());
        assert!(third.get("_playlist_name").is_none());
        assert_eq!(third["status"], "deleted");
    }

    #[tokio::test]
    async fn playlist_without_owner_does_not_use_clip_uploader() {
        let (tx, mut rx) = mpsc::channel(1);
        let entry =
            br#"{"id":"abcdefghijk","title":"Track","uploader":"Singer","playlist_title":"Songs"}
"#;
        assert_eq!(entries(entry.as_slice(), &tx).await.unwrap(), 1);
        let clip = rx.recv().await.unwrap();
        assert_eq!(clip["_playlist_name"], "Songs");
        assert_eq!(clip["channel"], "Singer");
    }

    #[tokio::test]
    async fn bounds_output_even_without_a_newline() {
        let (tx, _) = mpsc::channel(1);
        assert!(
            entries(tokio::io::repeat(b'x'), &tx)
                .await
                .unwrap_err()
                .to_string()
                .contains("output limit")
        );
        assert!(bounded(tokio::io::repeat(b'x'), 100).await.is_err());
    }

    #[tokio::test]
    async fn streams_long_playlists_and_delivers_the_controllers_overflow_item() {
        for count in [300, 1000, 1001] {
            let input: String = (0..count)
                .map(|index| format!("{{\"id\":\"{index:011}\"}}\n"))
                .collect();
            let (tx, mut rx) = mpsc::channel::<Value>(16);
            let consume = async {
                for index in 0..count {
                    let entry = rx.recv().await.unwrap();
                    assert_eq!(entry["id"], format!("{index:011}"));
                }
            };
            let produce = async move { entries(input.as_bytes(), &tx).await.unwrap() };
            let (emitted, ()) = tokio::join!(produce, consume);
            assert_eq!(emitted, count);
            assert!(rx.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn never_emits_past_the_extraction_ceiling() {
        let input = "{\"id\":\"abcdefghijk\"}\n".repeat(MAX_ENTRIES + 1);
        let (tx, mut rx) = mpsc::channel(MAX_ENTRIES + 1);
        let error = entries(input.as_bytes(), &tx).await.unwrap_err();
        assert!(error.to_string().contains("item limit"));
        let mut delivered = 0;
        while rx.try_recv().is_ok() {
            delivered += 1;
        }
        assert_eq!(delivered, MAX_ENTRIES);
    }

    #[tokio::test]
    async fn resolves_synthetic_metadata_via_the_subprocess() {
        let work = tempfile::tempdir().unwrap();
        let tool = work.path().join("yt-dlp");
        std::fs::write(&tool, r#"#!/bin/sh
printf '%s\n' '{"id":"abcdefghijk","title":"Synthetic fixture","like_count":123,"dislike_count":0}'
printf '%s\n' '[{"format_id":"140","protocol":"https","vcodec":"none","acodec":"mp4a.40.2","url":"https://rr1.googlevideo.com/videoplayback?sig=fixture"}]'
printf '%s\n' 'WARNING: Some alternate formats are not available' >&2
"#).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        let resolved = super::super::Resolver::default()
            .resolve(
                &tool,
                "https://youtu.be/abcdefghijk",
                &Value::Null,
                &Value::Null,
                false,
            )
            .await
            .unwrap();
        assert_eq!(resolved["item"]["title"], "Synthetic fixture");
        assert_eq!(resolved["item"]["like_count"], 123);
        assert_eq!(resolved["item"]["dislike_count"], 0);
        assert_eq!(resolved["audio"]["format"], "140");
    }

    #[tokio::test]
    async fn retries_format_shortfalls_not_restrictions_or_other_extractor_failures() {
        let work = tempfile::tempdir().unwrap();
        let tool = work.path().join("yt-dlp");
        std::fs::write(
            &tool,
            r#"#!/bin/sh
case "$*" in
    *aaaaaaaaaaa) echo 'WARNING: HTTP Error 429: Too Many Requests' >&2 ;;
    *bbbbbbbbbbb) echo 'WARNING: This video is age-restricted' >&2 ;;
    *ccccccccccc) echo 'ERROR: Unable to download webpage: Connection refused' >&2; exit 1 ;;
    *ddddddddddd) echo 'ERROR: [youtube] ddddddddddd: Sign in to confirm you’re not a bot.' >&2 ;;
esac
echo 'ERROR: [youtube] Requested format is not available. Use --list-formats for a list of available formats' >&2
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        let primer = Primer::default();
        for (id, expected) in [
            ("abcdefghijk", "no usable formats"),
            ("aaaaaaaaaaa", "rate-limiting"),
            ("bbbbbbbbbbb", "restricted"),
            ("ccccccccccc", "Could not reach"),
            ("ddddddddddd", "confirm it isn't a bot"),
        ] {
            let error = video(
                &tool,
                &format!("https://www.youtube.com/watch?v={id}"),
                Profile::Fast,
                &primer,
            )
            .await
            .unwrap_err();
            assert_eq!(error.is::<NoFormats>(), id == "abcdefghijk");
            assert_eq!(
                error.is::<Terminal>(),
                matches!(id, "aaaaaaaaaaa" | "bbbbbbbbbbb" | "ddddddddddd")
            );
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn a_partial_format_table_does_not_override_availability_or_rate_limits() {
        let info = serde_json::json!({"availability": "public", "formats": []});
        assert!(retryable_formats(
            &info,
            b"WARNING: No video formats found!"
        ));
        assert!(!retryable_formats(
            &info,
            b"WARNING: This content isn't available, try again later"
        ));
        let restricted = serde_json::json!({"availability": "needs_auth", "formats": []});
        assert!(!retryable_formats(&restricted, b""));
    }

    #[test]
    fn diagnostics_never_forward_credentials_or_signed_urls() {
        let msg = diagnostic(b"ERROR: unable to download webpage https://rr1.googlevideo.com/videoplayback?sig=private").unwrap();
        assert!(!msg.to_string().contains("sig=private"));
        assert!(diagnostic(b"secret-value").is_none());
    }

    #[test]
    fn distinguishes_item_restrictions_from_proxy_and_runtime_failures() {
        for (stderr, expected) in [
            (
                "ERROR: Sign in to confirm you're not a bot",
                "confirm it isn't a bot",
            ),
            (
                "ERROR: Unable to download webpage: HTTP Error 429: Too Many Requests",
                "rate-limiting",
            ),
            (
                "ERROR: Unable to download webpage: Tunnel connection failed: 403 Forbidden",
                "egress guard blocked",
            ),
            (
                "ERROR: CONNECT tunnel failed, response 504",
                "reach YouTube",
            ),
            (
                "WARNING: Error running node process (returncode: -6): JavaScript heap out of memory",
                "out of memory",
            ),
            (
                "yt-dlp: error: no such option: --no-js-runtimes",
                "required options",
            ),
        ] {
            let diagnostic = diagnostic(stderr.as_bytes()).unwrap().to_string();
            assert!(diagnostic.contains(expected), "{diagnostic}");
        }
    }
}

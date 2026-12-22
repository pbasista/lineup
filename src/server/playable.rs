use std::{
    fs::File,
    io::{self, Seek},
    os::fd::AsRawFd,
    os::unix::fs::FileExt,
    pin::Pin,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::timeout,
};
use tokio_util::io::ReaderStream;

use crate::cache::{Cache, Download, DownloadTrack, Kind};

const CHUNK: usize = 64 * 1024;

type ByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

pub(super) struct Playable {
    pub(super) extension: &'static str,
    pub(super) mime: &'static str,
    pub(super) length: u64,
    pub(super) stream: ByteStream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Container {
    Mp4,
    Mov,
    Webm,
    Matroska,
    Ogg,
    Opus,
}

impl Container {
    fn from_extension(extension: &str) -> Option<Self> {
        Some(match extension {
            "mp4" | "m4a" => Self::Mp4,
            "mov" => Self::Mov,
            "webm" => Self::Webm,
            "mkv" | "mka" => Self::Matroska,
            "ogg" | "oga" => Self::Ogg,
            "opus" => Self::Opus,
            _ => return None,
        })
    }

    fn attachment(self, kind: Kind) -> (&'static str, &'static str) {
        match (self, kind == Kind::Audio) {
            (Self::Mp4, true) => ("m4a", "audio/mp4"),
            (Self::Mp4, false) => ("mp4", "video/mp4"),
            (Self::Mov, _) => ("mov", "video/quicktime"),
            (Self::Webm, true) => ("webm", "audio/webm"),
            (Self::Webm, false) => ("webm", "video/webm"),
            (Self::Matroska, true) => ("mka", "audio/x-matroska"),
            (Self::Matroska, false) => ("mkv", "video/x-matroska"),
            (Self::Ogg, true) => ("ogg", "audio/ogg"),
            (Self::Ogg, false) => ("ogv", "video/ogg"),
            (Self::Opus, _) => ("opus", "audio/ogg"),
        }
    }

    fn demuxer(self) -> &'static str {
        match self {
            Self::Mp4 | Self::Mov => "mov",
            Self::Webm | Self::Matroska => "matroska",
            Self::Ogg | Self::Opus => "ogg",
        }
    }

    fn audio_output(self, codec: Option<&str>) -> Self {
        match codec.and_then(|codec| codec.split('.').next()) {
            Some("mp4a" | "aac") => Self::Mp4,
            Some("opus") => Self::Opus,
            Some("vorbis") => Self::Ogg,
            _ if self == Self::Mov => Self::Mp4,
            // Older cache entries lack audio codec metadata. Stay in the
            // source's container family so the codec remains supported.
            _ => self,
        }
    }

    fn muxer(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Webm => "webm",
            Self::Matroska => "matroska",
            Self::Ogg | Self::Opus => "ogg",
        }
    }
}

fn ebml_field(data: &mut &[u8], id: bool) -> Option<u64> {
    let first = *data.first()?;
    let width = first.leading_zeros() as usize + 1;
    if width > if id { 4 } else { 8 } {
        return None;
    }
    let (field, rest) = data.split_at_checked(width)?;
    *data = rest;
    let value = u64::from(first) & if id { 0xff } else { 0xff >> width };
    Some(
        field[1..]
            .iter()
            .fold(value, |n, &b| (n << 8) | u64::from(b)),
    )
}

fn sniff(prefix: &[u8], codec: &str) -> Option<Container> {
    if let Some(mut ebml) = prefix.strip_prefix(b"\x1a\x45\xdf\xa3") {
        let length = usize::try_from(ebml_field(&mut ebml, false)?).ok()?;
        let mut header = ebml.get(..length)?;
        while !header.is_empty() {
            let id = ebml_field(&mut header, true)?;
            let length = usize::try_from(ebml_field(&mut header, false)?).ok()?;
            let (field, rest) = header.split_at_checked(length)?;
            if id == 0x4282 {
                return match field {
                    b"webm" => Some(Container::Webm),
                    b"matroska" => Some(Container::Matroska),
                    _ => None,
                };
            }
            header = rest;
        }
        return None;
    }
    if prefix.starts_with(b"OggS\0") {
        return Some(if codec == "opus" {
            Container::Opus
        } else {
            Container::Ogg
        });
    }
    if prefix.get(4..8)? == b"ftyp" {
        let brand = if prefix.starts_with(b"\0\0\0\x01") {
            16
        } else {
            8
        };
        return Some(if prefix.get(brand..brand + 4)? == b"qt  " {
            Container::Mov
        } else {
            Container::Mp4
        });
    }
    None
}

fn open_track(track: &DownloadTrack) -> Result<(File, Container)> {
    let file = track.open()?;
    let container = match Container::from_extension(&track.ext) {
        Some(container) => container,
        None => {
            let mut prefix = [0; 4096];
            let len = track.bytes.min(prefix.len() as u64) as usize;
            file.read_exact_at(&mut prefix[..len], 0)?;
            sniff(&prefix[..len], &track.codec).context("Unknown cached media container")?
        }
    };
    Ok((file, container))
}

pub(super) async fn open(download: Download, cache: &Cache) -> Result<Playable> {
    let (download, input, secondary) = tokio::task::spawn_blocking(move || {
        let (main, audio) = match &download {
            Download::Direct(track) | Download::ExtractAudio { track, .. } => (track, None),
            Download::Split { video, audio } => (video, Some(audio)),
        };
        let input = open_track(main)?;
        let secondary = audio.map(open_track).transpose()?;
        Ok::<_, anyhow::Error>((download, input, secondary))
    })
    .await
    .context("Join cached media open")??;

    let (output, kind, input_bytes) = match &download {
        Download::Direct(track) => {
            let (file, container) = input;
            let (extension, mime) = container.attachment(track.kind);
            let length = track.bytes;
            return Ok(Playable {
                extension,
                mime,
                length,
                stream: leased(download, exact(tokio::fs::File::from_std(file), length)),
            });
        }
        Download::Split { video, audio } => (
            Container::Matroska,
            Kind::Combined,
            video
                .bytes
                .checked_add(audio.bytes)
                .context("Cached media size overflow")?,
        ),
        Download::ExtractAudio { track, codec } => (
            input.1.audio_output(codec.as_deref()),
            Kind::Audio,
            track.bytes,
        ),
    };
    let (file, length) = remux(cache, input, secondary, output, input_bytes).await?;
    drop(download);
    let (extension, mime) = output.attachment(kind);
    Ok(Playable {
        extension,
        mime,
        length,
        stream: Box::pin(exact(file, length)),
    })
}

fn leased(
    download: Download,
    stream: impl Stream<Item = io::Result<Bytes>> + Send + 'static,
) -> ByteStream {
    Box::pin(stream.map(move |chunk| {
        // Keep the cache lease even when the response has not yet been polled.
        let _lease = &download;
        chunk
    }))
}

fn exact(reader: impl AsyncRead + Unpin, length: u64) -> impl Stream<Item = io::Result<Bytes>> {
    async_stream::try_stream! {
        let mut chunks = ReaderStream::with_capacity(reader.take(length), CHUNK);
        let mut remaining = length;
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            remaining -= chunk.len() as u64;
            yield chunk;
        }
        if remaining != 0 {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Cached media was truncated"))?;
        }
    }
}

fn add_input(command: &mut Command, file: &File, container: Container) {
    let demuxer = container.demuxer();
    command.args([
        "-protocol_whitelist",
        "fd",
        "-format_whitelist",
        demuxer,
        "-f",
        demuxer,
    ]);
    if demuxer == "mov" {
        command.args(["-enable_drefs", "0"]);
    }
    // Unlike file: or pipe:, fd: cannot open other paths and allows seeking in regular files.
    command
        .arg("-fd")
        .arg(file.as_raw_fd().to_string())
        .args(["-i", "fd:"]);
}

fn spawn_remux(
    (main, main_format): (File, Container),
    audio: Option<(File, Container)>,
    container: Container,
    output: File,
    limit: u64,
) -> Result<Child> {
    let mut command = Command::new("ffmpeg");
    command
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-abort_on",
            "empty_output",
        ]);
    add_input(&mut command, &main, main_format);
    if let Some((audio, format)) = &audio {
        add_input(&mut command, audio, *format);
        command.args(["-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        command.args(["-map", "0:a:0", "-map_metadata:s:a", "-1"]);
    }
    command.args([
        "-map_chapters",
        "-1",
        "-map_metadata",
        "-1",
        "-c",
        "copy",
        // fd: preserves seekability for finalized durations and indexes.
        "-fd",
        "1",
        "-f",
        container.muxer(),
        "fd:",
    ]);
    let fds = [
        Some(main.as_raw_fd()),
        audio.as_ref().map(|(file, _)| file.as_raw_fd()),
    ];
    // Set flags only in the child, retaining the original numbers so we do not overwrite
    // the command's internal descriptors. The input files stay open until spawn returns.
    unsafe {
        command.pre_exec(move || {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) == -1
            {
                return Err(io::Error::last_os_error());
            }
            for fd in fds.into_iter().flatten() {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            // Cap writes to the reserved space without relaxing an inherited limit.
            let mut size = libc::rlimit64 {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit64(libc::RLIMIT_FSIZE, &mut size) == -1 {
                return Err(io::Error::last_os_error());
            }
            size.rlim_cur = size.rlim_cur.min(limit);
            if libc::setrlimit64(libc::RLIMIT_FSIZE, &size) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .context("Start ffmpeg for cached media remux")
}

async fn remux(
    cache: &Cache,
    main: (File, Container),
    audio: Option<(File, Container)>,
    container: Container,
    input_bytes: u64,
) -> Result<(tokio::fs::File, u64)> {
    let (mut output, limit) = cache.export_file(input_bytes).await?;
    let stdout = output
        .try_clone()
        .context("Duplicate media output descriptor")?;
    let mut child = spawn_remux(main, audio, container, stdout, limit)?;
    // Allow time for startup and then scale the deadline for large disk-to-disk copies.
    let deadline = Duration::from_secs(30 + input_bytes.div_ceil(4 * 1024 * 1024));
    let status = timeout(deadline, child.wait())
        .await
        .context("Timed out finalizing cached media remux")?
        .context("Wait for ffmpeg cached media remux")?;
    ensure!(status.success(), "ffmpeg remux failed: {status}");

    tokio::task::spawn_blocking(move || {
        let length = output
            .metadata()
            .context("Read finalized media size")?
            .len();
        ensure!(
            length > 0 && length <= limit,
            "Invalid finalized media size: {length} bytes"
        );
        // The child's stdout and this descriptor share a file position.
        output.rewind().context("Rewind finalized media output")?;
        Ok((tokio::fs::File::from_std(output), length))
    })
    .await
    .context("Join finalized media file")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlabelled_media_preserves_the_on_disk_container() {
        let webm = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm";
        assert_eq!(sniff(webm, "av01"), Some(Container::Webm));
        assert_eq!(sniff(&webm[..webm.len() - 1], "av01"), None);
        assert_eq!(sniff(b"\0\0\0\x18ftypisom", "av01"), Some(Container::Mp4));
        assert_eq!(
            sniff(b"\0\0\0\x01ftyp\0\0\0\0\0\0\0\x20qt  ", "h264"),
            Some(Container::Mov),
        );
        assert_eq!(sniff(b"OggS\0", "opus"), Some(Container::Opus));
        assert_eq!(sniff(b"#EXTM3U\n", "h264"), None);
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg and ffprobe 6.1+ and space for a cache export"]
    async fn split_remux_has_duration_and_can_seek_to_a_later_keyframe() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        cache.configure(0, 1).await;

        // The small bundled clip has six seconds of H.264 and an AAC tone.
        let sample =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/h264-360p30.mp4");
        let track = || (File::open(&sample).unwrap(), Container::Mp4);
        let input_bytes = std::fs::metadata(&sample).unwrap().len() * 2;
        let (file, length) = remux(
            &cache,
            track(),
            Some(track()),
            Container::Matroska,
            input_bytes,
        )
        .await
        .unwrap();
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-read_intervals",
                "4.25%+#1",
                "-show_entries",
                "format=duration,size:stream=codec_name:packet=pts_time",
                "-of",
                "json",
                "fd:",
            ])
            .stdin(file.into_std().await)
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );

        let probe: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let size = probe["format"]["size"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let duration = probe["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        let pts = probe["packets"][0]["pts_time"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        let streams = probe["streams"].as_array().unwrap();

        assert_eq!(size, length);
        assert!((5.9..6.1).contains(&duration), "Duration: {duration}");
        assert!((3.9..4.25).contains(&pts), "Packet after seek: {pts}");
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0]["codec_name"], "h264");
        assert_eq!(streams[1]["codec_name"], "aac");
        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn direct_stream_stops_at_the_verified_length_and_reports_short_reads() {
        let bytes = b"cached";
        let capped = exact(bytes.as_slice(), 5);
        let short = exact(bytes.as_slice(), 7);
        futures_util::pin_mut!(capped, short);
        assert_eq!(capped.next().await.unwrap().unwrap(), &b"cache"[..]);
        assert!(capped.next().await.is_none());
        assert_eq!(short.next().await.unwrap().unwrap(), &bytes[..]);
        assert_eq!(
            short.next().await.unwrap().unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof,
        );
    }
}

use std::{
    ffi::OsString,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageReader, RgbImage,
    codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use reqwest::{Client, Url, header};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
    time,
};
use tokio_util::sync::CancellationToken;

const IMAGE_BYTES: usize = 2 * 1024 * 1024;
const RANGE_BYTES: u64 = 3 * 1024 * 1024;
const RANGE_CHUNK: u64 = 512 * 1024;
const RANGE_REQUESTS: usize = 12;
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn client() -> Option<Client> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(4))
        .build()
        .ok()
}

pub(super) struct Picture {
    pub path: tempfile::TempPath,
    pub width: u32,
    pub height: u32,
}

impl Picture {
    fn save(image: &RgbImage, runtime: &Path) -> Option<Arc<Self>> {
        let mut file = tempfile::Builder::new()
            .prefix("tile-")
            .tempfile_in(runtime)
            .ok()?;
        let mut bgra = Vec::with_capacity(image.as_raw().len() / 3 * 4);
        for rgb in image.as_raw().chunks_exact(3) {
            bgra.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
        }
        file.write_all(&bgra).ok()?;
        Some(Arc::new(Self {
            path: file.into_temp_path(),
            width: image.width(),
            height: image.height(),
        }))
    }

    pub(super) fn from_jpeg(bytes: &[u8], runtime: &Path) -> Option<Arc<Self>> {
        Self::save(&decode(bytes, 256)?.into_rgb8(), runtime)
    }
}

fn black(image: &RgbImage) -> bool {
    image::imageops::resize(image, 8, 8, FilterType::Triangle)
        .pixels()
        .filter(|p| 54 * u32::from(p[0]) + 183 * u32::from(p[1]) + 19 * u32::from(p[2]) >= 26 * 256)
        .take(5)
        .count()
        < 5
}

fn decode(bytes: &[u8], max_side: u32) -> Option<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    limits.max_alloc = Some(48 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    // Reuse the bounded header parser, charging the output raster against
    // the same allocation limit as ImageReader::decode.
    limits.reserve(decoder.total_bytes()).ok()?;
    decoder.set_limits(limits).ok()?;
    DynamicImage::from_decoder(decoder).ok()
}

fn provider_url(raw: &str, domains: &[&str]) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    domains
        .iter()
        .any(|d| host == *d || host.strip_suffix(d).is_some_and(|p| p.ends_with('.')))
        .then_some(url)
}

async fn image_bytes(client: &Client, url: &str) -> Option<Vec<u8>> {
    let url = provider_url(url, &["ytimg.com", "ggpht.com", "googleusercontent.com"])?;
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    if response
        .content_length()
        .is_some_and(|n| n > IMAGE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > IMAGE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

pub(super) async fn artwork(client: Client, url: String, runtime: PathBuf) -> Option<Arc<Picture>> {
    let bytes = image_bytes(&client, &url).await?;
    tokio::task::spawn_blocking(move || {
        let image = decode(&bytes, 2048)?
            .resize_to_fill(448, 252, FilterType::Triangle)
            .into_rgb8();
        Picture::save(&image, &runtime)
    })
    .await
    .ok()
    .flatten()
}

#[derive(Clone, Debug, PartialEq)]
struct Tile {
    url: String,
    time: f64,
    w: u32,
    h: u32,
    x: u32,
    y: u32,
}

fn tile(format: &Value, position: f64) -> Option<Tile> {
    let positive = |name: &str| {
        u32::try_from(format[name].as_u64()?)
            .ok()
            .filter(|n| *n > 0)
    };
    let (w, h) = (positive("width")?, positive("height")?);
    let (cols, rows) = (positive("columns")?, positive("rows")?);
    if w.checked_mul(cols)? > 3072 || h.checked_mul(rows)? > 3072 {
        return None;
    }
    let fps = format["fps"]
        .as_f64()
        .filter(|fps| *fps > 0.0 && *fps <= 60.0)?;
    let mut from = 0.0;
    for sheet in format["fragments"].as_array()? {
        let duration = sheet["duration"].as_f64().filter(|n| *n > 0.0)?;
        if position < from + duration {
            let index = (((position - from) * fps).floor() as u32).min(cols * rows - 1);
            let time = from + f64::from(index) / fps;
            return Some(Tile {
                url: sheet["url"].as_str()?.into(),
                time,
                w,
                h,
                x: index % cols * w,
                y: index / cols * h,
            });
        }
        from += duration;
    }
    None
}

#[derive(Clone)]
pub(super) struct Sheet {
    url: String,
    image: Arc<DynamicImage>,
}

pub(super) struct Scene {
    pub time: f64,
    pub frames: Vec<Arc<Picture>>,
    pub poster_jpeg: Vec<u8>,
    pub source: &'static str,
    pub bytes: u64,
    pub elapsed: Duration,
}

pub(super) struct Job {
    pub client: Option<Client>,
    pub runtime: PathBuf,
    pub exe: OsString,
    pub storyboards: Value,
    pub video: Option<String>,
    pub headers: Value,
    pub segments: Value,
    pub position: f64,
    pub clips: bool,
    pub sheet: Option<Sheet>,
    pub time_floor: f64,
}

pub(super) fn excluded(segments: &Value, stamp: f64) -> bool {
    segments.as_array().into_iter().flatten().any(|s| {
        s["start"]
            .as_f64()
            .zip(s["end"].as_f64())
            .is_some_and(|(start, end)| stamp >= start && stamp < end)
    })
}

fn poster_time(job: &Job, raw: f64) -> Option<f64> {
    let time = (raw * 1000.0).round() / 1000.0;
    [raw, time]
        .into_iter()
        .all(|stamp| {
            stamp >= 0.0
                && stamp >= job.time_floor
                && stamp <= job.position
                && !excluded(&job.segments, stamp)
        })
        .then_some(time)
}

pub(super) async fn sample(
    mut job: Job,
    cancel: CancellationToken,
) -> (Option<Scene>, Option<Sheet>) {
    let started = time::Instant::now();
    let deadline = started + PREVIEW_TIMEOUT;
    let result = if job.clips {
        capture(&job, &cancel, true, started + Duration::from_secs(2)).await
    } else {
        None
    };
    let result = if result.is_none() && !cancel.is_cancelled() {
        storyboard(&mut job, &cancel, deadline).await
    } else {
        result
    };
    let result = if result.is_none() && !cancel.is_cancelled() && time::Instant::now() < deadline {
        capture(&job, &cancel, false, deadline).await
    } else {
        result
    };
    (
        result.filter(|_| !cancel.is_cancelled()).map(|mut scene| {
            scene.elapsed = started.elapsed();
            scene
        }),
        job.sheet,
    )
}

async fn storyboard(
    job: &mut Job,
    cancel: &CancellationToken,
    deadline: time::Instant,
) -> Option<Scene> {
    let tile = job
        .storyboards
        .as_array()?
        .iter()
        .filter_map(|f| {
            let mut tile = tile(f, job.position)?;
            tile.time = poster_time(job, tile.time)?;
            Some(tile)
        })
        .min_by_key(|t| (u32::abs_diff(t.w, 160), u32::abs_diff(t.h, 90)))?;
    let mut bytes = 0;
    if job.sheet.as_ref().is_none_or(|sheet| sheet.url != tile.url) {
        let client = job.client.as_ref()?;
        let payload = tokio::select! {
            payload = time::timeout_at(deadline, image_bytes(client, &tile.url)) => payload.ok()??,
            _ = cancel.cancelled() => return None,
        };
        bytes = payload.len() as u64;
        let image = tokio::task::spawn_blocking(move || decode(&payload, 3072))
            .await
            .ok()??;
        if cancel.is_cancelled() {
            return None;
        }
        job.sheet = Some(Sheet {
            url: tile.url.clone(),
            image: Arc::new(image),
        });
    }
    let image = job.sheet.as_ref()?.image.clone();
    let runtime = job.runtime.clone();
    let time = tile.time;
    let (frame, poster_jpeg) = tokio::task::spawn_blocking(move || {
        if tile.x + tile.w > image.width() || tile.y + tile.h > image.height() {
            return None;
        }
        let image = image
            .crop_imm(tile.x, tile.y, tile.w, tile.h)
            .resize(240, 144, FilterType::Triangle)
            .into_rgb8();
        if black(&image) {
            return None;
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 75)
            .encode(
                image.as_raw(),
                image.width(),
                image.height(),
                ExtendedColorType::Rgb8,
            )
            .ok()?;
        Some((Picture::save(&image, &runtime)?, jpeg))
    })
    .await
    .ok()??;
    Some(Scene {
        time,
        frames: vec![frame],
        poster_jpeg,
        source: "Storyboard",
        bytes,
        elapsed: Duration::ZERO,
    })
}

async fn capture(
    job: &Job,
    cancel: &CancellationToken,
    clip: bool,
    deadline: time::Instant,
) -> Option<Scene> {
    if cancel.is_cancelled() {
        return None;
    }
    let video = job.video.as_deref()?;
    let (source, bridge) =
        if Path::new(video).is_absolute() && tokio::fs::metadata(video).await.ok()?.is_file() {
            (video.to_owned(), None)
        } else {
            let upstream = provider_url(video, &["googlevideo.com"]).or_else(|| {
                let url = Url::parse(video).ok()?;
                // Cache endpoints are supplied by the controller, not by an IPC/web user.
                (url.scheme() == "http"
                    && url.host_str() == Some("127.0.0.1")
                    && url.port().is_some()
                    && url.username().is_empty()
                    && url.password().is_none())
                .then_some(url)
            })?;
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .ok()?;
            let key = format!("/{:032x}", rand::random::<u128>());
            let source = format!("http://{}{key}", listener.local_addr().ok()?);
            let mut headers = header::HeaderMap::new();
            for (key, value) in super::header_fields(&job.headers) {
                let name = header::HeaderName::from_bytes(key.as_bytes()).ok()?;
                if [
                    header::USER_AGENT,
                    header::REFERER,
                    header::ORIGIN,
                    header::ACCEPT,
                    header::ACCEPT_LANGUAGE,
                ]
                .contains(&name)
                {
                    headers.insert(name, header::HeaderValue::from_str(value).ok()?);
                }
            }
            (
                source,
                Some(Bridge {
                    listener,
                    key,
                    upstream,
                    headers,
                    client: job.client.clone()?,
                    budget: if job.clips {
                        RANGE_BYTES / 2
                    } else {
                        RANGE_BYTES
                    },
                    requests: if job.clips {
                        RANGE_REQUESTS / 2
                    } else {
                        RANGE_REQUESTS
                    },
                }),
            )
        };
    let dir = tempfile::Builder::new()
        .prefix("lineup-scene-")
        .tempdir_in("/dev/shm")
        .ok()?;
    let filter = if clip {
        "--vf=lavfi=graph=[scale=w=240:h=144:force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1,fps=4,showinfo]:o=[threads=1]"
    } else {
        "--vf=lavfi=graph=[scale=w=240:h=144:force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1,showinfo]:o=[threads=1]"
    };
    let start = (job.position - if clip { 1.8 } else { 0.5 }).max(job.time_floor);
    let mut command = Command::new(&job.exe);
    command
        .env("MALLOC_ARENA_MAX", "2")
        .args(super::MPV_BUILTINS_OFF)
        .args([
            "--no-input-terminal",
            "--no-audio",
            "--no-sub",
            "--no-resume-playback",
            "--no-cache",
            "--no-keep-open",
            "--hr-seek=no",
            "--hwdec=no",
            "--vd-lavc-threads=1",
            "--demuxer-lavf-probesize=131072",
            "--demuxer-lavf-analyzeduration=1",
            "--network-timeout=3",
            "--vo=image",
            "--vo-image-format=jpg",
            "--msg-color=no",
            // mpv maps FFmpeg's AV_LOG_INFO (showinfo's timestamp lines) to verbose.
            "--msg-level=all=warn,ffmpeg=v",
            filter,
        ])
        .arg(format!("--start={start:.3}"))
        .arg(if clip { "--frames=6" } else { "--frames=1" })
        .arg(format!("--vo-image-outdir={}", dir.path().display()))
        .arg("--")
        .arg(source)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Both limits are applied only in the child, before executing mpv.
    unsafe {
        command.pre_exec(|| {
            libc::nice(12);
            let cap = libc::rlimit {
                rlim_cur: 768 * 1024 * 1024,
                rlim_max: 768 * 1024 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &cap) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?.take(32 * 1024);
    let mut stderr = child.stderr.take()?.take(32 * 1024);
    let mut stdout_log = Vec::new();
    let mut stderr_log = Vec::new();
    let capture = async {
        let (status, _, _) = tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut stdout_log),
            stderr.read_to_end(&mut stderr_log)
        )?;
        std::io::Result::Ok(status)
    };
    let mut bytes = 0;
    let bridge = async {
        match bridge {
            Some(bridge) => bridge.serve(&mut bytes).await,
            None => std::future::pending().await,
        }
    };
    let outcome = tokio::select! {
        result = time::timeout_at(deadline, capture) => result.ok()?.ok()?,
        _ = cancel.cancelled() => return None,
        _ = bridge => return None,
    };
    if !outcome.success() {
        return None;
    }
    let mut stamps = frame_times(&stdout_log);
    if stamps.is_empty() {
        stamps = frame_times(&stderr_log);
    }
    let count = if clip { 6 } else { 1 };
    // mpv can filter an extra frame before the image VO stops. Check every
    // timestamp, so a frame filtered ahead can never leak a future scene.
    if stamps.len() < count
        || stamps.iter().any(|&ts| {
            ts > job.position
                || ts < job.time_floor
                || ts < start - 12.0
                || excluded(&job.segments, ts)
        })
    {
        return None;
    }
    let time = poster_time(job, stamps[count - 1])?;
    let runtime = job.runtime.clone();
    let (frames, poster_jpeg) = tokio::task::spawn_blocking(move || {
        let mut frames = Vec::with_capacity(count);
        let mut poster_jpeg = Vec::new();
        for i in 1..=count {
            let data = std::fs::read(dir.path().join(format!("{i:08}.jpg"))).ok()?;
            let image = decode(&data, 256)?.into_rgb8();
            if black(&image) {
                return None;
            }
            frames.push(Picture::save(&image, &runtime)?);
            if i == count {
                poster_jpeg = data;
            }
        }
        Some((frames, poster_jpeg))
    })
    .await
    .ok()??;
    let source = if frames.len() > 1 {
        "Video clip"
    } else {
        "Video still"
    };
    Some(Scene {
        time,
        frames,
        poster_jpeg,
        source,
        bytes,
        elapsed: Duration::ZERO,
    })
}

fn frame_times(log: &[u8]) -> Vec<f64> {
    String::from_utf8_lossy(log)
        .lines()
        .filter_map(|line| {
            let (prefix, rest) = line.split_once("pts_time:")?;
            if !prefix.contains("showinfo") {
                return None;
            }
            rest.split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
        })
        .collect()
}

struct Bridge {
    listener: TcpListener,
    key: String,
    upstream: Url,
    headers: header::HeaderMap,
    client: Client,
    budget: u64,
    requests: usize,
}

impl Bridge {
    async fn serve(self, bytes: &mut u64) {
        let mut remaining = self.budget;
        let mut size = None;
        for _ in 0..self.requests {
            let Ok((mut stream, _)) = self.listener.accept().await else {
                return;
            };
            if remaining == 0 {
                return;
            }
            let Some((start, end)) = read_request(&mut stream, &self.key).await else {
                continue;
            };
            let end = end.min(start.saturating_add(remaining.min(RANGE_CHUNK) - 1));
            let Ok(mut response) = self
                .client
                .get(self.upstream.clone())
                .headers(self.headers.clone())
                .header(header::RANGE, format!("bytes={start}-{end}"))
                .header(header::ACCEPT_ENCODING, "identity")
                .send()
                .await
            else {
                return;
            };
            if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                return;
            }
            let Some((first, last, total)) = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| content_range(value.to_str().ok()?))
            else {
                return;
            };
            if first != start
                || last != end.min(total - 1)
                || size.is_some_and(|old| old != total)
                || response
                    .headers()
                    .get(header::CONTENT_ENCODING)
                    .is_some_and(|value| value != "identity")
            {
                return;
            }
            size = Some(total);
            let mut left = last - first + 1;
            if response.content_length().is_some_and(|len| len != left) {
                return;
            }
            // Reserve the entire response even if mpv closes the connection early to seek.
            remaining -= left;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nContent-Length: {left}\r\nContent-Range: bytes {first}-{last}/{total}\r\n\r\n"
            );
            if stream.write_all(head.as_bytes()).await.is_err() {
                continue;
            }
            while left != 0 {
                let Ok(Some(chunk)) = response.chunk().await else {
                    return;
                };
                if chunk.len() as u64 > left {
                    return;
                }
                left -= chunk.len() as u64;
                *bytes += chunk.len() as u64;
                if stream.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        }
        // The last permitted request may have provided every packet mpv needed.
        std::future::pending::<()>().await;
    }
}

async fn read_request(stream: &mut TcpStream, key: &str) -> Option<(u64, u64)> {
    let mut message = [0u8; 4096];
    let mut used = 0;
    while used < message.len() {
        let n = stream.read(&mut message[used..]).await.ok()?;
        if n == 0 {
            return None;
        }
        used += n;
        if message[..used].windows(4).any(|line| line == b"\r\n\r\n") {
            break;
        }
    }
    let (head, _) = std::str::from_utf8(&message[..used])
        .ok()?
        .split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let mut path = lines.next()?.split_ascii_whitespace();
    if path.next()? != "GET" || path.next()? != key {
        return None;
    }
    let range = lines
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| name.eq_ignore_ascii_case("range").then_some(value.trim()));
    match range {
        None => Some((0, u64::MAX)),
        Some(value) => {
            let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
            let start = start.parse().ok()?;
            let end = if end.is_empty() {
                u64::MAX
            } else {
                end.parse().ok()?
            };
            (start <= end).then_some((start, end))
        }
    }
}

fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (start.parse().ok()?, end.parse().ok()?, total.parse().ok()?);
    (start <= end && end < total).then_some((start, end, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder as _, codecs::png::PngEncoder};
    use serde_json::json;

    #[test]
    fn bounded_scene_decode_preserves_supported_pixels_and_rejects_larger_dimensions() {
        let pixels = [21, 64, 128, 255, 128, 64, 21, 64];
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&pixels, 2, 1, ExtendedColorType::Rgba8)
            .unwrap();

        assert_eq!(decode(&png, 2).unwrap().into_rgba8().as_raw(), &pixels);
        assert!(decode(&png, 1).is_none());
    }

    #[test]
    fn storyboard_respects_variable_grid_fragments_and_timestamps() {
        let format = json!({"width":120,"height":68,"columns":4,"rows":3,"fps":0.5,
            "fragments":[{"url":"first","duration":24.0},{"url":"second","duration":5.0}]});
        let last_row = tile(&format, 20.25).unwrap();
        assert_eq!((last_row.x, last_row.y, last_row.time), (240, 136, 20.0));
        let next = tile(&format, 28.5).unwrap();
        assert_eq!(
            (next.url.as_str(), next.x, next.time),
            ("second", 240, 28.0)
        );
        assert!(tile(&format, 29.0).is_none());
    }

    #[test]
    fn media_ranges_and_hosts_are_not_implicitly_trusted() {
        assert_eq!(content_range("bytes 100-199/200"), Some((100, 199, 200)));
        assert!(content_range("bytes 100-200/200").is_none());
        assert!(content_range("bytes 0-0/*").is_none());
        assert!(
            provider_url("https://googlevideo.com.evil.test/a", &["googlevideo.com"]).is_none()
        );
        assert!(
            provider_url("https://googlevideo.com@127.0.0.1/a", &["googlevideo.com"]).is_none()
        );
        assert!(provider_url("https://r1.googlevideo.com/a", &["googlevideo.com"]).is_some());
    }

    #[tokio::test]
    async fn preview_aborts_when_upstream_ignores_range() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/media", upstream.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut client, _) = upstream.accept().await.unwrap();
            assert_eq!(read_request(&mut client, "/media").await, Some((64, 128)));
            client
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nno range")
                .await
                .unwrap();
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut request = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let mut bytes = 0;
        let bridge = Bridge {
            listener,
            key: "/key".into(),
            upstream: url.parse().unwrap(),
            client: client().unwrap(),
            headers: header::HeaderMap::new(),
            budget: RANGE_BYTES,
            requests: RANGE_REQUESTS,
        };
        request
            .write_all(b"GET /key HTTP/1.1\r\nRange: bytes=64-128\r\n\r\n")
            .await
            .unwrap();
        time::timeout(Duration::from_secs(1), bridge.serve(&mut bytes))
            .await
            .unwrap();
        server.await.unwrap();
        let mut body = Vec::new();
        request.read_to_end(&mut body).await.unwrap();
        assert!(body.is_empty());
        assert_eq!(bytes, 0);
    }

    #[tokio::test]
    #[ignore = "requires mpv 0.41 with image VO and a writable /dev/shm"]
    async fn mpv_captures_past_video_still_and_clip_without_an_audio_player() {
        let runtime = tempfile::tempdir().unwrap();
        let file = runtime.path().join("test.y4m");
        let mut writer = std::fs::File::create(&file).unwrap();
        use std::io::Write;
        writer
            .write_all(b"YUV4MPEG2 W64 H36 F8:1 Ip A1:1 C420jpeg\n")
            .unwrap();
        for index in 0..64 {
            writer.write_all(b"FRAME\n").unwrap();
            writer.write_all(&[90 + index; 64 * 36]).unwrap();
            writer.write_all(&[128; 64 * 36 / 2]).unwrap();
        }
        drop(writer);
        let work = Job {
            client: None,
            runtime: runtime.path().into(),
            exe: std::env::var_os("LINEUP_MPV").unwrap_or_else(|| "mpv".into()),
            storyboards: Value::Null,
            video: Some(file.to_string_lossy().into_owned()),
            headers: Value::Null,
            segments: Value::Null,
            position: 4.0,
            clips: false,
            sheet: None,
            time_floor: 0.0,
        };
        let cancel = CancellationToken::new();
        let still = capture(
            &work,
            &cancel,
            false,
            time::Instant::now() + PREVIEW_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(still.frames.len(), 1);
        assert!(still.time <= work.position);
        let clip = capture(&work, &cancel, true, time::Instant::now() + PREVIEW_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(clip.frames.len(), 6);
        assert!(clip.time <= work.position);
    }
}

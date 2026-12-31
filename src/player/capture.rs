use std::{
    ffi::{c_int, c_ulong, c_void},
    io::Cursor,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    fs::OpenOptions,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    task::spawn_blocking,
    time::timeout,
};

use crate::native::{Library, symbol};

const JPEG_QUALITY: u8 = 88;

pub(super) fn jpeg(frame: &image::RgbImage, preview: bool) -> Result<Vec<u8>> {
    let quality = if preview { 78 } else { JPEG_QUALITY };
    if let Some(bytes) =
        TURBO_JPEG.with(|encoder| encoder.as_ref()?.encode(frame, quality, preview))
    {
        return Ok(bytes);
    }
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(frame)?;
    Ok(bytes)
}

// Reuse the optional SIMD encoder on the screenshot worker, including
// the library handle. Full resolution and 4:4:4 preserve small TV labels.
thread_local! {
    static TURBO_JPEG: Option<TurboJpeg> = TurboJpeg::new();
}

type Handle = *mut c_void;
type Compress = unsafe extern "C" fn(
    Handle,
    *const u8,
    c_int,
    c_int,
    c_int,
    c_int,
    *mut *mut u8,
    *mut c_ulong,
    c_int,
    c_int,
    c_int,
) -> c_int;
type BufSize = unsafe extern "C" fn(c_int, c_int, c_int) -> c_ulong;
type Destroy = unsafe extern "C" fn(Handle) -> c_int;

struct TurboJpeg {
    _lib: Library,
    handle: Handle,
    compress: Compress,
    buf_size: BufSize,
    destroy: Destroy,
}

impl TurboJpeg {
    fn new() -> Option<Self> {
        let lib = Library::open(c"libturbojpeg.so.0")?;
        let init = symbol!(lib, c"tjInitCompress", unsafe extern "C" fn() -> Handle);
        let compress = symbol!(lib, c"tjCompress2", Compress);
        let buf_size = symbol!(lib, c"tjBufSize", BufSize);
        let destroy = symbol!(lib, c"tjDestroy", Destroy);
        let handle = unsafe { init() };
        (!handle.is_null()).then(|| Self {
            _lib: lib,
            handle,
            compress,
            buf_size,
            destroy,
        })
    }

    fn encode(&self, frame: &image::RgbImage, quality: u8, preview: bool) -> Option<Vec<u8>> {
        const RGB: c_int = 0; // TJPF_RGB
        const SAMP_444: c_int = 0; // TJSAMP_444
        const SAMP_420: c_int = 2; // TJSAMP_420
        const NO_REALLOC: c_int = 1024; // TJFLAG_NOREALLOC

        let sampling = if preview { SAMP_420 } else { SAMP_444 };

        let (width, height) = frame.dimensions();
        let (width, height) = (c_int::try_from(width).ok()?, c_int::try_from(height).ok()?);
        let mut len = unsafe { (self.buf_size)(width, height, sampling) };
        if len == 0 || len == c_ulong::MAX {
            return None;
        }
        let mut bytes = Vec::<u8>::new();
        // The 1.2+ ABI requires worst-case capacity when reallocating is
        // disabled. Reserve it uninitialized; only the encoded bytes are
        // written. Encode straight into the returned Vec, with no copy out
        // of a separate native allocation.
        bytes.try_reserve_exact(usize::try_from(len).ok()?).ok()?;
        let mut ptr = bytes.as_mut_ptr();
        let status = unsafe {
            (self.compress)(
                self.handle,
                frame.as_ptr(),
                width,
                0,
                height,
                RGB,
                &mut ptr,
                &mut len,
                sampling,
                c_int::from(quality),
                NO_REALLOC,
            )
        };
        let len = usize::try_from(len).ok()?;
        if status != 0
            || ptr != bytes.as_mut_ptr()
            || len == 0
            || len > bytes.capacity()
            || len as u64 > MAX_JPEG_BYTES
        {
            return None;
        }
        // TurboJPEG succeeded and kept the caller-owned buffer.
        unsafe { bytes.set_len(len) };
        Some(bytes)
    }
}

impl Drop for TurboJpeg {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.handle) };
    }
}

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_REPLY_BYTES: u64 = 64 * 1024;
const MAX_JPEG_BYTES: u64 = 16 * 1024 * 1024;

pub(super) async fn window(socket: &Path) -> Result<Vec<u8>> {
    timeout(CAPTURE_TIMEOUT, capture(socket))
        .await
        .context("Timed out capturing the mpv window")?
}

async fn capture(socket: &Path) -> Result<Vec<u8>> {
    let mut ipc = BufReader::new(
        UnixStream::connect(socket)
            .await
            .context("Connect to mpv IPC")?,
    );
    // A forced window can be open during audio or idle playback without a video frame.
    let frame = command(&mut ipc, 1, json!(["get_property", "video-frame-info"])).await?;
    match status(&frame)? {
        "success" => {}
        "property unavailable" => bail!("mpv has no video frame to capture (audio-only or idle)"),
        error => bail!("Could not check for an mpv video frame: {error}"),
    }

    let parent = socket
        .parent()
        .context("mpv IPC socket has no parent directory")?;
    // Removing the whole directory also prevents a late mpv write from recreating
    // the file at this path after the timeout has cancelled the request.
    let scratch = tempfile::Builder::new()
        .prefix("capture-")
        .tempdir_in(parent)
        .context("Create a temporary directory for the mpv screenshot")?;
    let file = std::path::absolute(scratch.path().join("window.jpg"))?;
    let filename = file.to_str().context("mpv screenshot path is not UTF-8")?;
    let reply = command(
        &mut ipc,
        2,
        json!(["screenshot-to-file", filename, "window"]),
    )
    .await?;
    let error = status(&reply)?;
    ensure!(
        error == "success",
        "mpv could not capture the window: {error}"
    );
    drop(ipc);

    let bytes = read_jpeg(&file).await?;
    drop(scratch);
    spawn_blocking(move || validate_jpeg(bytes)).await?
}

async fn command(ipc: &mut BufReader<UnixStream>, id: u64, command: Value) -> Result<Value> {
    let mut line = serde_json::to_vec(&json!({"command": command, "request_id": id}))?;
    line.push(b'\n');
    ipc.get_mut()
        .write_all(&line)
        .await
        .context("Send mpv IPC command")?;
    loop {
        line.clear();
        let count = (&mut *ipc)
            .take(MAX_REPLY_BYTES)
            .read_until(b'\n', &mut line)
            .await
            .context("Read mpv IPC reply")?;
        ensure!(count != 0, "mpv closed IPC before replying");
        ensure!(
            line.ends_with(b"\n"),
            "Incomplete or oversized mpv IPC message"
        );
        let reply: Value = serde_json::from_slice(&line).context("Malformed mpv IPC message")?;
        if reply.get("event").is_none() && reply["request_id"].as_u64() == Some(id) {
            return Ok(reply);
        }
    }
}

fn status(reply: &Value) -> Result<&str> {
    reply["error"]
        .as_str()
        .context("mpv IPC reply has no status")
}

async fn read_jpeg(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .await
        .context("mpv did not produce a readable screenshot")?;
    let meta = file
        .metadata()
        .await
        .context("Inspect mpv screenshot file")?;
    ensure!(meta.is_file(), "mpv screenshot is not a regular file");
    ensure!(
        meta.len() <= MAX_JPEG_BYTES,
        "mpv screenshot exceeds the JPEG size limit"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    file.take(MAX_JPEG_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .context("Read mpv screenshot file")?;
    ensure!(
        bytes.len() as u64 <= MAX_JPEG_BYTES,
        "mpv screenshot exceeds the JPEG size limit"
    );
    Ok(bytes)
}

fn validate_jpeg(bytes: Vec<u8>) -> Result<Vec<u8>> {
    ensure!(
        bytes.starts_with(b"\xff\xd8") && bytes.ends_with(b"\xff\xd9"),
        "mpv did not produce a complete JPEG screenshot"
    );
    let mut reader = image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .context("mpv produced an invalid JPEG screenshot")?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::{fs, net::UnixListener};

    enum Capture<'a> {
        NoFrame,
        Screenshot(Option<&'a [u8]>),
    }

    async fn fake_window(capture: Capture<'_>) -> Result<Vec<u8>> {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ipc");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = async {
            let (client, _) = listener.accept().await.unwrap();
            let mut ipc = BufReader::new(client);
            let mut line = String::new();
            ipc.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                request["command"],
                json!(["get_property", "video-frame-info"])
            );
            let Capture::Screenshot(file) = capture else {
                ipc.get_mut()
                    .write_all(b"{\"request_id\":1,\"error\":\"property unavailable\"}\n")
                    .await
                    .unwrap();
                assert_eq!(ipc.read_line(&mut line).await.unwrap(), 0);
                return;
            };
            ipc.get_mut()
                .write_all(
                    b"{\"request_id\":1,\"error\":\"success\",\"data\":{\"interlaced\":false}}\n",
                )
                .await
                .unwrap();
            line.clear();
            ipc.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let args = &request["command"];
            assert_eq!(args[0], "screenshot-to-file");
            assert_eq!(args[2], "window");
            let shot = PathBuf::from(args[1].as_str().unwrap());
            assert_eq!(shot.parent().unwrap().parent().unwrap(), dir.path());
            assert_eq!(shot.extension().unwrap(), "jpg");
            if let Some(file) = file {
                fs::write(shot, file).await.unwrap();
            }
            // Neither unrelated replies nor lifecycle events belong to the capture.
            ipc.get_mut()
                .write_all(
                    concat!(
                        "{\"request_id\":1,\"error\":\"command failed\"}\n",
                        "{\"event\":\"video-reconfig\"}\n",
                        "{\"request_id\":2,\"error\":\"success\"}\n",
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        };
        let (result, ()) = timeout(CAPTURE_TIMEOUT, async {
            tokio::join!(window(&socket), server)
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        result
    }

    #[test]
    fn encodes_odd_sized_frame_at_native_resolution() {
        let frame = image::RgbImage::from_fn(19, 9, |x, _| {
            image::Rgb(if x < 8 { [208, 22, 44] } else { [22, 62, 201] })
        });
        let bytes = jpeg(&frame, false).unwrap();
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
            .unwrap()
            .into_rgb8();
        assert_eq!(decoded.dimensions(), frame.dimensions());
        for (x, y) in [(2, 5), (18, 8)] {
            let actual = decoded.get_pixel(x, y).0;
            let expected = frame.get_pixel(x, y).0;
            assert!(
                actual
                    .into_iter()
                    .zip(expected)
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 8)
            );
        }
    }

    #[tokio::test]
    async fn returns_original_jpeg_despite_interleaved_ipc_messages() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&[21, 64, 128], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert_eq!(
            fake_window(Capture::Screenshot(Some(&jpeg))).await.unwrap(),
            jpeg
        );
    }

    #[tokio::test]
    async fn rejects_missing_or_malformed_screenshot_after_success_reply() {
        let missing = fake_window(Capture::Screenshot(None)).await.unwrap_err();
        assert!(missing.to_string().contains("readable screenshot"));
        let malformed = fake_window(Capture::Screenshot(Some(b"\xff\xd8\xff\xd9")))
            .await
            .unwrap_err();
        assert!(malformed.to_string().contains("invalid JPEG"));
    }

    #[tokio::test]
    async fn does_not_request_a_placeholder_when_mpv_has_no_frame() {
        let error = fake_window(Capture::NoFrame).await.unwrap_err();
        assert!(error.to_string().contains("no video frame"));
    }
}

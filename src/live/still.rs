use std::{io, process::Stdio, time::Duration};

use bytes::Bytes;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const MAX_JPEG: usize = 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(12);
const IO_TIMEOUT_US: &str = "3000000";
const PROBE_BYTES: &str = "524288";
const ANALYZE_US: &str = "500000";
const PROBE_PACKETS: &str = "32";
const HTTP_FORMATS: &str = concat!(
    "hls,mpegts,mpeg,mpjpeg,mjpeg,mov,mp3,aac,ogg,flac,wav,flv,ac3,eac3,",
    "matroska,webm,webvtt",
);
// Preserve display aspect ratio in a square-pixel JPEG without upscaling.
// Round down to even dimensions for chroma subsampling.
const JPEG_FILTER: &str = concat!(
    "select=key,scale=w='trunc(min(min(960,iw),min(540,ih)*dar)/2)*2':",
    "h='trunc(ow/dar/2)*2':out_range=pc,setsar=1",
);

// Per playback, not per refresh. Never persist snapshot URIs or repeatedly
// probe a camera that refuses ONVIF, including anonymous RTSP cameras.
#[derive(Default)]
pub(crate) enum Source {
    #[default]
    Auto,
    Onvif(Box<super::onvif::Snapshot>),
    Ffmpeg,
}

impl Source {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Onvif(_) => "ONVIF",
            _ => "FFmpeg",
        }
    }

    pub(crate) async fn capture(&mut self, item: Value) -> Option<Bytes> {
        if matches!(self, Self::Auto) {
            let discover = async {
                let url = super::camera(item["stream_url"].as_str()?).await.ok()?;
                super::onvif::discover(&url).await
            };
            *self = match timeout(Duration::from_secs(4), discover).await {
                Ok(Some(snapshot)) => Self::Onvif(Box::new(snapshot)),
                _ => Self::Ffmpeg,
            };
        }
        if let Self::Onvif(snapshot) = self {
            if let Ok(Some(bytes)) = timeout(Duration::from_secs(4), snapshot.fetch()).await
                && jpeg_decoder(&bytes).is_some()
            {
                return Some(bytes);
            }
            *self = Self::Ffmpeg;
        }
        capture_keyframe(item).await
    }
}

// Decode camera JPEGs at reduced IDCT resolution instead of allocating a
// full 4K raster plus a resized copy. Keep the regular photo limits intact.
fn jpeg_decoder(bytes: &[u8]) -> Option<jpeg_decoder::Decoder<&[u8]>> {
    use jpeg_decoder::{CodingProcess, Decoder, PixelFormat};
    let mut decoder = Decoder::new(bytes);
    decoder.set_max_decoding_buffer_size(12 * 1024 * 1024);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    (info.width <= 4096
        && info.height <= 4096
        && u32::from(info.width) * u32::from(info.height) <= 4096 * 2304
        && info.coding_process == CodingProcess::DctSequential
        && matches!(info.pixel_format, PixelFormat::RGB24 | PixelFormat::L8))
    .then_some(decoder)
}

pub(crate) fn decode_jpeg(bytes: &[u8], bounds: (u32, u32)) -> Option<image::DynamicImage> {
    let mut decoder = jpeg_decoder(bytes)?;
    let (w, h) = decoder
        .scale(bounds.0.min(1920) as u16, bounds.1.min(1080) as u16)
        .ok()?;
    let pixels = decoder.decode().ok()?;
    match decoder.info()?.pixel_format {
        jpeg_decoder::PixelFormat::L8 => {
            Some(image::GrayImage::from_raw(w.into(), h.into(), pixels)?.into())
        }
        jpeg_decoder::PixelFormat::RGB24 => {
            Some(image::RgbImage::from_raw(w.into(), h.into(), pixels)?.into())
        }
        _ => None,
    }
}

async fn capture_keyframe(item: Value) -> Option<Bytes> {
    timeout(CAPTURE_TIMEOUT, async {
        let (source, _relay) = super::open(&item).await.ok()?;
        extract(&source).await
    })
    .await
    .ok()?
}

async fn extract(source: &str) -> Option<Bytes> {
    let mut command = Command::new("ffmpeg");
    // Do not inherit proxy variables (including for nested HLS requests) or
    // FFREPORT, which can record an RTSP URL even with stderr closed.
    command.env_clear();
    for name in ["PATH", "LD_LIBRARY_PATH"] {
        if let Some(path) = std::env::var_os(name) {
            command.env(name, path);
        }
    }
    command
        .env("MALLOC_ARENA_MAX", "1")
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-nostdin",
            "-loglevel",
            "quiet",
            "-max_alloc",
            "33554432",
            "-filter_threads",
            "1",
            "-threads",
            "1",
            "-max_pixels",
            "9437184", // 4096 × 2304, including room for decoder alignment.
            "-skip_frame",
            "nokey",
            "-probesize",
            PROBE_BYTES,
            "-formatprobesize",
            "65536",
            "-analyzeduration",
            ANALYZE_US,
            "-fpsprobesize",
            "2",
            "-max_probe_packets",
            PROBE_PACKETS,
            "-noautorotate",
            "-an",
            "-sn",
            "-dn",
        ]);
    let rtsp = source.starts_with("rtsp://");
    if rtsp {
        command.stdin(Stdio::piped()).args([
            "-protocol_whitelist",
            "pipe",
            "-format_whitelist",
            "concat",
            "-f",
            "concat",
            "-safe",
            "0",
            "-auto_convert",
            "0",
            "-i",
            "pipe:0",
        ]);
    } else {
        // open() has turned HTTP, HTTPS and HTSP into a restricted HTTP relay.
        command.stdin(Stdio::null()).args([
            "-protocol_whitelist",
            "http,https,tcp,tls,crypto",
            "-format_whitelist",
            HTTP_FORMATS,
            "-http_proxy",
            "",
            "-reconnect",
            "0",
            "-rw_timeout",
            IO_TIMEOUT_US,
            "-i",
            source,
        ]);
    }
    command.args([
        "-map",
        "0:V:0",
        "-vf",
        JPEG_FILTER,
        "-frames:v",
        "1",
        "-c:v",
        "mjpeg",
        "-threads:v",
        "1",
        "-pix_fmt",
        "yuv420p",
        "-color_range",
        "pc",
        "-q:v",
        "3",
        "-f",
        "image2pipe",
        "pipe:1",
    ]);
    // Cap writable mappings separately so builds with many shared libraries
    // can still start. Smaller worker stacks leave more room for decoding.
    unsafe {
        command.pre_exec(|| {
            for (resource, cap) in [
                (libc::RLIMIT_AS, 512 * 1024 * 1024),
                (libc::RLIMIT_DATA, 176 * 1024 * 1024),
                (libc::RLIMIT_STACK, 2 * 1024 * 1024),
                (libc::RLIMIT_CPU, 6),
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
    if rtsp {
        // FFmpeg 9 does not accept -/i. Feed it a single, privately generated
        // concat entry instead. The nested RTSP demuxer may only use TCP and
        // must not open a decoder during its separate stream-info probe.
        let mut stdin = child.stdin.take()?;
        let escaped = source.replace('\'', "'\\''");
        let script = format!(
            "ffconcat version 1.0\nfile '{escaped}'\n\
             option format_whitelist rtsp\noption protocol_whitelist tcp\n\
             option rtsp_transport tcp\noption allowed_media_types video\n\
             option reorder_queue_size 0\noption timeout {IO_TIMEOUT_US}\n\
             option probesize {PROBE_BYTES}\noption analyzeduration {ANALYZE_US}\n\
             option fpsprobesize 2\noption max_probe_packets {PROBE_PACKETS}\n\
             option codec_whitelist none\n"
        );
        stdin.write_all(script.as_bytes()).await.ok()?;
    }
    let mut jpeg = Vec::new();
    child
        .stdout
        .take()?
        .take(MAX_JPEG as u64)
        .read_to_end(&mut jpeg)
        .await
        .ok()?;
    if jpeg.len() == MAX_JPEG
        || !jpeg.starts_with(b"\xff\xd8")
        || !jpeg.ends_with(b"\xff\xd9")
        || !child.wait().await.ok()?.success()
    {
        return None;
    }
    Some(Bytes::from(jpeg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};

    #[test]
    fn camera_jpeg_scales_at_decode_and_rejects_excessive_dimensions() {
        let mut bytes = vec![];
        JpegEncoder::new(&mut bytes)
            .encode(&[170; 64 * 32], 64, 32, ExtendedColorType::L8)
            .unwrap();
        let gray = decode_jpeg(&bytes, (16, 8)).unwrap().into_luma8();
        assert_eq!(gray.dimensions(), (16, 8));
        assert!(gray.pixels().all(|p| p[0].abs_diff(170) < 3));
        // Change just the dimensions in SOF0. Reject before allocating pixels.
        let start = bytes.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        bytes[start + 5..start + 9].copy_from_slice(&[0x10, 0x00, 0x10, 0x00]);
        assert!(jpeg_decoder(&bytes).is_none());
    }
}

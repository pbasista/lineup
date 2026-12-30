use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;

// Decode camera JPEGs at reduced IDCT resolution instead of allocating a
// full 4K raster plus a resized copy. Keep the regular photo limits intact.
pub(super) fn jpeg_decoder(bytes: &[u8]) -> Option<jpeg_decoder::Decoder<&[u8]>> {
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

pub(super) fn resize_jpeg(bytes: &[u8], bounds: (u32, u32), limit: usize) -> Option<Bytes> {
    let mut frame = decode_jpeg(bytes, bounds)?;
    if frame.width() > bounds.0 || frame.height() > bounds.1 {
        frame = frame.thumbnail(bounds.0, bounds.1);
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 75)
        .encode_image(&frame)
        .ok()?;
    (jpeg.len() <= limit).then(|| Bytes::from(jpeg))
}

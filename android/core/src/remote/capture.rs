use std::io::Cursor;

use axum::{
    extract::{Query, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use image::{
    DynamicImage, ImageDecoder, ImageFormat,
    codecs::jpeg::{JpegDecoder, JpegEncoder},
    imageops::FilterType,
};
use serde::Deserialize;
use tokio::sync::{Mutex, Semaphore};

use crate::web::Web;

use super::backend;

// Java Preview never allocates a capture bigger than this, including when a
// tunneled decoder requires using artwork instead of the video frame.
const WIDTH: u16 = 480;
const HEIGHT: u16 = 270;

#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
enum Format {
    #[default]
    #[serde(rename = "jpg", alias = "jpeg")]
    Jpeg,
    #[serde(rename = "png")]
    Png,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    All,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(super) struct Grab {
    format: Format,
    #[serde(rename = "r")]
    width: u16,
    mode: Mode,
}

struct Variant {
    source: Bytes,
    grab: Grab,
    image: Bytes,
}

// Retain the single latest requested variant, not a cache indexed by client
// width or URL. Waiters reuse it when the screenshot cache returns that frame.
static VARIANT: Mutex<Option<Variant>> = Mutex::const_new(None);
static CONVERSION: Semaphore = Semaphore::const_new(1);

pub(super) async fn grab(
    State(web): State<Web>,
    Query(grab): Query<Grab>,
    method: Method,
) -> Response {
    screen(&web, method, grab).await
}

pub(super) async fn screen(web: &Web, method: Method, mut grab: Grab) -> Response {
    let _permit = match web.remote_permit() {
        Ok(permit) => permit,
        Err(status) => return status.into_response(),
    };
    if backend::snapshot(web)["device"]["display"] != true {
        return StatusCode::CONFLICT.into_response();
    }
    let headers = [
        (
            header::CONTENT_TYPE,
            match grab.format {
                Format::Jpeg => "image/jpeg",
                Format::Png => "image/png",
            },
        ),
        (header::CACHE_CONTROL, "no-store"),
    ];
    // HA checks whether /grab is available with HEAD. Do not start readback.
    if method == Method::HEAD {
        return headers.into_response();
    }
    let Some(source) = web.screenshot().await.filter(|image| !image.is_empty()) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if grab.width >= WIDTH {
        grab.width = 0;
    }
    if grab.format == Format::Jpeg && grab.width == 0 {
        return (headers, source).into_response();
    }
    let mut cached = VARIANT.lock().await;
    if let Some(variant) = cached.as_ref()
        && grab == variant.grab
        && source.as_ptr() == variant.source.as_ptr()
    {
        return (headers, variant.image.clone()).into_response();
    }
    let input = source.clone();
    let slot = CONVERSION
        .acquire()
        .await
        .expect("conversion semaphore stays open");
    let Ok(Some(image)) = tokio::task::spawn_blocking(move || {
        // The conversion keeps its slot even if the request disconnects.
        let _slot = slot;
        convert(input, grab)
    })
    .await
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    *cached = Some(Variant {
        source,
        grab,
        image: image.clone(),
    });
    (headers, image).into_response()
}

fn convert(jpeg: Bytes, grab: Grab) -> Option<Bytes> {
    let decoder = JpegDecoder::new(Cursor::new(&jpeg)).ok()?;
    let (width, height) = decoder.dimensions();
    if !(1..=WIDTH.into()).contains(&width) || !(1..=HEIGHT.into()).contains(&height) {
        return None;
    }
    let target = u32::from(grab.width);
    let resize = target != 0 && target < width;
    if !resize && grab.format == Format::Jpeg {
        drop(decoder);
        return Some(jpeg);
    }
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if resize {
        let scaled_height = ((height * target + width / 2) / width).max(1);
        image = image.resize_exact(target, scaled_height, FilterType::Triangle);
    }
    let mut out = Cursor::new(Vec::new());
    match grab.format {
        Format::Jpeg => JpegEncoder::new_with_quality(&mut out, 78)
            .encode_image(&image)
            .ok()?,
        Format::Png => image.write_to(&mut out, ImageFormat::Png).ok()?,
    }
    Some(Bytes::from(out.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grab_converts_formats_without_upsampling_the_capture() {
        let mut original = Vec::new();
        JpegEncoder::new(&mut original)
            .encode_image(&DynamicImage::new_rgb8(24, 16))
            .unwrap();
        let original = Bytes::from(original);
        let variant = |width| {
            let png = convert(
                original.clone(),
                Grab {
                    format: Format::Png,
                    width,
                    ..Grab::default()
                },
            )
            .unwrap();
            let image = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap();
            (image.width(), image.height())
        };
        assert_eq!(variant(9), (9, 6));
        assert_eq!(variant(42), (24, 16));

        let unchanged = convert(
            original.clone(),
            Grab {
                width: 42,
                ..Grab::default()
            },
        )
        .unwrap();
        assert_eq!(unchanged, original);
    }
}

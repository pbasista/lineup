//! Download selections contain library keys, never media URLs or local paths.
mod export;

use std::{
    cell::Cell,
    collections::HashSet,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{RawQuery, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::BytesMut;
use serde_json::{Value, json};
use tokio::{fs::File, io::AsyncReadExt, sync::Semaphore};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{library_model::LIMIT, web::Web};

static DOWNLOAD: Semaphore = Semaphore::const_new(1);
const CHUNK: usize = 64 * 1024;

pub(crate) fn routes() -> Router<Web> {
    Router::new().route("/api/download", get(get_download).post(post_download))
}

type Error = (StatusCode, &'static str);
type Result<T, E = Error> = std::result::Result<T, E>;
const INVALID: Error = (StatusCode::BAD_REQUEST, "Invalid download selection");
const NOT_CACHED: Error = (
    StatusCode::CONFLICT,
    "No complete cached media available for this selection",
);
const UNAVAILABLE: Error = (
    StatusCode::SERVICE_UNAVAILABLE,
    "Could not prepare cached media",
);
const NO_SPACE: Error = (
    StatusCode::INSUFFICIENT_STORAGE,
    "Not enough working space to export without evicting cached media",
);

#[derive(Default)]
struct Target {
    clip: Option<String>,
    playlist: Option<String>,
    keys: Option<HashSet<String>>,
    audio: bool,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn parse(input: &[u8], selected: bool) -> Result<Target> {
    let mut target = Target::default();
    let mut mode = false;
    for (field, value) in url::form_urlencoded::parse(input) {
        match field.as_ref() {
            "clip" if !selected && target.clip.is_none() && valid_key(&value) => {
                target.clip = Some(value.into_owned());
            }
            "playlist" if target.playlist.is_none() && (value.is_empty() || valid_key(&value)) => {
                target.playlist = Some(value.into_owned());
            }
            "mode" if !mode && matches!(value.as_ref(), "media" | "audio") => {
                mode = true;
                target.audio = value == "audio";
            }
            "keys" if selected && target.keys.is_none() => {
                let keys: Vec<String> = serde_json::from_str(&value)
                    .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid download clip keys"))?;
                if keys.is_empty() || keys.len() > LIMIT || !keys.iter().all(|key| valid_key(key)) {
                    return Err((StatusCode::BAD_REQUEST, "Invalid download clip keys"));
                }
                target.keys = Some(keys.into_iter().collect());
            }
            _ => return Err(INVALID),
        }
    }
    if selected {
        if target.keys.is_none() {
            return Err(INVALID);
        }
        target.playlist.get_or_insert_with(String::new);
    } else if target.clip.is_some() == target.playlist.is_some() {
        return Err((StatusCode::BAD_REQUEST, "Choose one clip or one playlist"));
    }
    Ok(target)
}

async fn get_download(State(web): State<Web>, RawQuery(query): RawQuery) -> Response {
    handle(
        &web,
        parse(query.as_deref().unwrap_or_default().as_bytes(), false),
    )
    .await
}

async fn post_download(State(web): State<Web>, request: Request) -> Response {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next());
    if content_type != Some("application/x-www-form-urlencoded") {
        return error((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected a URL-encoded download selection",
        ));
    }
    let body = match tokio::time::timeout(
        Duration::from_secs(2),
        to_bytes(request.into_body(), 512 * 1024),
    )
    .await
    {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return error(INVALID),
        Err(_) => return error((StatusCode::BAD_REQUEST, "Download selection timed out")),
    };
    handle(&web, parse(&body, true)).await
}

fn error((status, message): Error) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

async fn handle(web: &Web, target: Result<Target>) -> Response {
    match download(web, target).await {
        Ok(response) => response,
        Err(failure) => error(failure),
    }
}

struct Clip {
    position: usize,
    id: String,
    title: String,
}

fn select(
    active_playlist: &str,
    downloads: &Value,
    playlists: &Value,
    mut target: Target,
) -> Result<(Option<String>, Vec<Clip>)> {
    let mut lists = playlists.as_array().into_iter().flatten();
    let clip = |position, item: &Value| {
        let id = item["id"].as_str()?;
        let youtube = item["provider"].is_null() || item["provider"] == "youtube";
        (youtube
            && item["local"] != true
            && item["youtube_live"] != true
            && id.len() == 11
            && valid_key(id)
            && downloads[id].is_object())
        .then(|| Clip {
            position,
            id: id.to_owned(),
            title: safe_name(item["title"].as_str().unwrap_or_default()),
        })
    };
    if let Some(key) = target.clip {
        let item = lists
            .flat_map(|list| list["items"].as_array().into_iter().flatten())
            .find(|item| item["key"] == key)
            .ok_or((StatusCode::NOT_FOUND, "Clip not found"))?;
        return Ok((None, vec![clip(1, item).ok_or(NOT_CACHED)?]));
    }
    let playlist = target
        .playlist
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(active_playlist);
    let list = lists
        .find(|list| list["key"] == playlist)
        .ok_or((StatusCode::NOT_FOUND, "Playlist not found"))?;
    let clips = list["items"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, item)| {
            if target
                .keys
                .as_mut()
                .is_some_and(|keys| !keys.remove(item["key"].as_str().unwrap_or_default()))
            {
                return None;
            }
            clip(i + 1, item)
        })
        .collect();
    if target.keys.is_some_and(|keys| !keys.is_empty()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Selected clip is not in this playlist",
        ));
    }
    Ok((
        Some(safe_name(list["name"].as_str().unwrap_or_default())),
        clips,
    ))
}

fn safe_name(title: &str) -> String {
    let mut name = String::new();
    for c in title.trim().chars() {
        if name.len() + c.len_utf8() > 160 {
            break;
        }
        name.push(
            if c.is_control()
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                '_'
            } else {
                c
            },
        );
    }
    let name = name.trim_matches(['.', ' ']);
    if name.is_empty() {
        "LineUp".to_owned()
    } else {
        name.to_owned()
    }
}

struct Media {
    file: File,
    length: u64,
    extension: &'static str,
    mime: &'static str,
}

async fn open(web: &Web, clip: &Clip, audio: bool) -> Result<Media> {
    let mode = if audio { "audio" } else { "media" };
    let result = web
        .request(json!({"op":"cache_export", "id":clip.id, "mode":mode}))
        .await
        .map_err(|_| UNAVAILABLE)?;
    let path = result["path"]
        .as_str()
        .ok_or_else(|| match result["status"].as_u64() {
            Some(409) => NOT_CACHED,
            Some(507) => NO_SPACE,
            _ => UNAVAILABLE,
        })?;
    let path = Path::new(path);
    if !path.is_absolute()
        || path
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            != Some(export::DIRECTORY)
        || !path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(export::temp_name)
    {
        return Err(UNAVAILABLE);
    }
    let file = File::open(path).await;
    // Android creates a private temporary file before answering. On Unix an open
    // handle remains valid after unlink and cannot outlive this HTTP body.
    let _ = tokio::fs::remove_file(path).await;
    let file = file.map_err(|_| UNAVAILABLE)?;
    let meta = file.metadata().await.map_err(|_| UNAVAILABLE)?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(UNAVAILABLE);
    }
    let (extension, mime) = match (result["extension"].as_str(), result["mime"].as_str()) {
        (Some("mp4"), Some("video/mp4")) => ("mp4", "video/mp4"),
        (Some("m4a"), Some("audio/mp4")) => ("m4a", "audio/mp4"),
        (Some("webm"), Some("video/webm")) => ("webm", "video/webm"),
        (Some("webm"), Some("audio/webm")) => ("webm", "audio/webm"),
        (Some("mkv"), Some("video/x-matroska")) => ("mkv", "video/x-matroska"),
        _ => return Err(UNAVAILABLE),
    };
    Ok(Media {
        file,
        length: meta.len(),
        extension,
        mime,
    })
}

async fn next(
    web: &Web,
    clips: &mut impl Iterator<Item = Clip>,
    audio: bool,
) -> Result<Option<(Clip, Media)>> {
    for clip in clips {
        match open(web, &clip, audio).await {
            Ok(media) => return Ok(Some((clip, media))),
            Err(NOT_CACHED) => continue, // Evicted since the snapshot.
            Err(failure) => return Err(failure),
        }
    }
    Ok(None)
}

async fn download(web: &Web, target: Result<Target>) -> Result<Response> {
    let target = target?;
    let audio = target.audio;
    let slot = DOWNLOAD.try_acquire().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests; try again shortly",
        )
    })?;
    let (name, clips) = {
        let snapshot = web.remote_snapshot();
        select(
            snapshot.active_playlist(),
            snapshot.cache_downloads(),
            snapshot.playlists(),
            target,
        )?
    };
    let mut clips = clips.into_iter();
    let (first, file) = next(web, &mut clips, audio).await?.ok_or(NOT_CACHED)?;
    let (title, extension, mime, length, body) = if let Some(title) = name {
        let web = web.clone();
        let body = body(async_stream::try_stream! {
            let _slot = slot;
            let mut zip = ZipWriter::new_stream(Framing::default());
            let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            let mut playlist = String::from("#EXTM3U\n");
            let (mut clip, mut media) = (first, file);
            loop {
                let filename = format!("{:04} - {}.{}", clip.position, clip.title, media.extension);
                playlist.push_str(&filename);
                playlist.push('\n');
                zip.get_ref().unwrap().get_ref().0.set(Some(Vec::new()));
                zip.start_file(filename, options.large_file(media.length >= u32::MAX as u64)).map_err(io::Error::other)?;
                yield Bytes::from(zip.get_ref().unwrap().get_ref().0.take().unwrap());
                while let Some(data) = chunk(&mut media).await? {
                    zip.write_all(&data)?;
                    yield data;
                }
                drop(media);
                let next = next(&web, &mut clips, audio).await.map_err(|(_, message)| io::Error::other(message))?;
                let Some(entry) = next else { break; };
                (clip, media) = entry;
            }
            zip.get_ref().unwrap().get_ref().0.set(Some(Vec::new()));
            zip.start_file("LineUp.m3u8", options).map_err(io::Error::other)?;
            zip.write_all(playlist.as_bytes())?;
            let framing = zip.finish().map_err(io::Error::other)?.into_inner();
            yield Bytes::from(framing.0.into_inner().unwrap());
        });
        (title, "zip", "application/zip", None, body)
    } else {
        let (extension, mime, length) = (file.extension, file.mime, file.length);
        let body = body(async_stream::try_stream! {
            let _slot = slot;
            let mut file = file;
            while let Some(data) = chunk(&mut file).await? { yield data; }
        });
        (first.title, extension, mime, Some(length), body)
    };
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(
            header::CONTENT_DISPOSITION,
            disposition(title, audio, extension),
        );
    if let Some(length) = length {
        response = response.header(header::CONTENT_LENGTH, length);
    }
    response.body(body).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid download response",
        )
    })
}

fn body(stream: impl futures_util::Stream<Item = io::Result<Bytes>> + Send + 'static) -> Body {
    Body::from_stream(stream)
}

fn disposition(mut title: String, audio: bool, extension: &str) -> String {
    if audio {
        title.push_str(" - Audio");
    }
    let encoded = url::form_urlencoded::byte_serialize(title.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    format!("attachment; filename=\"LineUp.{extension}\"; filename*=UTF-8''{encoded}.{extension}")
}

async fn chunk(media: &mut Media) -> io::Result<Option<Bytes>> {
    if media.length == 0 {
        return Ok(None);
    }
    let mut bytes = BytesMut::with_capacity(media.length.min(CHUNK as u64) as usize);
    let len = media.file.read_buf(&mut bytes).await?;
    if len == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    media.length -= len as u64;
    Ok(Some(bytes.freeze()))
}

// Forward already compressed media to HTTP; buffer only ZIP framing and the manifest.
#[derive(Default)]
struct Framing(Cell<Option<Vec<u8>>>);

impl Write for Framing {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if let Some(buffer) = self.0.get_mut() {
            buffer.extend_from_slice(data);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_download_rejects_foreign_keys_and_keeps_playlist_ordinals() {
        let downloads = json!({"abcdefghijk":{"kind":"audio"}});
        let lists = json!([
            {"key":"main","name":"Travel","items":[
                {"key":"missing","id":"uncached123"},
                {"key":"saved","id":"abcdefghijk"},
                {"key":"immich","id":"abcdefghijk","provider":"immich"},
                {"key":"broadcast","id":"abcdefghijk","youtube_live":true}
            ]},
            {"key":"other","name":"Other","items":[{"key":"foreign","id":"abcdefghijk"}]}
        ]);
        let post = |keys| parse(keys, true).unwrap();
        let selection = post(b"keys=%5B%22immich%22%2C%22saved%22%2C%22missing%22%5D");
        let (name, clips) = select("main", &downloads, &lists, selection).unwrap();
        assert_eq!(name.as_deref(), Some("Travel"));
        assert_eq!(
            clips.iter().map(|clip| clip.position).collect::<Vec<_>>(),
            [2]
        );

        let selection = post(b"keys=%5B%22saved%22%2C%22foreign%22%5D");
        assert!(matches!(
            select("main", &downloads, &lists, selection),
            Err((StatusCode::BAD_REQUEST, _))
        ));
        let broadcast = parse(b"clip=broadcast", false).unwrap();
        assert!(select("main", &downloads, &lists, broadcast).is_err());
        let single = parse(b"clip=saved&mode=audio", false).unwrap();
        let (name, clips) = select("other", &downloads, &lists, single).unwrap();
        assert_eq!(name, None);
        assert_eq!(clips[0].id, "abcdefghijk");
    }

    #[test]
    fn download_cannot_supply_a_url_path_or_ambiguous_clip_key() {
        for request in [
            &b"clip=one&clip=two"[..],
            b"clip=one&path=%2Fetc%2Fpasswd",
            b"clip=https%3A%2F%2Fexample.com",
            b"clip=%2E%2E%2Fprivate",
            b"clip=one&mode=audio&mode=media",
        ] {
            assert!(parse(request, false).is_err());
        }
    }
}

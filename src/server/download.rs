//! Browser downloads only accept library keys. The cache supplies leases on
//! complete representations; neither a URL nor a filesystem path is an input.
use super::{ApiError, HttpResult, WebState, catalog::playlists, check_key, check_keys, playable};
use crate::{
    cache::{Cache, Download, DownloadMode},
    library::text,
    snapshot::Snapshot,
};
use axum::{
    body::{Body, Bytes},
    extract::{Form, FromRequest, Query, Request, State, rejection::QueryRejection},
    http::{StatusCode, header},
    response::Response,
};
use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use std::{
    cell::Cell,
    collections::HashSet,
    io::{self, Write},
    time::{Duration, Instant},
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    clip: Option<String>,
    playlist: Option<String>,
    #[serde(default)]
    mode: DownloadMode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedTarget {
    #[serde(default)]
    playlist: String,
    keys: String,
    #[serde(default)]
    mode: DownloadMode,
}

enum Scope {
    Clip(String),
    Playlist(String, Option<HashSet<String>>),
}

struct Clip {
    position: usize,
    id: String,
    title: String,
}

struct Selection {
    playlist: Option<String>,
    clips: Vec<Clip>,
}

fn select(snapshot: &Snapshot, scope: Scope) -> HttpResult<Selection> {
    let clip = |position, item: &Value| {
        let id = text(item, "id");
        (crate::library::youtube(item)
            && item["youtube_live"] != true
            && snapshot["cache_downloads"][id].is_object())
        .then(|| Clip {
            position,
            id: id.to_owned(),
            title: safe_name(text(item, "title"), "LineUp"),
        })
    };
    match scope {
        Scope::Clip(key) => {
            check_key(&key)?;
            let item = playlists(snapshot)
                .flat_map(|list| list.items)
                .find(|item| item["key"] == key)
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Clip not found"))?;
            Ok(Selection {
                playlist: None,
                clips: vec![clip(1, item).ok_or_else(not_cached)?],
            })
        }
        Scope::Playlist(key, mut keys) => {
            if !key.is_empty() {
                check_key(&key)?;
            }
            let key = if key.is_empty() {
                snapshot.active_playlist()
            } else {
                &key
            };
            let list = playlists(snapshot)
                .find(|list| list.key == key)
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Playlist not found"))?;
            let clips = list
                .items
                .iter()
                .enumerate()
                .filter_map(|(i, item)| {
                    // Validate membership before filtering uncached entries.
                    if keys
                        .as_mut()
                        .is_some_and(|keys| !keys.remove(text(item, "key")))
                    {
                        return None;
                    }
                    clip(i + 1, item)
                })
                .collect();
            if keys.is_some_and(|keys| !keys.is_empty()) {
                return Err(ApiError::bad("Selected clip is not in this playlist"));
            }
            Ok(Selection {
                playlist: Some(safe_name(list.name, "LineUp")),
                clips,
            })
        }
    }
}

fn not_cached() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "No complete cached media available for this selection",
    )
}

fn safe_name(title: &str, fallback: &str) -> String {
    // Leave room for an ordinal, extension and the filesystem's encoding.
    let mut name = String::new();
    for c in title.trim().chars() {
        if name.len() + c.len_utf8() > 160 {
            break;
        }
        if c.is_control()
            || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            name.push('_');
        } else {
            name.push(c);
        }
    }
    let name = name.trim_matches(['.', ' ']);
    if name.is_empty() {
        fallback.to_owned()
    } else {
        name.to_owned()
    }
}

fn disposition(name: &str, extension: &str) -> String {
    let escaped = url::form_urlencoded::byte_serialize(name.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    format!("attachment; filename=\"LineUp.{extension}\"; filename*=UTF-8''{escaped}.{extension}")
}

pub(super) async fn serve(
    State(web): State<WebState>,
    query: Result<Query<Target>, QueryRejection>,
) -> HttpResult<Response> {
    let Query(target) = query.map_err(|_| ApiError::bad("Invalid download selection"))?;
    let scope = match (target.clip, target.playlist) {
        (Some(key), None) => Scope::Clip(key),
        (None, Some(key)) => Scope::Playlist(key, None),
        _ => return Err(ApiError::bad("Choose one clip or one playlist")),
    };
    stream(&web, scope, target.mode).await
}

pub(super) async fn serve_selected(
    State(web): State<WebState>,
    req: Request,
) -> HttpResult<Response> {
    let Form(target) = {
        let _permit = web.requests.try_acquire().map_err(|_| ApiError::busy())?;
        tokio::time::timeout(
            Duration::from_secs(2),
            Form::<SelectedTarget>::from_request(req, &web),
        )
        .await
        .map_err(|_| ApiError::bad("Download selection timed out"))?
        .map_err(|err| ApiError::new(err.status(), "Expected a URL-encoded download selection"))?
    };
    let keys: Vec<String> = serde_json::from_str(&target.keys)
        .map_err(|_| ApiError::bad("Invalid download clip keys"))?;
    check_keys(&keys)?;
    let scope = Scope::Playlist(target.playlist, Some(keys.into_iter().collect()));
    stream(&web, scope, target.mode).await
}

async fn stream(web: &WebState, scope: Scope, mode: DownloadMode) -> HttpResult<Response> {
    let slot = web
        .downloads
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy())?;
    web.budget.lock().unwrap().take(Instant::now())?;
    let cache = web.download_cache.get().ok_or_else(ApiError::unavailable)?;
    let Selection { playlist, clips } = select(&web.snapshot(), scope)?;
    if clips.is_empty() {
        return Err(not_cached());
    }
    // A replay may have expired or been evicted since the last snapshot.
    let available = cache
        .downloads(clips.iter().map(|c| c.id.clone()).collect(), mode)
        .await
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Media cache unavailable"))?;
    let mut files = clips.into_iter().filter_map(move |clip| {
        available
            .get(&clip.id)
            .cloned()
            .map(|download| (clip, download))
    });
    let (first, media) = files.next().ok_or_else(not_cached)?;
    let playable = playable::open(media, cache).await.map_err(|e| {
        eprintln!("LineUp: cannot prepare cached download: {e:#}");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not prepare cached media. Check free disk space and the FFmpeg installation.",
        )
    })?;
    let mut response = Response::builder();
    let (mime, name, extension, mut stream) = if let Some(name) = playlist {
        (
            "application/zip",
            name,
            "zip",
            archive(first, playable, files, cache.clone()).boxed(),
        )
    } else {
        response = response.header(header::CONTENT_LENGTH, playable.length);
        (
            playable.mime,
            first.title,
            playable.extension,
            playable.stream,
        )
    };
    let filename = match mode {
        DownloadMode::Media => disposition(&name, extension),
        DownloadMode::Audio => disposition(&format!("{name} - Audio"), extension),
    };
    // Keep the slot until the browser finishes or cancels.
    let body = Body::from_stream(async_stream::stream! {
        let _slot = slot;
        while let Some(chunk) = stream.next().await { yield chunk; }
    });
    response
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_DISPOSITION, filename)
        .body(body)
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid download response",
            )
        })
}

// Stored ZIP entries are already compressed media. Let zip calculate CRCs,
// offsets and ZIP64 descriptors but forward the original Bytes to HTTP, not a
// second copy. Buffer only the framing between files and the central directory.
#[derive(Default)]
struct Framing(Cell<Option<Vec<u8>>>);

impl Write for Framing {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(headers) = self.0.get_mut() {
            headers.extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn archive(
    first: Clip,
    playable: playable::Playable,
    mut files: impl Iterator<Item = (Clip, Download)> + Send,
    cache: Cache,
) -> impl Stream<Item = io::Result<Bytes>> + Send {
    async_stream::try_stream! {
        let mut zip = ZipWriter::new_stream(Framing::default());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        let mut playlist = String::from("#EXTM3U\n");
        let (mut clip, mut file) = (first, playable);
        loop {
            let name = format!("{:04} - {}.{}", clip.position, clip.title, file.extension);
            playlist.push_str(&name);
            playlist.push('\n');
            zip.get_ref().unwrap().get_ref().0.set(Some(Vec::new()));
            let large = file.length >= u32::MAX as u64;
            zip.start_file(name, options.large_file(large)).map_err(io::Error::other)?;
            let framing = zip.get_ref().unwrap().get_ref().0.take().unwrap();
            yield Bytes::from(framing);
            while let Some(chunk) = file.stream.next().await {
                let chunk = chunk?;
                zip.write_all(&chunk)?;
                yield chunk;
            }
            let Some((next, download)) = files.next() else { break; };
            clip = next;
            // Release this entry's temporary file before preparing the next.
            drop(file);
            file = playable::open(download, &cache).await.map_err(io::Error::other)?;
        }
        zip.get_ref().unwrap().get_ref().0.set(Some(Vec::new()));
        zip.start_file("LineUp.m3u8", options).map_err(io::Error::other)?;
        zip.write_all(playlist.as_bytes())?;
        let trailer = zip.finish().map_err(io::Error::other)?.into_inner();
        yield Bytes::from(trailer.0.into_inner().unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{DownloadTrack, Kind};
    use serde_json::json;
    use std::{io::Read, path::Path};

    fn library() -> Snapshot {
        Snapshot::from_json(json!({
            "active_playlist":"current",
            "queue":[
                {"key":"sample","local":true,"id":"abcdefghijk"},
                {"key":"broadcast","youtube_live":true,"id":"abcdefghijk"},
                {"key":"current-clip","id":"abcdefghijk","title":"Currently queued"}
            ],
            "playlists":[
                {"key":"current","name":"Queue","items":[]},
                {"key":"mix","name":"Mix","items":[
                    {"key":"first","id":"abcdefghijk","title":"A"},
                    {"key":"missing","id":"abcdefghijl","title":"B"},
                    {"key":"repeat","id":"abcdefghijk","title":"A"},
                    {"key":"omitted","id":"abcdefghijk","title":"A"}
                ]},
                {"key":"another","name":"Another","items":[
                    {"key":"foreign","id":"abcdefghijk","title":"A"}
                ]}
            ],
            "cache_downloads":{"abcdefghijk":{"kind":"audio"}}
        }))
    }

    #[test]
    fn only_listed_cached_entries_are_eligible_and_playlist_order_survives_gaps() {
        let data = library();
        let single = |key: &str| select(&data, Scope::Clip(key.into()));
        assert!(single("sample").is_err());
        assert!(single("broadcast").is_err());
        assert!(single("missing").is_err());
        assert!(single("abcdefghijk").is_err());
        assert_eq!(single("repeat").ok().unwrap().clips[0].title, "A");
        assert_eq!(
            single("current-clip").ok().unwrap().clips[0].title,
            "Currently queued"
        );
        let list = select(&data, Scope::Playlist("mix".into(), None))
            .ok()
            .unwrap();
        assert_eq!(
            list.clips.iter().map(|c| c.position).collect::<Vec<_>>(),
            [1, 3, 4]
        );
    }

    #[test]
    fn active_playlist_download_uses_live_items_and_stored_name() {
        let data = library();
        for key in ["", "current"] {
            let list = select(&data, Scope::Playlist(key.into(), None))
                .ok()
                .unwrap();
            assert_eq!(list.playlist.as_deref(), Some("Queue"));
            assert_eq!(
                list.clips
                    .iter()
                    .map(|clip| clip.title.as_str())
                    .collect::<Vec<_>>(),
                ["Currently queued"]
            );
        }
    }

    #[test]
    fn download_selection_matches_exact_clip_keys_and_preserves_playlist_order() {
        let data = library();
        let keys = ["repeat", "missing", "first"].map(String::from);
        let scope = Scope::Playlist("mix".into(), Some(keys.into_iter().collect()));
        let list = select(&data, scope).ok().unwrap();
        assert_eq!(
            list.clips.iter().map(|c| c.position).collect::<Vec<_>>(),
            [1, 3]
        );
    }

    #[tokio::test]
    async fn download_selection_post_requires_same_origin_and_rejects_invalid_keys() {
        use super::super::{Activity, AllowedHosts, KodiListeners, router};
        use std::sync::{Arc, OnceLock};
        use tokio::{
            net::TcpListener,
            sync::{mpsc, watch},
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let (_, snapshots) = watch::channel(Arc::new(library()));
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        let (app, _) = router(
            hosts,
            mpsc::channel(1).0,
            snapshots,
            mpsc::channel(1).0,
            Activity::default(),
            Arc::new(OnceLock::from(cache)),
            crate::immich::Photos::default(),
            KodiListeners::default(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let url = format!("{origin}/api/download");
        let post = |keys: &str| {
            client
                .post(&url)
                .form(&[("playlist", "mix"), ("keys", keys), ("mode", "audio")])
        };
        let status = |request: reqwest::RequestBuilder| async move {
            request.send().await.unwrap().status()
        };
        let request = || post(r#"["missing"]"#);
        assert_eq!(status(request()).await, StatusCode::FORBIDDEN);
        for invalid in ["null", "http://example.test"] {
            assert_eq!(
                status(request().header(header::ORIGIN, invalid)).await,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            status(
                request()
                    .header(header::ORIGIN, &origin)
                    .header(header::REFERER, format!("{origin}/")),
            )
            .await,
            StatusCode::CONFLICT
        );
        for keys in [
            "[]",
            "null",
            "[1]",
            r#"["first","#,
            r#"["../file"]"#,
            r#"["first","foreign"]"#,
            r#"["abcdefghijk"]"#,
        ] {
            assert_eq!(
                status(post(keys).header(header::ORIGIN, &origin)).await,
                StatusCode::BAD_REQUEST,
                "{keys}"
            );
        }
        let oversized = serde_json::to_string(&vec!["first"; crate::library::LIMIT + 1]).unwrap();
        assert_eq!(
            status(post(&oversized).header(header::ORIGIN, &origin)).await,
            StatusCode::BAD_REQUEST
        );
        assert!(
            status(
                client
                    .post(format!("{url}?playlist=mix"))
                    .header(header::ORIGIN, &origin)
                    .form(&[("playlist", "mix")]),
            )
            .await
            .is_client_error()
        );
        server.abort();
    }

    #[test]
    fn download_query_accepts_only_keys_and_the_optional_mode() {
        let query = |path: &str| Query::<Target>::try_from_uri(&path.parse().unwrap());
        assert!(matches!(
            query("/?clip=abc").unwrap().0.mode,
            DownloadMode::Media
        ));
        assert!(matches!(
            query("/?playlist=mix&mode=audio").unwrap().0.mode,
            DownloadMode::Audio
        ));
        assert!(query("/?clip=abc&mode=mkv").is_err());
        assert!(query("/?clip=abc&mode=audio&path=private").is_err());
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg and ffprobe 6.1+ and space for a cache export"]
    async fn audio_archive_preserves_direct_bytes_and_contains_seekable_extracted_audio() {
        async fn collect(stream: impl Stream<Item = io::Result<Bytes>>) -> Vec<u8> {
            futures_util::pin_mut!(stream);
            let mut output = Vec::new();
            while let Some(chunk) = stream.next().await {
                output.extend_from_slice(&chunk.unwrap());
            }
            output
        }

        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        cache.configure(0, 1).await;
        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/h264-360p30.mp4");
        let combined = Download::ExtractAudio {
            track: DownloadTrack::fixture(sample, Kind::Combined, "mp4", "avc1"),
            codec: Some("mp4a.40.2".into()),
        };
        let single = playable::open(combined.clone(), &cache).await.unwrap();
        assert_eq!((single.extension, single.mime), ("m4a", "audio/mp4"));
        let length = single.length;
        let audio = collect(single.stream).await;
        assert_eq!(audio.len() as u64, length);
        let path = dir.path().join("audio.m4a");
        std::fs::write(&path, &audio).unwrap();
        let separate = Download::Direct(DownloadTrack::fixture(path, Kind::Audio, "m4a", "mp4a"));
        let clip = |position, title: &str| Clip {
            position,
            title: title.into(),
            id: String::new(),
        };
        let first = playable::open(separate, &cache).await.unwrap();
        let zip = collect(archive(
            clip(1, "Separate"),
            first,
            std::iter::once((clip(3, "Combined"), combined)),
            cache.clone(),
        ))
        .await;
        let mut zip = zip::ZipArchive::new(io::Cursor::new(zip)).unwrap();
        assert_eq!(zip.file_names().count(), 3);
        let mut contents = Vec::new();
        zip.by_name("0001 - Separate.m4a")
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents, audio);
        contents.clear();
        zip.by_name("0003 - Combined.m4a")
            .unwrap()
            .read_to_end(&mut contents)
            .unwrap();
        assert_eq!(contents.len() as u64, length);
        let extracted = dir.path().join("combined.m4a");
        std::fs::write(&extracted, &contents).unwrap();
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-read_intervals",
                "4%+#1",
                "-show_entries",
                "stream=codec_name,codec_type:format=duration:packet=pts_time",
                "-of",
                "json",
            ])
            .arg(extracted)
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
        assert_eq!(
            probe["streams"],
            json!([{"codec_name":"aac","codec_type":"audio"}])
        );
        let duration = probe["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        assert!((5.9..6.1).contains(&duration), "Duration: {duration}");
        let pts = probe["packets"][0]["pts_time"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        assert!((3.9..4.1).contains(&pts), "Packet after seek: {pts}");
        let mut m3u = String::new();
        zip.by_name("LineUp.m3u8")
            .unwrap()
            .read_to_string(&mut m3u)
            .unwrap();
        assert_eq!(m3u, "#EXTM3U\n0001 - Separate.m4a\n0003 - Combined.m4a\n");
        cache.shutdown().await.unwrap();
    }

    #[test]
    fn attachment_names_cannot_escape_the_archive_or_inject_headers() {
        let name = safe_name("../A\\B: \"Čaj\"\r\nReport", "LineUp");
        assert!(!name.contains(['/', '\\', ':', '"', '\r', '\n']));
        let header = disposition(&name, "zip");
        assert!(header.is_ascii() && header.contains("%C4%8Caj"));
        assert!(!header.contains(['\r', '\n']));
        assert_eq!(safe_name("..", "LineUp"), "LineUp");
        assert!(safe_name(&"界".repeat(80), "LineUp").len() <= 160);
    }
}

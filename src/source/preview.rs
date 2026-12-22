use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use reqwest::{Client, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::Value;

use super::{clean_playlist_title, clean_text, network, playlist_id, video_id};

const MAX_OEMBED: usize = 16 * 1024;
const MAX_PLAYLIST_PAGE: usize = 2 * 1024 * 1024;
const HOST: &str = "www.youtube.com";
static CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(network::PublicDns(HOST)))
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(2))
        .user_agent(concat!("LineUp/", env!("CARGO_PKG_VERSION")))
        .build()
});

pub(crate) struct PreviewMetadata {
    pub(crate) title: String,
    pub(crate) channel: String,
    pub(crate) thumbnail: Option<String>,
}

#[derive(Deserialize)]
struct OEmbed {
    title: String,
    author_name: String,
    thumbnail_url: Option<String>,
}

fn decode(id: &str, body: &[u8]) -> Option<PreviewMetadata> {
    let data: OEmbed = serde_json::from_slice(body).ok()?;
    let title = clean_text(&data.title, 384);
    let channel = clean_text(&data.author_name, 192);
    if title.is_empty() || channel.is_empty() {
        return None;
    }
    let thumbnail = data
        .thumbnail_url
        .filter(|url| network::image_url(url, id, false));
    Some(PreviewMetadata {
        title,
        channel,
        thumbnail,
    })
}

async fn bounded_body(request: RequestBuilder, limit: usize) -> Option<Vec<u8>> {
    let mut response = request.send().await.ok()?;
    if response.status() != StatusCode::OK
        || response
            .content_length()
            .is_some_and(|len| len > limit as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

async fn oembed(url: &str) -> Option<Vec<u8>> {
    let request = CLIENT
        .as_ref()
        .ok()?
        .get("https://www.youtube.com/oembed")
        .query(&[("url", url), ("format", "json")]);
    bounded_body(request, MAX_OEMBED).await
}

pub(crate) async fn preview_metadata(id: &str) -> Option<PreviewMetadata> {
    if !video_id(id) {
        return None;
    }
    let watch = format!("https://{HOST}/watch?v={id}");
    decode(id, &oembed(&watch).await?)
}

#[derive(Default)]
pub(crate) struct PlaylistMetadata {
    pub(crate) title: Option<String>,
    pub(crate) author: Option<String>,
    pub(crate) count: Option<u32>,
}

fn decode_playlist_oembed(body: &[u8]) -> Option<PlaylistMetadata> {
    let data: Value = serde_json::from_slice(body).ok()?;
    let title = data["title"].as_str().and_then(clean_playlist_title);
    let author = data["author_name"]
        .as_str()
        .map(|name| clean_text(name, 192))
        .filter(|name| !name.is_empty());
    Some(PlaylistMetadata {
        title,
        author,
        count: None,
    })
}

fn decode_count_label(stats: &Value) -> Option<u32> {
    let (number, unit) = if let Some(label) = stats["simpleText"].as_str() {
        label.split_once(' ')?
    } else {
        let [number, unit] = stats["runs"].as_array()?.as_slice() else {
            return None;
        };
        (
            number["text"].as_str()?,
            unit["text"].as_str()?.strip_prefix(' ')?,
        )
    };

    let decimal = |text: &str| {
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse::<u32>().ok()
    };
    let mut groups = number.split(',');
    let first = groups.next()?;
    let mut count = decimal(first)?;
    for (i, group) in groups.enumerate() {
        if group.len() != 3 || (i == 0 && first.len() > 3) {
            return None;
        }
        count = count.checked_mul(1000)?.checked_add(decimal(group)?)?;
    }
    (unit == if count == 1 { "video" } else { "videos" }).then_some(count)
}

fn decode_playlist_count(body: &[u8]) -> Option<u32> {
    #[derive(Deserialize)]
    struct InitialData {
        sidebar: Value,
        #[serde(default)]
        alerts: Value,
    }

    let (_, json) = std::str::from_utf8(body)
        .ok()?
        .split_once(">var ytInitialData = ")?;
    let data = serde_json::Deserializer::from_str(json)
        .into_iter::<InitialData>()
        .next()?
        .ok()?;
    // The total can include entries hidden from viewers when YouTube warns
    // that videos are unavailable. Do not promise that number of clips.
    if !data.alerts.is_null()
        && data
            .alerts
            .as_array()
            .is_none_or(|alerts| !alerts.is_empty())
    {
        return None;
    }
    // Read the playlist's own advertised total, not the number of entries
    // delivered on the page (which may be only the first batch).
    decode_count_label(
        data.sidebar.pointer(
            "/playlistSidebarRenderer/items/0/playlistSidebarPrimaryInfoRenderer/stats/0",
        )?,
    )
}

async fn playlist_count(url: &str, id: &str) -> Option<u32> {
    // Mixes are generated recommendations, not playlists with stable sizes.
    if id.starts_with("RD") {
        return None;
    }
    // Request YouTube's public page without a consent interstitial or session cookies.
    let request = CLIENT
        .as_ref()
        .ok()?
        .get(url)
        .query(&[("hl", "en"), ("ucbcb", "1")]);
    decode_playlist_count(&bounded_body(request, MAX_PLAYLIST_PAGE).await?)
}

pub(crate) async fn playlist_preview(id: &str) -> PlaylistMetadata {
    if !playlist_id(id) {
        return PlaylistMetadata::default();
    }
    let playlist = format!("https://{HOST}/playlist?list={id}");
    let (embed, count) = tokio::join!(oembed(&playlist), playlist_count(&playlist, id));
    let mut metadata = embed
        .as_deref()
        .and_then(decode_playlist_oembed)
        .unwrap_or_default();
    metadata.count = count;
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_keeps_plain_text_and_only_matching_csp_allowed_artwork() {
        let record = |url| {
            serde_json::to_vec(&serde_json::json!({
                "title": "  A \"real\" title\n  ", "author_name": "Channel 🎵",
                "thumbnail_url": url, "html": "<iframe src='https://example.test'></iframe>"
            }))
            .unwrap()
        };
        let thumbnail = "https://i.ytimg.com/vi/abcdefghijk/hqdefault.jpg";
        let info = decode("abcdefghijk", &record(thumbnail)).unwrap();
        assert_eq!(info.title, "A \"real\" title");
        assert_eq!(info.channel, "Channel 🎵");
        assert_eq!(info.thumbnail.as_deref(), Some(thumbnail));
        for url in [
            "https://i.ytimg.com/vi/lmnopqrstuv/hqdefault.jpg",
            "https://example.test/vi/abcdefghijk/hqdefault.jpg",
        ] {
            assert!(
                decode("abcdefghijk", &record(url))
                    .unwrap()
                    .thumbnail
                    .is_none()
            );
        }
        assert!(decode("abcdefghijk", br#"{"title":"\n", "author_name":"Channel"}"#).is_none());
    }

    #[test]
    fn playlist_oembed_keeps_independent_nonempty_title_and_author() {
        let metadata = decode_playlist_oembed(
            br#"{"title":" \tA\n\u00a0playlist\u0000  ","author_name":" Artist \u0000 "}"#,
        )
        .unwrap();
        assert_eq!(metadata.title.as_deref(), Some("A playlist"));
        assert_eq!(metadata.author.as_deref(), Some("Artist"));

        let metadata = decode_playlist_oembed(br#"{"title":null,"author_name":"Artist"}"#).unwrap();
        assert!(metadata.title.is_none());
        assert_eq!(metadata.author.as_deref(), Some("Artist"));

        let prefix = "日".repeat(120);
        let body = format!(r#"{{"title":"  {prefix} more","author_name":" \u0000 "}}"#);
        let metadata = decode_playlist_oembed(body.as_bytes()).unwrap();
        assert_eq!(metadata.title, Some(prefix));
        assert!(metadata.author.is_none());

        let prefix = "日".repeat(119);
        let body = format!(r#"{{"title":"{prefix} more"}}"#);
        assert_eq!(
            decode_playlist_oembed(body.as_bytes()).unwrap().title,
            Some(prefix)
        );
    }

    #[test]
    fn playlist_count_uses_only_exact_playlist_totals_without_availability_warnings() {
        let page = |stats, alerts| {
            let data = serde_json::json!({
                "contents": [{"videoRenderer":{"videoId":"abcdefghijk"}},
                    {"continuationItemRenderer":{"continuationEndpoint":{}}}],
                "sidebar": {"playlistSidebarRenderer": {"items": [
                    {"playlistSidebarPrimaryInfoRenderer": {"stats": stats}}
                ]}},
                "alerts": alerts
            });
            format!("<script>var ytInitialData = {data};</script>")
        };
        let count = serde_json::json!({"runs":[{"text":"1,234"},{"text":" videos"}]});
        let stats = serde_json::json!([count, {"simpleText":"735,463 views"}]);
        let html = page(stats.clone(), Value::Null);
        assert_eq!(decode_playlist_count(html.as_bytes()), Some(1234));
        let html = page(
            stats,
            serde_json::json!([{"alertWithButtonRenderer":{"text":{
                "simpleText":"5 unavailable videos are hidden"
            }}}]),
        );
        assert_eq!(decode_playlist_count(html.as_bytes()), None);
        for (label, expected) in [
            ("0 videos", Some(0)),
            ("1 video", Some(1)),
            ("1.2K videos", None),
            ("1,23 videos", None),
            ("+8 videos", None),
            ("4,294,967,296 videos", None),
            ("735,463 views", None),
        ] {
            let html = page(serde_json::json!([{"simpleText":label}]), Value::Null);
            assert_eq!(decode_playlist_count(html.as_bytes()), expected);
        }
        let html = page(serde_json::json!([]), Value::Null);
        assert_eq!(decode_playlist_count(html.as_bytes()), None);
    }

    #[tokio::test]
    async fn lookups_refuse_invalid_ids_without_opening_a_connection() {
        for id in ["PLabcdefghij", "http://host", "abcd&efghij", "abcdefghij/"] {
            assert!(preview_metadata(id).await.is_none());
        }
        for id in ["abcdefghijk", "PLabcdefghij&v=abcdefghijk", "PLshort"] {
            let metadata = playlist_preview(id).await;
            assert!(
                metadata.title.is_none() && metadata.author.is_none() && metadata.count.is_none()
            );
        }
    }
}

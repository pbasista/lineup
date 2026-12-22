use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};

use super::{
    network::{PublicDns, SUBTITLE_HOST, subtitle_url},
    text,
};

const MAX_BODY: usize = 4 * 1024 * 1024;
static CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .dns_resolver(Arc::new(PublicDns(SUBTITLE_HOST)))
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(12))
        .user_agent(concat!("LineUp/", env!("CARGO_PKG_VERSION")))
        .build()
});

pub(super) fn language_tag(tag: &str) -> Option<&str> {
    let mut parts = tag.split('-');
    let primary = parts.next()?;
    (tag.len() <= 48
        && (2..=8).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|part| {
            !part.is_empty() && part.len() <= 8 && part.bytes().all(|b| b.is_ascii_alphanumeric())
        }))
    .then_some(tag)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Manual,
    Automatic,
    Translated,
}

pub(super) fn tracks(info: &Value, id: &str) -> Vec<Value> {
    let mut tracks = BTreeMap::new();
    for (field, automatic) in [("subtitles", false), ("automatic_captions", true)] {
        let Some(languages) = info[field].as_object() else {
            continue;
        };
        for (tag, variants) in languages {
            // yt-dlp also lists the original automatic track under a second, -orig key.
            let tag = if automatic {
                tag.strip_suffix("-orig").unwrap_or(tag)
            } else {
                tag
            };
            let Some(tag) = language_tag(tag) else {
                continue;
            };
            let lang = tag.to_ascii_lowercase();
            for variant in variants.as_array().into_iter().flatten() {
                if variant["ext"] != "vtt" {
                    continue;
                }
                let Some(url) = variant["url"]
                    .as_str()
                    .and_then(|url| subtitle_url(url, Some(id)))
                else {
                    continue;
                };
                let kind = if !automatic {
                    Kind::Manual
                } else if url.query_pairs().any(|(name, _)| name == "tlang") {
                    Kind::Translated
                } else {
                    Kind::Automatic
                };
                let entries = tracks.entry(kind).or_insert_with(BTreeMap::new);
                if !entries.contains_key(lang.as_str()) {
                    // Each language can have equivalent entries from several player clients.
                    let name = text(&variant["name"], 96);
                    let name = if kind == Kind::Automatic {
                        [" (Original)", " (auto-generated)"]
                            .into_iter()
                            .find_map(|suffix| name.strip_suffix(suffix))
                            .unwrap_or(&name)
                    } else {
                        &name
                    };
                    let name = if name.is_empty() || name.contains("://") {
                        tag
                    } else {
                        name
                    };
                    let (kind_id, suffix) = match kind {
                        Kind::Manual => ("manual", ""),
                        Kind::Automatic => ("auto", " (automatic)"),
                        Kind::Translated => ("translated", " (auto-translated)"),
                    };
                    entries.insert(
                        lang.clone(),
                        json!({
                            "id": format!("sub_{kind_id}_{lang}"),
                            "label": format!("{name}{suffix}"),
                            "url": url.as_str(),
                        }),
                    );
                }
            }
        }
    }
    tracks
        .into_values()
        .flat_map(BTreeMap::into_values)
        .collect()
}

fn webvtt(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if text.contains('\0') {
        return false;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some((header, _)) = text.split_once(['\r', '\n']) else {
        return false;
    };
    header.strip_prefix("WEBVTT").is_some_and(|suffix| {
        suffix.is_empty() || (suffix.starts_with([' ', '\t']) && !suffix.contains("-->"))
    })
}

pub(crate) async fn subtitle(track: &Value) -> Result<Vec<u8>> {
    let url = track["url"]
        .as_str()
        .and_then(|url| subtitle_url(url, None))
        .context("Invalid YouTube subtitle track")?;
    // Transport errors can include the signed URL; never propagate their details.
    let client = CLIENT
        .as_ref()
        .map_err(|_| anyhow!("Could not set up YouTube subtitles"))?;
    let mut response = client
        .get(url)
        .header(header::ACCEPT, "text/vtt, */*;q=0.1")
        .header(header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(|_| anyhow!("Could not reach YouTube subtitles"))?;
    ensure!(
        response.status() == StatusCode::OK,
        "YouTube did not serve subtitles (HTTP {})",
        response.status().as_u16()
    );
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= MAX_BODY as u64),
        "YouTube subtitles exceeded the size limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Could not read YouTube subtitles"))?
    {
        ensure!(
            chunk.len() <= MAX_BODY - bytes.len(),
            "YouTube subtitles exceeded the size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    ensure!(webvtt(&bytes), "YouTube did not return WebVTT subtitles");
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_only_vtt_tracks_for_this_video_and_deduplicates_original_auto_captions() {
        let url = "https://www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt";
        let caption = json!({"ext":"vtt", "url":url, "name":"English"});
        let info = json!({
            "subtitles": {
                "en": [{"ext":"srv3", "url":url}, caption],
                "de": [{"ext":"vtt", "url":"https://www.youtube.com/api/timedtext?v=lmnopqrstuv&fmt=vtt"}],
            },
            "automatic_captions": {
                "en": [caption], "en-orig": [caption],
                "pt-BR": [{"ext":"vtt", "url":format!("{url}&tlang=pt-BR"), "name":"Português (Brasil)"}],
            },
        });
        let list = tracks(&info, "abcdefghijk");
        assert_eq!(
            list,
            vec![
                json!({"id":"sub_manual_en", "label":"English", "url":url}),
                json!({"id":"sub_auto_en", "label":"English (automatic)", "url":url}),
                json!({"id":"sub_translated_pt-br", "label":"Português (Brasil) (auto-translated)", "url":format!("{url}&tlang=pt-BR")}),
            ]
        );
    }

    #[test]
    fn rejects_non_canonical_or_ambiguous_subtitle_urls() {
        for url in [
            "https://www.youtube.com.evil.test/api/timedtext?v=abcdefghijk&fmt=vtt",
            "http://www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt",
            "https://user@www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt",
            "https://www.youtube.com:8443/api/timedtext?v=abcdefghijk&fmt=vtt",
            "https://www.youtube.com/redirect?v=abcdefghijk&fmt=vtt",
            "https://www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt&fmt=json3",
            "https://www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt&v=lmnopqrstuv",
            "https://www.youtube.com/api/timedtext?v=abcdefghijk",
        ] {
            assert!(subtitle_url(url, None).is_none(), "{url}");
        }
    }

    #[test]
    fn rejects_error_bodies_and_accepts_vtt_signature_with_bom_or_header_text() {
        for body in [
            b"WEBVTT\n\n00:00.000 --> 00:01.000\nHello\n".as_slice(),
            b"\xef\xbb\xbfWEBVTT captions\r\n\r\n",
        ] {
            assert!(webvtt(body));
        }
        for body in [
            b"<html>Not found</html>".as_slice(),
            b"WEBVTT-BAD\n\n",
            b"WEBVTT --->\n\n",
            b"WEBVTT\n\0",
            b"WEBVTT\n\xff",
            b"",
        ] {
            assert!(!webvtt(body));
        }
    }
}

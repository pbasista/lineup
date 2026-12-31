use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};

use super::{
    network::{PublicDns, SUBTITLE_HOST, subtitle_url},
    youtube::policy::{TextStyle, captions},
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

pub(super) fn tracks(info: &Value, id: &str) -> Vec<Value> {
    captions(
        [info],
        id,
        TextStyle::Plain,
        usize::MAX,
        |url, id| subtitle_url(url, Some(id)),
        |kind, _, lang, label, url| json!({"id": format!("sub_{}_{lang}", kind.name()), "label":label, "url":url}),
    )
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

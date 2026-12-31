use std::{borrow::Cow, collections::HashMap};

use serde_json::Value;

use super::{
    Active,
    tv::{Decimal, StreamInfo, Video},
};
use crate::i18n::{Language, mark};

impl StreamInfo {
    pub(super) fn for_playback(
        active: Option<&Active>,
        video: Video,
        props: &HashMap<&'static str, Value>,
        fps: Option<f64>,
        lang: Language,
    ) -> Self {
        let Some(active) = active else {
            return Self::default();
        };
        let mut info = Self::default();
        // Wait for this file's explicit track-list reply. During replacement,
        // an empty or missing observer value doesn't establish what's off.
        if !active.loaded || !active.tracks_checked {
            return info;
        }
        let Some(tracks) = props
            .get("track-list")
            .and_then(Value::as_array)
            .filter(|tracks| !tracks.is_empty())
        else {
            return info;
        };
        let (mut video_track, mut audio, mut sub) = (None, None, None);
        for track in tracks.iter().filter(|track| track["selected"] == true) {
            match track["type"].as_str() {
                Some("video") => video_track = Some(track),
                Some("audio") => audio = Some(track),
                Some("sub") => sub = Some(track),
                _ => (),
            }
        }
        let video = !matches!(video, Video::None);
        if video && let Some(track) = video_track.filter(|track| track["albumart"] != true) {
            let params = props.get("video-dec-params").unwrap_or(&Value::Null);
            let resolution = |width: &Value, height: &Value| {
                positive_integer(width).zip(positive_integer(height))
            };
            if let Some((w, h)) = resolution(&params["w"], &params["h"])
                .or_else(|| resolution(&track["demux-w"], &track["demux-h"]))
                .or_else(|| resolution(&active.load["video_width"], &active.load["video_height"]))
            {
                info.resolution = format!("{w}×{h}");
            }
            info.dynamic_range = dynamic_range(params);
            // Keep fractional NTSC rates distinct from integer 24/30/60 fps.
            if let Some(rate) = fps.map(|n| (n * 1000.0).round() / 1000.0)
                && rate.is_finite()
                && rate > 0.0
            {
                info.frame_rate = format!("{} {}", Decimal(rate, lang), lang.tr("fps"));
            }
        }
        info.audio = audio.map_or_else(
            || lang.tr("Off").into(),
            |track| audio_info(track, &active.load, video, lang),
        );
        info.subtitles = if let Some(track) = sub {
            if let Some((id, name)) = active.subtitles.selected_label(track)
                && let Some(name) = display_label(name)
            {
                subtitle_name(id, name, lang).into_owned()
            } else {
                track_title(track)
                    .or_else(|| label(&track["lang"]))
                    .unwrap_or_else(|| lang.tr("On"))
                    .into()
            }
        } else {
            lang.tr("Off").into()
        };
        info
    }
}

fn dynamic_range(params: &Value) -> &'static str {
    // Use the source transfer reported by mpv, not the output's tone mapping,
    // a guessed transfer, color primaries or bit depth.
    match params["gamma"].as_str() {
        Some("pq" | "hlg") => "HDR",
        Some(
            "bt.1886" | "srgb" | "gamma1.8" | "gamma2.0" | "gamma2.2" | "gamma2.4" | "gamma2.6"
            | "gamma2.8" | "prophoto" | "st428",
        ) => "SDR",
        _ => "",
    }
}

fn audio_info(track: &Value, load: &Value, video: bool, lang: Language) -> String {
    // Resolver facts describe the external audio in a split load, not a
    // different track that mpv might select from the primary container.
    let source =
        if load["video"].is_string() && load["audio"].is_string() && track["external"] != true {
            &Value::Null
        } else {
            load
        };
    let name = if let Some(name) = label(&source["audio_label"]) {
        audio_name(
            source["audio_identity"].as_str().unwrap_or_default(),
            name,
            lang,
        )
    } else {
        Cow::Borrowed(
            track_title(track)
                .or_else(|| label(&source["audio_language"]))
                .or_else(|| label(&track["lang"]))
                .unwrap_or_else(|| lang.tr("Default")),
        )
    };
    if video {
        return name.into_owned();
    }
    let codec = codec(&track["codec"]).or_else(|| codec(&source["audio_codec"]));
    let rate = positive_integer(&track["demux-samplerate"]).map(|hz| hz as f64 / 1000.0);
    match (codec, rate) {
        (Some(codec), Some(rate)) => format!("{codec} · {} kHz · {name}", Decimal(rate, lang)),
        (Some(codec), None) => format!("{codec} · {name}"),
        (None, Some(rate)) => format!("{} kHz · {name}", Decimal(rate, lang)),
        (None, None) => name.into_owned(),
    }
}

// Only replace suffixes added by the resolver to a matching track identity.
// Track names and native titles may contain the same words verbatim.
fn subtitle_name<'a>(id: &str, name: &'a str, lang: Language) -> Cow<'a, str> {
    if lang != Language::En {
        let kind = if id.starts_with("sub_auto_") {
            Some((" (automatic)", mark("{name} (automatic)")))
        } else if id.starts_with("sub_translated_") {
            Some((" (auto-translated)", mark("{name} (auto-translated)")))
        } else {
            None
        };
        if let Some((suffix, template)) = kind
            && let Some(base) = name.strip_suffix(suffix)
        {
            return lang.fmt(template, &[("name", base)]).into();
        }
    }
    name.into()
}

fn audio_name<'a>(id: &str, name: &'a str, lang: Language) -> Cow<'a, str> {
    let Some(id) = id.strip_prefix("audio_").filter(|_| lang != Language::En) else {
        return name.into();
    };
    let stable = id
        .ends_with("_drc")
        .then(|| name.strip_suffix(" (stable volume)"))
        .flatten();
    let name = stable.unwrap_or(name);
    let id = id.strip_suffix("_drc").unwrap_or(id);
    let role = match id.rsplit_once('_').map(|(_, role)| role) {
        Some("original") => Some((" (original)", mark("{name} (original)"))),
        Some("dub") => Some((" (dubbed)", mark("{name} (dubbed)"))),
        Some("auto") => Some((" (auto-dubbed)", mark("{name} (auto-dubbed)"))),
        Some("description") => Some((" (audio description)", mark("{name} (audio description)"))),
        Some("secondary") => Some((" (secondary)", mark("{name} (secondary)"))),
        _ => None,
    };
    let name = if let Some((suffix, template)) = role
        && let Some(base) = name.strip_suffix(suffix)
    {
        Cow::Owned(lang.fmt(template, &[("name", base)]))
    } else {
        Cow::Borrowed(name)
    };
    if stable.is_some() {
        lang.fmt("{name} (stable volume)", &[("name", &name)])
            .into()
    } else {
        name
    }
}

fn positive_integer(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0)
}

fn track_title(track: &Value) -> Option<&str> {
    // mpv can derive an external track's title from its filename or URL.
    if track["external"] == true {
        None
    } else {
        label(&track["title"])
    }
}

fn label(value: &Value) -> Option<&str> {
    display_label(value.as_str()?)
}

fn display_label(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && !matches!(text, "und" | "unknown")
        && !text.contains("//")
        && !text.chars().any(char::is_control))
    .then_some(text)
}

fn codec(value: &Value) -> Option<&str> {
    let name = value.as_str()?;
    Some(match name.split('.').next()? {
        "h264" | "avc1" | "avc3" => "H.264",
        "hevc" | "hvc1" | "hev1" => "HEVC",
        "av1" | "av01" => "AV1",
        "vp9" | "vp09" => "VP9",
        "vp8" | "vp08" => "VP8",
        "aac" | "mp4a" => "AAC",
        "opus" => "Opus",
        "vorbis" => "Vorbis",
        "flac" => "FLAC",
        "mp3" => "MP3",
        "ac3" => "AC-3",
        "eac3" => "E-AC-3",
        "alac" => "ALAC",
        _ if name.starts_with("pcm_") => "PCM",
        "" | "unknown" | "none" => return None,
        _ if name.len() <= 32
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) =>
        {
            name
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn confirmed_tracks_use_decoded_quality_and_the_selected_default_audio() {
        let mut active = Active::new(json!({
            "video":"video", "audio":"audio", "video_width":1280, "video_height":720,
            "audio_label":"Slovak", "audio_codec":"mp4a.40.2"
        }));
        active.loaded = true;
        let props = HashMap::from([
            (
                "video-dec-params",
                json!({"w":1920, "h":1080, "gamma":"pq"}),
            ),
            (
                "track-list",
                json!([
                    {"type":"video", "selected":true, "demux-w":1280, "demux-h":720, "codec":"h264"},
                    {"type":"audio", "selected":false, "lang":"eng"},
                    {
                        "type":"audio", "selected":true, "external":true, "codec":"opus",
                        "demux-samplerate":48000
                    }
                ]),
            ),
        ]);
        let fps = Some(24_000.0 / 1001.0);
        let pending =
            StreamInfo::for_playback(Some(&active), Video::Ready, &props, fps, Language::En);
        assert!(pending.audio.is_empty());
        assert!(pending.frame_rate.is_empty());
        active.tracks_checked = true;
        let info = StreamInfo::for_playback(Some(&active), Video::Ready, &props, fps, Language::En);
        assert_eq!(info.resolution, "1920×1080");
        assert_eq!(info.audio, "Slovak");
        assert_eq!(info.frame_rate, "23.976 fps");
        assert_eq!(info.dynamic_range, "HDR");
        assert_eq!(info.subtitles, "Off");
    }

    #[test]
    fn range_follows_the_decoded_transfer_and_is_blank_when_unknown() {
        let mut active = Active::new(json!({"video":"clip"}));
        active.loaded = true;
        active.tracks_checked = true;
        let mut props = HashMap::from([(
            "track-list",
            json!([{"type":"video", "selected":true, "demux-w":1280, "demux-h":720}]),
        )]);
        for (gamma, range) in [
            (json!("hlg"), "HDR"),
            (json!("bt.1886"), "SDR"),
            (json!("auto"), ""),
            (Value::Null, ""),
        ] {
            props.insert(
                "video-dec-params",
                json!({"w":1920, "gamma":gamma, "primaries":"bt.2020", "pixelformat":"yuv420p10"}),
            );
            let info =
                StreamInfo::for_playback(Some(&active), Video::Ready, &props, None, Language::En);
            assert_eq!(info.resolution, "1280×720");
            assert_eq!(info.dynamic_range, range);
        }
    }

    #[test]
    fn localized_catalog_roles_do_not_change_user_track_names() {
        let label = "Studio Notes (dubbed)";
        let info = |id: &str| {
            let mut active = Active::new(json!({
                "audio":"audio", "audio_label":label, "audio_identity":id
            }));
            active.loaded = true;
            active.tracks_checked = true;
            let props = HashMap::from([(
                "track-list",
                json!([
                    {"type":"audio", "selected":true, "external":true}
                ]),
            )]);
            StreamInfo::for_playback(Some(&active), Video::None, &props, None, Language::Fr)
        };
        assert_eq!(info("").audio, label);
        let dubbed = info("audio_en_dub");
        assert_eq!(
            dubbed.audio,
            Language::Fr.fmt("{name} (dubbed)", &[("name", "Studio Notes")])
        );
        assert_ne!(dubbed.audio, label);
        assert_ne!(dubbed.subtitles, "Off");
    }

    #[test]
    fn metadata_never_uses_an_unselected_track_or_a_url_as_its_label() {
        let mut active = Active::new(json!({"video":"video"}));
        active.loaded = true;
        active.tracks_checked = true;
        let mut props = HashMap::from([(
            "track-list",
            json!([
                {"type":"video", "selected":true, "codec":"av1"},
                {"type":"audio", "selected":false, "lang":"spa"}
            ]),
        )]);
        let info = StreamInfo::for_playback(
            Some(&active),
            Video::Ready,
            &props,
            Some(f64::NAN),
            Language::En,
        );
        assert_eq!(info.audio, "Off");
        assert!(info.resolution.is_empty());
        assert!(info.frame_rate.is_empty());
        props.insert("track-list", json!([
            {"type":"audio", "selected":true, "codec":"opus", "title":"https://example.test/stream?signature=private"},
            {"type":"sub", "selected":false, "lang":"slk"}
        ]));
        let info =
            StreamInfo::for_playback(Some(&active), Video::None, &props, Some(60.0), Language::En);
        assert!(info.resolution.is_empty());
        assert!(info.frame_rate.is_empty());
        assert_eq!(info.audio, "Opus · Default");
        assert_eq!(info.subtitles, "Off");
    }
}

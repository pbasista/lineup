//! Platform-independent facts and policy for yt-dlp YouTube inventories.
use std::{borrow::Cow, collections::BTreeMap};

use serde_json::{Value, json};
use url::Url;

use crate::settings::language_tag;

pub(crate) const VIDEO_DETAIL_FIELDS: [&str; 4] =
    ["upload_date", "view_count", "like_count", "dislike_count"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextStyle {
    Plain,
    SingleLine,
}

pub(crate) fn clean_text(raw: &str, limit: usize, style: TextStyle) -> String {
    if style == TextStyle::Plain {
        let mut text: String = raw
            .chars()
            .filter(|c| !c.is_control())
            .take(limit)
            .collect();
        text.truncate(text.trim_end().len());
        let start = text.len() - text.trim_start().len();
        drop(text.drain(..start));
        return text;
    }
    let mut text = String::new();
    let mut space = false;
    let mut len = 0;
    for c in raw.chars() {
        if c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}') {
            space = !text.is_empty();
        } else if !c.is_control() {
            if space {
                if len + 1 >= limit {
                    break;
                }
                text.push(' ');
                len += 1;
                space = false;
            }
            if len >= limit {
                break;
            }
            text.push(c);
            len += 1;
        }
    }
    text
}

pub(crate) fn text(value: &Value, limit: usize, style: TextStyle) -> String {
    clean_text(value.as_str().unwrap_or_default(), limit, style)
}

fn upload_date(raw: &str) -> Option<String> {
    if raw.len() != 8 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (year, month, day) = (&raw[..4], &raw[4..6], &raw[6..]);
    let y: u16 = year.parse().ok()?;
    let m: usize = month.parse().ok()?;
    let d: u8 = day.parse().ok()?;
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = [
        0,
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    (y != 0 && d != 0 && days.get(m).is_some_and(|&last| d <= last))
        .then(|| format!("{year}-{month}-{day}"))
}

fn project_video_details(item: &mut Value, info: &Value) {
    for key in VIDEO_DETAIL_FIELDS {
        let value = if key == "upload_date" {
            info[key].as_str().and_then(upload_date).map(Value::from)
        } else {
            info[key].as_u64().map(Value::from)
        };
        if let Some(value) = value {
            item[key] = value;
        }
    }
}

pub(crate) fn video_metadata(
    id: &str,
    info: &Value,
    style: TextStyle,
    artwork: impl Fn(&str, &str) -> bool,
) -> Value {
    let title = text(&info["title"], 384, style);
    let title = if title.is_empty() { id } else { &title };
    let channel = ["channel", "uploader"]
        .into_iter()
        .map(|field| text(&info[field], 192, style))
        .find(|name| !name.is_empty());
    let thumbnail = info["thumbnail"]
        .as_str()
        .into_iter()
        .chain(
            info["thumbnails"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .filter_map(|row| row["url"].as_str()),
        )
        .find(|url| artwork(url, id));
    let mut item = json!({"id":id,"title":title,"duration":info["duration"].as_f64().unwrap_or_default().max(0.0)});
    if let Some(channel) = channel {
        item["channel"] = channel.into();
    }
    if let Some(thumbnail) = thumbnail {
        item["thumbnail"] = thumbnail.into();
    }
    project_video_details(&mut item, info);
    item
}

pub(crate) fn timed_text(url: &Url, id: Option<&str>, skip_empty: bool) -> bool {
    if url.host_str() != Some("www.youtube.com") || url.path() != "/api/timedtext" {
        return false;
    }
    let (mut video, mut format) = (false, false);
    for (name, value) in url
        .query_pairs()
        .filter(|(_, val)| !skip_empty || !val.is_empty())
    {
        match name.as_ref() {
            "fmt" if !format && value == "vtt" => format = true,
            "v" if !video
                && super::video_id(&value)
                && id.is_none_or(|id| id == value.as_ref()) =>
            {
                video = true
            }
            "fmt" | "v" => return false,
            _ => (),
        }
    }
    format && video
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CaptionKind {
    Manual,
    Automatic,
    Translated,
}

impl CaptionKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Automatic => "auto",
            Self::Translated => "translated",
        }
    }
    fn suffix(self) -> &'static str {
        match self {
            Self::Manual => "",
            Self::Automatic => " (automatic)",
            Self::Translated => " (auto-translated)",
        }
    }
}

pub(crate) fn captions<T>(
    infos: impl IntoIterator<Item = T>,
    id: &str,
    style: TextStyle,
    limit: usize,
    validate: impl Fn(&str, &str) -> Option<Url>,
    apply: impl Fn(CaptionKind, &str, &str, &str, &str) -> Value,
) -> Vec<Value>
where
    T: std::borrow::Borrow<Value>,
{
    let mut tracks = BTreeMap::new();
    for info in infos {
        let info = info.borrow();
        for (field, automatic) in [("subtitles", false), ("automatic_captions", true)] {
            for (tag, variants) in info[field].as_object().into_iter().flatten() {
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
                    let Some(raw) = variant["url"].as_str() else {
                        continue;
                    };
                    let Some(url) = validate(raw, id) else {
                        continue;
                    };
                    let kind = if !automatic {
                        CaptionKind::Manual
                    } else if url.query_pairs().any(|(key, _)| key == "tlang") {
                        CaptionKind::Translated
                    } else {
                        CaptionKind::Automatic
                    };
                    let entries = tracks.entry(kind).or_insert_with(BTreeMap::new);
                    if !entries.contains_key(lang.as_str()) {
                        let name = text(&variant["name"], 96, style);
                        let name = if kind == CaptionKind::Automatic {
                            let label = name.strip_suffix(" (Original)").unwrap_or(&name);
                            if style == TextStyle::SingleLine || label.len() == name.len() {
                                label.strip_suffix(" (auto-generated)").unwrap_or(label)
                            } else {
                                label
                            }
                        } else {
                            &name
                        };
                        let name = if name.is_empty() || name.contains("://") {
                            tag
                        } else {
                            name
                        };
                        let label = format!("{name}{}", kind.suffix());
                        entries.insert(
                            lang.clone(),
                            apply(
                                kind,
                                tag,
                                &lang,
                                &label,
                                if style == TextStyle::Plain {
                                    url.as_str()
                                } else {
                                    raw
                                },
                            ),
                        );
                    }
                }
            }
        }
    }
    tracks
        .into_values()
        .flat_map(BTreeMap::into_values)
        .take(limit)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    H264,
    Vp9,
    Vp8,
    Av1,
    Hevc,
}

impl Codec {
    pub(crate) fn read(name: &str) -> Option<Self> {
        if name == "H.264" {
            return Some(Self::H264);
        }
        match name.split('.').next()? {
            "avc1" | "avc3" | "h264" => Some(Self::H264),
            "vp9" | "vp09" | "VP9" => Some(Self::Vp9),
            "vp8" | "vp08" | "VP8" => Some(Self::Vp8),
            "av1" | "av01" | "AV1" => Some(Self::Av1),
            "hvc1" | "hev1" | "hevc" | "HEVC" => Some(Self::Hevc),
            _ => None,
        }
    }
}

pub(crate) fn audio_codec(name: &str) -> Option<&'static str> {
    match name.split('.').next()? {
        "mp4a" | "aac" => Some("aac"),
        "opus" => Some("opus"),
        "vorbis" => Some("vorbis"),
        _ => None,
    }
}

pub(crate) fn https_format(format: &Value) -> Option<&str> {
    (format["protocol"] == "https" && matches!(format["has_drm"], Value::Null | Value::Bool(false)))
        .then(|| format["format_id"].as_str().filter(|id| !id.is_empty()))?
}

/// yt-dlp returns a signed rendition playlist, not a downloadable media file.
/// Never pass arbitrary extractor URLs to an HLS player.
pub(crate) fn live_hls_url(format: &Value) -> Option<&str> {
    if !matches!(format["protocol"].as_str(), Some("m3u8" | "m3u8_native"))
        || !matches!(format["has_drm"], Value::Null | Value::Bool(false))
        || format["is_from_start"] == true
    {
        return None;
    }
    let raw = format["url"].as_str()?;
    let path = raw.strip_prefix("https://manifest.googlevideo.com/api/manifest/hls_playlist/")?;
    if raw.len() > super::MAX_URL
        || path.is_empty()
        || path
            .bytes()
            .any(|b| !(33..127).contains(&b) || matches!(b, b'#' | b'\\'))
    {
        return None;
    }
    Url::parse(raw)
        .ok()?
        .path()
        .starts_with("/api/manifest/hls_playlist/")
        .then_some(raw)
}

const HEADER_NAMES: [&str; 5] = [
    "User-Agent",
    "Referer",
    "Origin",
    "Accept",
    "Accept-Language",
];

pub(crate) fn allowed_headers(
    input: &Value,
    style: TextStyle,
) -> impl Iterator<Item = (&'static str, &Value)> {
    input
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(move |(name, value)| {
            let name = HEADER_NAMES
                .into_iter()
                .find(|h| name.eq_ignore_ascii_case(h))?;
            value
                .as_str()
                .is_some_and(|s| {
                    s.len() <= 2048
                        && if style == TextStyle::SingleLine {
                            !s.is_empty() && s.bytes().all(|b| (32..127).contains(&b))
                        } else {
                            !s.bytes().any(|b| b.is_ascii_control())
                        }
                })
                .then_some((name, value))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioRole {
    Main,
    Original,
    Dubbed,
    AutoDubbed,
    Descriptive,
    Secondary,
}

impl AudioRole {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Original => "original",
            Self::Dubbed => "dub",
            Self::AutoDubbed => "auto",
            Self::Descriptive => "description",
            Self::Secondary => "secondary",
        }
    }
    fn suffix(self) -> &'static str {
        match self {
            Self::Main => "",
            Self::Original => " (original)",
            Self::Dubbed => " (dubbed)",
            Self::AutoDubbed => " (auto-dubbed)",
            Self::Descriptive => " (audio description)",
            Self::Secondary => " (secondary)",
        }
    }
    pub(crate) fn default_rank(self) -> u8 {
        match self {
            Self::Original => 2,
            Self::Main => 1,
            _ => 0,
        }
    }
}

pub(crate) struct AudioIdentity<'a> {
    pub(crate) language: Cow<'a, str>,
    pub(crate) role: AudioRole,
    pub(crate) drc: bool,
    name: &'a str,
    style: TextStyle,
}

impl<'a> AudioIdentity<'a> {
    pub(crate) fn read(info: &'a Value, url: &Url, style: TextStyle) -> Self {
        let tags = url
            .query_pairs()
            .find_map(|(name, value)| (name == "xtags").then_some(value));
        let tag = |name| {
            let tags = tags.as_deref()?.split(['&', ':']);
            let mut matching = tags.filter_map(|part| {
                let (key, value) = part.split_once('=')?;
                (key == name).then_some(value)
            });
            if style == TextStyle::Plain {
                matching.next()
            } else {
                matching.last()
            }
        };
        let raw_language = info["language"].as_str().unwrap_or_default();
        let base_language = raw_language.strip_suffix("-desc").unwrap_or(raw_language);
        let note = info["format_note"].as_str().unwrap_or_default();
        let name = note.split(',').next().unwrap_or_default().trim();
        let lower_name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(name.to_ascii_lowercase())
        } else {
            Cow::Borrowed(name)
        };
        let role = match tag("acont") {
            Some("original") => AudioRole::Original,
            Some("dubbed") => AudioRole::Dubbed,
            Some("dubbed-auto") => AudioRole::AutoDubbed,
            Some("descriptive") => AudioRole::Descriptive,
            Some("secondary") => AudioRole::Secondary,
            _ if raw_language.ends_with("-desc")
                || lower_name.contains("descriptive")
                || lower_name.contains("audio description") =>
            {
                AudioRole::Descriptive
            }
            _ if ["auto-dub", "auto dub", "automatic dub"]
                .into_iter()
                .any(|marker| lower_name.contains(marker)) =>
            {
                AudioRole::AutoDubbed
            }
            _ if lower_name.contains("dubbed") => AudioRole::Dubbed,
            _ if lower_name.contains("secondary") => AudioRole::Secondary,
            _ if lower_name.contains("original")
                || info["language_preference"].as_f64() == Some(10.0) =>
            {
                AudioRole::Original
            }
            _ => AudioRole::Main,
        };
        let drc = tag("drc") == Some("1")
            || info["format_id"]
                .as_str()
                .is_some_and(|id| id.split('-').any(|p| p == "drc"))
            || (style == TextStyle::SingleLine && note.contains("DRC"));
        let mut language = match tag("lang").and_then(language_tag) {
            Some(lang) if lang != base_language => Cow::Owned(lang.to_owned()),
            _ => Cow::Borrowed(language_tag(base_language).unwrap_or("und")),
        };
        if style == TextStyle::SingleLine && language.bytes().any(|b| b.is_ascii_uppercase()) {
            language.to_mut().make_ascii_lowercase();
        }
        const ROLES: [&str; 7] = [
            "default",
            "original",
            "auto-dubbed",
            "dubbed",
            "descriptive",
            "audio description",
            "secondary",
        ];
        let cut = if style == TextStyle::Plain {
            [
                " (default)",
                " (original)",
                " - original",
                " original",
                " (auto-dubbed)",
                " - auto-dubbed",
                " (dubbed)",
                " - dubbed",
                " (descriptive)",
                " - descriptive",
                " (audio description)",
                " - audio description",
                " (secondary)",
                " - secondary",
            ]
            .into_iter()
            .filter_map(|suffix| lower_name.find(suffix))
            .min()
        } else {
            lower_name.match_indices(' ').find_map(|(index, _)| {
                let suffix = &lower_name[index + 1..];
                let suffix = suffix
                    .strip_prefix('(')
                    .or_else(|| suffix.strip_prefix("- "))
                    .unwrap_or(suffix);
                ROLES
                    .into_iter()
                    .any(|role| {
                        suffix.strip_prefix(role).is_some_and(|tail| {
                            !tail.starts_with(|c: char| c.is_alphanumeric() || c == '_')
                        })
                    })
                    .then_some(index)
            })
        };
        let name = cut.map_or(name, |index| name[..index].trim());
        Self {
            language,
            role,
            drc,
            name,
            style,
        }
    }

    pub(crate) fn id(&self) -> String {
        let volume = if self.drc { "_drc" } else { "" };
        let mut id = format!("audio_{}_{}{volume}", self.language, self.role.tag());
        id.make_ascii_lowercase();
        id
    }

    pub(crate) fn label(&self) -> String {
        let name = clean_text(self.name, 96, self.style);
        let generic = ["", "tiny", "low", "medium", "high", "unknown"]
            .into_iter()
            .any(|word| {
                if self.style == TextStyle::Plain {
                    name == word
                } else {
                    name.eq_ignore_ascii_case(word)
                }
            });
        let name = if generic || name.contains("//") {
            if self.language == "und" {
                "Audio"
            } else {
                &self.language
            }
        } else {
            &name
        };
        let volume = if self.drc { " (stable volume)" } else { "" };
        format!("{name}{}{volume}", self.role.suffix())
    }
}

pub(crate) fn on_demand(info: &Value) -> bool {
    matches!(
        info["live_status"].as_str(),
        None | Some("not_live" | "was_live")
    )
}

pub(crate) fn public_vod(info: &Value) -> bool {
    matches!(info["availability"].as_str(), Some("public" | "unlisted")) && on_demand(info)
}

pub(crate) fn restricted(info: &Value) -> bool {
    matches!(
        info["availability"].as_str(),
        Some("private" | "premium_only" | "subscriber_only" | "needs_auth")
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    Fast,
    Recovery,
    Full,
}

impl Profile {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Recovery => "recovery",
            Self::Full => "full",
        }
    }
}

pub(crate) enum Fallback {
    Playback,
    Replacement,
    Preference,
}

impl Fallback {
    pub(crate) fn profiles(self) -> &'static [Profile] {
        match self {
            Self::Playback => &[Profile::Full, Profile::Recovery],
            Self::Replacement => &[Profile::Recovery, Profile::Full],
            Self::Preference => &[Profile::Recovery],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_live_edge_google_video_renditions_reach_the_hls_player() {
        let url = "https://manifest.googlevideo.com/api/manifest/hls_playlist/id/abc";
        let mut format = json!({"protocol":"m3u8_native", "url":url});
        assert_eq!(live_hls_url(&format), Some(url));
        for field in ["has_drm", "is_from_start"] {
            format[field] = true.into();
            assert!(live_hls_url(&format).is_none());
            format[field] = false.into();
        }
        for bad in [
            url.replace("https:", "http:"),
            url.replace(".com/", ".com.example/"),
            url.replace(".com/", ".com@localhost/"),
            url.replace("/id/", "/%2e%2e/"),
            url.replace("/id/", "/id/\r\n"),
        ] {
            format["url"] = bad.into();
            assert!(live_hls_url(&format).is_none());
        }
    }
}

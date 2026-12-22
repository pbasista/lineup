use std::{borrow::Cow, collections::BTreeMap};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, header};
use serde_json::{Value, json};
use url::Url;

use super::{Link, extract::Terminal, item, network, subtitles};

fn integer(value: &Value) -> u64 {
    value.as_u64().unwrap_or_default()
}
fn positive(value: &Value) -> f64 {
    value.as_f64().filter(|n| *n > 0.0).unwrap_or_default()
}
fn cap(value: u64) -> u64 {
    if value == 0 { u64::MAX } else { value }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
    H264,
    Vp9,
    Vp8,
    Av1,
    Hevc,
}

fn codec(name: &str) -> Option<Codec> {
    if name == "H.264" {
        return Some(Codec::H264);
    }
    match name.split('.').next()? {
        "avc1" | "avc3" | "h264" => Some(Codec::H264),
        "vp9" | "vp09" | "VP9" => Some(Codec::Vp9),
        "vp8" | "vp08" | "VP8" => Some(Codec::Vp8),
        "av1" | "av01" | "AV1" => Some(Codec::Av1),
        "hvc1" | "hev1" | "hevc" | "HEVC" => Some(Codec::Hevc),
        _ => None,
    }
}

fn sdr_profile(codec: &str) -> bool {
    !["avc1.6e", "avc1.7a", "avc1.f4", "vp09.02", "vp09.03"]
        .into_iter()
        .any(|prefix| codec.starts_with(prefix))
}

pub(crate) fn h264_codec(name: &str) -> bool {
    codec(name) == Some(Codec::H264)
}

pub(crate) fn audio_codec(name: &str) -> bool {
    matches!(
        name.split('.').next(),
        Some("opus" | "mp4a" | "aac" | "vorbis")
    )
}

#[derive(PartialEq, Eq)]
enum Kind {
    Audio,
    Video,
    Combined,
}

struct Format<'a> {
    info: &'a Value,
    url: Url,
    kind: Kind,
    vcodec: &'a str,
    acodec: &'a str,
    height: u64,
    fps: f64,
    bitrate: f64,
}

impl<'a> Format<'a> {
    fn new(info: &'a Value) -> Option<Self> {
        if info["protocol"] != "https"
            || !matches!(info["has_drm"], Value::Null | Value::Bool(false))
        {
            return None;
        }
        let format = info["format_id"].as_str()?;
        if format.is_empty()
            || format.len() > 96
            || !format
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        let vcodec = info["vcodec"].as_str()?;
        let acodec = info["acodec"].as_str()?;
        let height = integer(&info["height"]);
        let kind = match (vcodec, acodec) {
            ("none", a) if audio_codec(a) => Kind::Audio,
            (v, "none") if codec(v).is_some() && height > 0 => Kind::Video,
            (v, a) if codec(v).is_some() && height > 0 && audio_codec(a) => Kind::Combined,
            _ => return None,
        };
        if kind != Kind::Audio
            && (!matches!(info["dynamic_range"].as_str(), None | Some("SDR"))
                || !sdr_profile(vcodec))
        {
            return None;
        }
        let url = network::media_url(info["url"].as_str()?)?;
        let bitrate = positive(
            &info[if kind == Kind::Audio && !info["abr"].is_null() {
                "abr"
            } else {
                "tbr"
            }],
        );
        Some(Self {
            info,
            url,
            kind,
            vcodec,
            acodec,
            height,
            fps: positive(&info["fps"]),
            bitrate,
        })
    }

    fn width(&self) -> u64 {
        integer(&self.info["width"])
    }

    fn track(&self, cacheable: bool) -> Value {
        let expires = self
            .url
            .query_pairs()
            .find(|(key, _)| key == "expire")
            .and_then(|(_, value)| value.parse::<u64>().ok());
        json!({"url": self.url.as_str(), "headers": headers(&self.info["http_headers"]),
            "format": self.info["format_id"], "codec": if self.kind == Kind::Audio { self.acodec } else { self.vcodec },
            "audio_codec": if self.kind == Kind::Video { None } else { Some(self.acodec) },
            "height": self.height, "width": self.width(), "fps": self.fps, "size": integer(&self.info["filesize"]),
            "language": self.info["language"], "protocol": "https", "expires": expires, "cacheable": cacheable})
    }
}

fn allowed_headers(input: &Value) -> impl Iterator<Item = (&'static str, &Value)> {
    input
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| {
            let name = [
                "User-Agent",
                "Referer",
                "Origin",
                "Accept",
                "Accept-Language",
            ]
            .into_iter()
            .find(|h| name.eq_ignore_ascii_case(h))?;
            let valid = value
                .as_str()
                .is_some_and(|s| s.len() <= 2048 && !s.bytes().any(|b| b.is_ascii_control()));
            valid.then_some((name, value))
        })
}

fn headers(input: &Value) -> serde_json::Map<String, Value> {
    allowed_headers(input)
        .map(|(name, value)| (name.into(), value.clone()))
        .collect()
}

#[derive(Debug)]
pub(super) enum Unplayable {
    Range(StatusCode),
    Connection,
    Body,
}

impl std::fmt::Display for Unplayable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Range(status) => {
                write!(
                    f,
                    "YouTube media did not serve the requested range (HTTP {})",
                    status.as_u16()
                )
            }
            Self::Connection => f.write_str("Could not verify YouTube media"),
            Self::Body => f.write_str("Could not read the YouTube media check"),
        }
    }
}

impl std::error::Error for Unplayable {}

fn check_range(status: StatusCode, headers: &header::HeaderMap) -> Result<()> {
    match status {
        StatusCode::TOO_MANY_REQUESTS => Err(Terminal::RATE_LIMITED.into()),
        StatusCode::UNAUTHORIZED | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
            Err(Terminal::RESTRICTED.into())
        }
        StatusCode::PARTIAL_CONTENT
            if headers
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("bytes 0-0/"))
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|length| length > 0) =>
        {
            Ok(())
        }
        StatusCode::PARTIAL_CONTENT
        | StatusCode::OK
        | StatusCode::FORBIDDEN
        | StatusCode::NOT_FOUND
        | StatusCode::GONE
        | StatusCode::RANGE_NOT_SATISFIABLE => Err(Unplayable::Range(status).into()),
        _ => bail!("YouTube media check failed (HTTP {})", status.as_u16()),
    }
}

pub(super) async fn verify(media: &Value) -> Result<()> {
    let client = network::MEDIA_CLIENT
        .as_ref()
        .context("Set up YouTube media check")?;
    // Check exactly the selected playback URLs. Starting with video avoids
    // probing audio after a rejected video request or a rate limit.
    for name in ["video", "audio"] {
        let track = &media[name];
        if track.is_null() {
            continue;
        }
        let url = track["url"]
            .as_str()
            .and_then(network::media_url)
            .context("Invalid YouTube media URL")?;
        let mut request = client
            .get(url)
            .header(header::RANGE, "bytes=0-0")
            .header(header::ACCEPT_ENCODING, "identity");
        for (name, value) in allowed_headers(&track["headers"]) {
            request = request.header(name, value.as_str().unwrap());
        }
        // reqwest errors may contain the signed URL; only return a sanitized cause.
        let mut response = request.send().await.map_err(|_| Unplayable::Connection)?;
        check_range(response.status(), response.headers())?;
        let byte = response.chunk().await.map_err(|_| Unplayable::Body)?;
        ensure!(byte.is_some_and(|buf| buf.len() == 1), Unplayable::Body);
    }
    Ok(())
}

fn compatible_headers(video: &Format, audio: &Format) -> bool {
    allowed_headers(&video.info["http_headers"]).all(|(name, value)| {
        allowed_headers(&audio.info["http_headers"])
            .all(|(other, other_value)| name != other || value == other_value)
    })
}

#[derive(Clone, Copy)]
struct VideoLimit {
    height: u64,
    fps: f64,
}

impl VideoLimit {
    fn measured(row: &Value, ceiling: u64) -> Option<Self> {
        let height = integer(&row["height"]).min(ceiling);
        let fps = positive(&row["fps"]);
        (height > 0 && fps > 0.0).then_some(Self { height, fps })
    }

    fn covers(self, other: Self) -> bool {
        self.height >= other.height && self.fps >= other.fps
    }

    fn fits(self, height: u64, width: u64, fps: f64) -> bool {
        height > 0
            && height <= self.height
            && width <= self.height.saturating_mul(2)
            && fps <= self.fps + 0.001
    }
}

type VideoRank = (u8, u64, u64, u32, bool);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    Explicit,
    Fallback,
    VerifiedSoftware,
    AdvertisedHardware,
    VerifiedHardware,
}

impl Evidence {
    fn verified(hardware: bool) -> Self {
        if hardware {
            Self::VerifiedHardware
        } else {
            Self::VerifiedSoftware
        }
    }
}

pub(crate) struct VideoPolicy {
    limits: [Option<(VideoLimit, Evidence)>; Codec::Hevc as usize + 1],
    additional: Vec<(Codec, VideoLimit, Evidence)>,
    explicit: Option<VideoLimit>,
    display_refresh: Option<f64>,
    fallback_limit: Option<VideoLimit>,
}

impl VideoPolicy {
    pub(crate) fn requested(settings: &Value, device: &Value) -> bool {
        let mode = settings["mode"].as_str().unwrap_or("auto");
        device["display"] == true
            && (mode == "video" || (mode == "auto" && device["recommended"] == "video"))
    }

    pub(crate) fn new(settings: &Value, device: &Value) -> Option<Self> {
        if !Self::requested(settings, device) {
            return None;
        }
        let hwdec = settings["hwdec"] != false;
        // A runtime V4L2 fallback supersedes H.264 hardware evidence for
        // source selection only; benchmark results and user settings stay intact.
        let degraded = hwdec && crate::hardware::h264_degraded(device);
        let hwdec_for = |name| hwdec && (name != Codec::H264 || !degraded);
        let fallback_limit = (degraded && crate::hardware::pi3(device)).then_some(VideoLimit {
            height: 720,
            fps: 30.0,
        });
        let ceiling =
            cap(integer(&settings["max_height"])).min(cap(integer(&device["display_height"])));
        let height = ceiling.min(cap(integer(&device["max_height"])));
        let estimate = VideoLimit {
            height: if height == u64::MAX { 480 } else { height },
            fps: device["fps"].as_f64().filter(|n| *n > 0.0).unwrap_or(30.0),
        };
        let software = VideoLimit {
            height: estimate
                .height
                .min(fallback_limit.map_or(480, |limit| limit.height)),
            fps: estimate.fps.min(30.0),
        };
        let rows = device["codecs"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let trials = device["tests"].as_array().into_iter().flatten();
        let passing = trials.filter_map(|row| {
            if row["status"] != "passed" {
                return None;
            }
            Some((
                row["name"].as_str().and_then(codec)?,
                VideoLimit::measured(row, ceiling)?,
                row["hardware"] == true,
            ))
        });
        let tested = device["tested"] == true
            || rows.iter().any(|row| row["status"] == "verified")
            || passing.clone().next().is_some();
        let mut limits = [None; Codec::Hevc as usize + 1];
        let mut failed = [false; Codec::Hevc as usize + 1];
        if !tested || !hwdec_for(Codec::H264) {
            let limit = if hwdec_for(Codec::H264) {
                estimate
            } else {
                software
            };
            limits[Codec::H264 as usize] = Some((limit, Evidence::Fallback));
        }
        for row in rows {
            let Some(name) = row["name"].as_str().and_then(codec) else {
                continue;
            };
            let hardware = row["hardware"] == true;
            let hwdec = hwdec_for(name);
            match row["status"].as_str() {
                Some("verified") => {
                    limits[name as usize] = VideoLimit::measured(row, ceiling).and_then(|limit| {
                        if !hardware || hwdec {
                            Some((limit, Evidence::verified(hardware)))
                        } else if name == Codec::H264 {
                            Some((
                                VideoLimit {
                                    height: software.height.min(limit.height),
                                    fps: software.fps.min(limit.fps),
                                },
                                Evidence::Fallback,
                            ))
                        } else {
                            None
                        }
                    });
                }
                Some("advertised") if !tested && hwdec && name == Codec::H264 && hardware => {
                    limits[name as usize] = Some((estimate, Evidence::AdvertisedHardware));
                }
                Some("failed") => {
                    limits[name as usize] = None;
                    failed[name as usize] = true;
                }
                _ => (),
            }
        }
        let mut policy = Self {
            limits,
            additional: Vec::new(),
            explicit: (settings["mode"] == "video").then_some(estimate),
            display_refresh: device["display_refresh"].as_f64().filter(|n| *n > 0.0),
            fallback_limit,
        };
        // Keep height and frame rate from the same trial. For example, 1080p30
        // and 720p60 are separate limits; neither demonstrates 1080p60.
        for (name, limit, hardware) in passing {
            if !failed[name as usize] && (!hardware || hwdec_for(name)) {
                policy.add_limit(name, limit, Evidence::verified(hardware));
            }
        }
        Some(policy)
    }

    fn add_limit(&mut self, name: Codec, limit: VideoLimit, rank: Evidence) {
        let primary = &mut self.limits[name as usize];
        if primary.is_some_and(|(other, other_rank)| other_rank >= rank && other.covers(limit))
            || self.additional.iter().any(|&(codec, other, other_rank)| {
                codec == name && other_rank >= rank && other.covers(limit)
            })
        {
            return;
        }
        self.additional.retain(|&(codec, other, other_rank)| {
            codec != name || rank < other_rank || !limit.covers(other)
        });
        if primary.is_none_or(|(other, other_rank)| rank >= other_rank && limit.covers(other)) {
            *primary = Some((limit, rank));
        } else {
            self.additional.push((name, limit, rank));
        }
    }

    pub(crate) fn priority(
        &self,
        raw_codec: &str,
        height: u64,
        width: u64,
        fps: f64,
    ) -> Option<u8> {
        // Like the benchmark, allow nominal 60 fps on a 59.94 Hz display.
        if !sdr_profile(raw_codec)
            || self.display_refresh.is_some_and(|hz| fps > hz + 0.11)
            || self
                .fallback_limit
                .is_some_and(|limit| !limit.fits(height, width, fps))
        {
            return None;
        }
        let name = codec(raw_codec)?;
        let evidence = self
            .additional
            .iter()
            .filter_map(|&(other, limit, rank)| (other == name).then_some((limit, rank)))
            .chain(self.limits[name as usize])
            .filter_map(|(limit, rank)| limit.fits(height, width, fps).then_some(rank))
            .max()
            .or_else(|| {
                self.explicit
                    .filter(|limit| limit.fits(height, width, fps))
                    .map(|_| {
                        if name == Codec::H264 {
                            Evidence::Fallback
                        } else {
                            Evidence::Explicit
                        }
                    })
            })?;
        // Prefer a demonstrated high frame rate at HD or better, without
        // replacing useful resolution with a low-resolution high-FPS track.
        let smooth = matches!(
            evidence,
            Evidence::VerifiedHardware | Evidence::VerifiedSoftware
        ) && height >= 720
            && fps > 30.001;
        Some(2 * evidence as u8 + u8::from(smooth))
    }

    pub(crate) fn scene_codec(raw_codec: &str) -> bool {
        codec(raw_codec).is_some() && sdr_profile(raw_codec)
    }

    pub(crate) fn rank(
        raw_codec: &str,
        height: u64,
        width: u64,
        fps: f64,
        priority: u8,
    ) -> VideoRank {
        (
            priority,
            height,
            width,
            (fps * 1000.0) as u32,
            codec(raw_codec) == Some(Codec::H264),
        )
    }

    fn choice(&self, format: &Format) -> Option<(VideoRank, bool, u64)> {
        let width = format.width();
        let priority = self.priority(format.vcodec, format.height, width, format.fps)?;
        Some((
            Self::rank(format.vcodec, format.height, width, format.fps, priority),
            format.kind == Kind::Combined,
            format.bitrate as u64,
        ))
    }
}

#[derive(Clone, Copy)]
enum AudioRole {
    Main,
    Original,
    Dubbed,
    AutoDubbed,
    Descriptive,
    Secondary,
}

impl AudioRole {
    fn tag(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Original => "original",
            Self::Dubbed => "dub",
            Self::AutoDubbed => "auto",
            Self::Descriptive => "description",
            Self::Secondary => "secondary",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Main => "",
            Self::Original => " (original)",
            Self::Dubbed => " (dubbed)",
            Self::AutoDubbed => " (auto-dubbed)",
            Self::Descriptive => " (audio description)",
            Self::Secondary => " (secondary)",
        }
    }
}

struct AudioIdentity<'a> {
    language: Cow<'a, str>,
    role: AudioRole,
    drc: bool,
    name: &'a str,
}

impl<'a> AudioIdentity<'a> {
    fn new(format: &'a Format<'_>) -> Self {
        // Direct YouTube streams encode the actual content type alongside the
        // language. In particular, "English (default)" alone does not identify a dub.
        let tags = format
            .url
            .query_pairs()
            .find_map(|(name, tags)| (name == "xtags").then_some(tags));
        let tag = |name| {
            tags.as_deref()?.split(['&', ':']).find_map(|part| {
                let (key, value) = part.split_once('=')?;
                (key == name).then_some(value)
            })
        };
        let language = format.info["language"].as_str().unwrap_or_default();
        let base_language = language.strip_suffix("-desc").unwrap_or(language);
        let note = format.info["format_note"].as_str().unwrap_or_default();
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
            _ if language.ends_with("-desc")
                || ["descriptive", "audio description"]
                    .into_iter()
                    .any(|marker| lower_name.contains(marker)) =>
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
            _ if lower_name.contains("original") || format.info["language_preference"] == 10 => {
                AudioRole::Original
            }
            _ => AudioRole::Main,
        };
        let drc = tag("drc") == Some("1")
            || format.info["format_id"]
                .as_str()
                .is_some_and(|id| id.split('-').any(|part| part == "drc"));
        let language = match tag("lang").and_then(subtitles::language_tag) {
            Some(lang) if lang != base_language => Cow::Owned(lang.to_owned()),
            _ => Cow::Borrowed(subtitles::language_tag(base_language).unwrap_or("und")),
        };
        let name = [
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
        .map_or(name, |index| name[..index].trim());
        Self {
            language,
            role,
            drc,
            name,
        }
    }

    fn id(&self) -> String {
        let mut id = format!(
            "audio_{}_{}{}",
            self.language,
            self.role.tag(),
            if self.drc { "_drc" } else { "" },
        );
        id.make_ascii_lowercase();
        id
    }

    fn label(&self) -> String {
        let name = super::clean_text(self.name, 96);
        let name: &str = if name.is_empty()
            || matches!(
                name.as_str(),
                "tiny" | "low" | "medium" | "high" | "unknown"
            )
            || name.contains("//")
        {
            if self.language == "und" {
                "Audio"
            } else {
                &self.language
            }
        } else {
            &name
        };
        format!(
            "{name}{}{}",
            self.role.label(),
            if self.drc { " (stable volume)" } else { "" }
        )
    }
}

fn formats(info: &Value) -> &[Value] {
    info["formats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn separate_audio(formats: &[Value]) -> impl Iterator<Item = Format<'_>> {
    formats
        .iter()
        .filter(|f| f["vcodec"] == "none")
        .filter_map(Format::new)
}

#[derive(Default)]
struct AudioCatalog(BTreeMap<String, String>);

impl AudioCatalog {
    fn record(
        &mut self,
        format: &Format,
        requested: Option<&str>,
        preferences: Option<&Value>,
    ) -> Option<(u8, u8)> {
        let track = AudioIdentity::new(format);
        let id = track.id();
        let selected = requested.is_none_or(|requested| requested == id);
        let score = selected.then(|| {
            let priority = preferences
                .and_then(|prefs| super::audio_priority(prefs, &id))
                .unwrap_or(0);
            let default = match track.role {
                AudioRole::Original => 2,
                AudioRole::Main => 1,
                _ => 0,
            };
            (priority, default)
        });
        self.0.entry(id).or_insert_with(|| track.label());
        score
    }

    fn tracks(self, info: &Value, id: &str) -> Value {
        let audio = self
            .0
            .into_iter()
            .map(|(id, label)| json!({"id": id, "label": label}))
            .collect();
        Value::Object(
            [
                ("audio".into(), Value::Array(audio)),
                (
                    "subtitles".into(),
                    Value::Array(subtitles::tracks(info, id)),
                ),
            ]
            .into_iter()
            .collect(),
        )
    }
}

pub(super) fn tracks(info: &Value, id: &str) -> Value {
    let mut catalog = AudioCatalog::default();
    for format in separate_audio(formats(info)) {
        let _ = catalog.record(&format, None, None);
    }
    catalog.tracks(info, id)
}

pub(super) fn requested_audio(settings: &Value) -> Option<&str> {
    settings["audio_track"].as_str().filter(|id| !id.is_empty())
}

fn audio_preferences(settings: &Value) -> Option<&Value> {
    settings.get("audio_preferences").filter(|prefs| {
        requested_audio(settings).is_none() && prefs.as_array().is_some_and(|p| !p.is_empty())
    })
}

pub(super) fn audio_score(settings: &Value, selected: &Value) -> u8 {
    if audio_preferences(settings).is_none() {
        return u8::MAX;
    }
    selected["audio_priority"].as_u64().unwrap_or_default() as u8
}

#[derive(Debug)]
pub(super) struct AudioTrackUnavailable;

impl std::fmt::Display for AudioTrackUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selected YouTube audio track is not available")
    }
}

impl std::error::Error for AudioTrackUnavailable {}

pub(super) fn select(link: &Link, info: &Value, settings: &Value, device: &Value) -> Result<Value> {
    let display = device["display"] == true;
    let live = matches!(
        info["live_status"].as_str(),
        Some("is_live" | "is_upcoming" | "post_live")
    );
    let formats = formats(info);
    let requested = requested_audio(settings);
    let preferences = audio_preferences(settings);
    let mut catalog = AudioCatalog::default();
    let mut audio_options: Vec<_> = separate_audio(formats)
        .filter_map(|f| {
            let (priority, default) = catalog.record(&f, requested, preferences)?;
            Some((f, priority, default))
        })
        .collect();
    ensure!(
        requested.is_none() || !audio_options.is_empty(),
        AudioTrackUnavailable
    );
    let quality = |f: &Format| {
        (
            f.info["language_preference"].as_i64().unwrap_or(-1),
            f.bitrate as u64,
            f.acodec == "opus",
        )
    };
    // Stable sort preserves extractor order when the quality ties.
    audio_options.sort_by_key(|(f, _, default)| std::cmp::Reverse((*default, quality(f))));
    let mut default_audio = audio_options.first();
    let mut default_video = None;
    let mut audio = audio_options
        .iter()
        .rev()
        .max_by_key(|(_, priority, _)| *priority);
    let highest = audio.map_or(0, |(_, score, _)| *score);
    let mut video = None;
    let policy = VideoPolicy::new(settings, device);
    let wants_video = policy.is_some();
    if let Some(policy) = policy {
        let mut best = None;
        for format in formats
            .iter()
            .filter(|f| f["vcodec"] != "none")
            .filter_map(Format::new)
        {
            let Some(quality) = policy.choice(&format) else {
                continue;
            };
            if requested.is_some() && format.kind == Kind::Combined {
                continue;
            }
            let improve = best.is_none_or(|old| (highest, quality) > old);
            let default_improve =
                preferences.is_some() && default_video.is_none_or(|old| quality > old);
            if !improve && !default_improve {
                continue;
            }
            let mut compatible = audio_options
                .iter()
                .filter(|(a, _, _)| compatible_headers(&format, a));
            let (default, partner) = if format.kind == Kind::Video {
                let default = compatible.next();
                let mut partner = default;
                if improve && default.is_some_and(|(_, score, _)| *score < highest) {
                    for candidate in compatible {
                        if partner.is_none_or(|(_, score, _)| candidate.1 > *score) {
                            partner = Some(candidate);
                            if candidate.1 == highest {
                                break;
                            }
                        }
                    }
                }
                (default, partner)
            } else {
                (None, None)
            };
            if default_improve && (format.kind == Kind::Combined || default.is_some()) {
                default_audio = default;
                default_video = Some(quality);
            }
            // Prefer a compatible language pair over muxed video, but never
            // lose video solely because of an automatic preference.
            let rank = (partner.map_or(0, |(_, score, _)| *score), quality);
            if improve
                && (format.kind == Kind::Combined || partner.is_some())
                && best.is_none_or(|old| rank > old)
            {
                audio = partner;
                best = Some(rank);
                video = Some(format);
            }
        }
    }
    if video.is_none() && audio.is_none() {
        if live {
            bail!(
                "YouTube has not provided a compatible direct stream for this live or upcoming item"
            );
        }
        if wants_video {
            bail!("No compatible YouTube video or audio stream is available");
        }
        bail!("No compatible YouTube audio-only stream is available");
    }
    let scene_mode = display && video.is_none() && !live && settings["scenes"] != "artwork";
    let mut boards = Vec::new();
    let mut preview = None;
    if scene_mode {
        boards.extend(
            formats
                .iter()
                .filter_map(|f| storyboard(f, &link.id))
                .take(4),
        );
        // Leave full-sized video out of audio mode; a worker may range-sample this URL instead.
        preview = formats
            .iter()
            .filter(|f| f["acodec"] == "none")
            .filter_map(Format::new)
            .filter(|f| {
                f.kind == Kind::Video && f.height <= 240 && f.width() <= 480 && f.fps <= 30.001
            })
            .min_by_key(|f| (f.height, (f.fps * 1000.0) as u32, f.bitrate as u64));
    }
    let priority = audio.map_or(0, |(_, score, _)| *score);
    let default = if preferences.is_some() {
        default_audio
    } else {
        audio
    };
    let default_is_selected = audio.zip(default).is_some_and(|(a, b)| std::ptr::eq(a, b));
    let mut default_id = if requested.is_none() && !default_is_selected {
        default.map(|(format, _, _)| AudioIdentity::new(format).id())
    } else {
        None
    };
    let audio = audio.map(|(f, _, _)| {
        let mut track = f.track(!live);
        let identity = AudioIdentity::new(f);
        let label = identity.label();
        if label != "Audio" {
            track["audio_label"] = label.into();
        }
        let id = identity.id();
        if requested.is_some()
            || (!default_is_selected && default_id.as_deref() != Some(id.as_str()))
        {
            track["audio_track"] = id.as_str().into();
        }
        if requested.is_none() && default_is_selected {
            default_id = Some(id.clone());
        }
        track["audio_identity"] = id.into();
        track
    });
    let mut media = json!({"item": item(&link.id, info, link.start),
        "video": video.as_ref().map(|f| f.track(!live)),
        "audio": audio,
        "storyboards": boards, "preview_url": preview.as_ref().map(|f| f.url.as_str()),
        "preview_headers": preview.map(|f| headers(&f.info["http_headers"])),
        "reason": if wants_video && video.is_none() { "No compatible video format; playing audio only" } else { "" }});
    media["tracks"] = catalog.tracks(info, &link.id);
    if let Some(id) = default_id {
        media["default_audio_id"] = id.into();
    }
    if preferences.is_some() {
        media["audio_priority"] = priority.into();
    }
    Ok(media)
}

fn storyboard(format: &Value, id: &str) -> Option<Value> {
    if format["protocol"] != "mhtml" {
        return None;
    }
    let width = integer(&format["width"]);
    let height = integer(&format["height"]);
    let rows = integer(&format["rows"]);
    let columns = integer(&format["columns"]);
    let rate = positive(&format["fps"]);
    if width == 0
        || height == 0
        || rows == 0
        || columns == 0
        || rate == 0.0
        || rate > 60.0
        || width.saturating_mul(columns) > 3072
        || height.saturating_mul(rows) > 3072
        || rows.saturating_mul(columns) > 400
    {
        return None;
    }
    let sheets = format["fragments"].as_array()?;
    if sheets.is_empty()
        || sheets.len() > 1024
        || sheets.iter().any(|sheet| {
            positive(&sheet["duration"]) == 0.0
                || !sheet["url"]
                    .as_str()
                    .is_some_and(|url| network::image_url(url, id, true))
        })
    {
        return None;
    }
    Some(
        json!({"format_id": format["format_id"], "url": format["url"].as_str().filter(|url| network::image_url(url,id,true)),
        "protocol":"mhtml", "ext":"mhtml", "width":width, "height":height, "fps":rate,
        "rows":rows, "columns":columns, "fragments":sheets}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_requires_a_readable_range_and_distinguishes_rate_limits() {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::CONTENT_RANGE, "bytes 0-0/12345".parse().unwrap());
        check_range(StatusCode::PARTIAL_CONTENT, &headers).unwrap();

        // A Content-Range alone cannot make an error page playable.
        for status in [StatusCode::FORBIDDEN, StatusCode::OK] {
            let error = check_range(status, &headers).unwrap_err();
            assert!(error.is::<Unplayable>(), "{error}");
            assert!(error.to_string().contains(status.as_str()), "{error}");
        }
        let error = check_range(StatusCode::TOO_MANY_REQUESTS, &headers).unwrap_err();
        assert!(error.is::<Terminal>(), "{error}");
        assert!(error.to_string().contains("rate-limiting"), "{error}");

        headers.insert(header::CONTENT_RANGE, "bytes 1-1/12345".parse().unwrap());
        assert!(
            check_range(StatusCode::PARTIAL_CONTENT, &headers)
                .unwrap_err()
                .is::<Unplayable>()
        );
    }

    fn example() -> (Link, Value, Value) {
        let link = super::super::parse_link("https://youtu.be/abcdefghijk?t=24", false).unwrap();
        let format = |id, video, audio, height, fps, size| {
            json!({"format_id":id,"vcodec":video,"acodec":audio,
            "url":"https://rr1.googlevideo.com/videoplayback?expire=300&sig=private", "height":height, "fps":fps,
            "protocol":"https", "filesize":size,"filesize_approx":123456,
            "http_headers":{"User-Agent":"LineUp fixture","Cookie":"private","Host":"localhost","X-Injected":"x\r\ny"}})
        };
        let info = json!({"title":"Synthetic video", "formats":[
            format("140", "none", "mp4a.40.2", 0, 0, 0),
            format("136", "avc1.4d401f", "none", 720, 30, 12000),
            format("299", "avc1.64002a", "none", 720, 60, 20000),
            format("18", "avc1.42001e", "mp4a.40.2", 360, 30, 6000),
            format("243", "vp9", "none", 480, 30, 4000),
            format("160", "avc1.4d400c", "none", 144, 24, 2000),
            {"format_id":"sb0","protocol":"mhtml","width":100,"height":56,"columns":4,"rows":3,"fps":0.5,
                "fragments":[{"url":"https://i.ytimg.com/sb/abcdefghijk/one.jpg","duration":24.0}]}
        ]});
        let device = json!({"display":true,"recommended":"video","max_height":720,"fps":30,
            "codecs":[{"name":"h264","hardware":true,"status":"advertised"},
                {"name":"vp9","hardware":true,"status":"advertised"}]});
        (link, info, device)
    }

    #[test]
    fn selects_rate_limited_separate_video_and_exact_size_with_safe_headers() {
        let (link, info, device) = example();
        let output = select(&link, &info, &json!({"mode":"auto"}), &device).unwrap();
        assert_eq!(output["video"]["format"], "136");
        assert_eq!(output["video"]["size"], 12000);
        assert_eq!(output["audio"]["format"], "140");
        assert_eq!(output["audio"]["size"], 0);
        assert_eq!(
            output["audio"]["headers"],
            json!({"User-Agent":"LineUp fixture"})
        );
        assert_eq!(output["item"]["start"], 24.0);
        assert!(output["preview_url"].is_null());
        let capped = select(
            &link,
            &info,
            &json!({"mode":"video","max_height":480}),
            &device,
        )
        .unwrap();
        assert_eq!(capped["video"]["format"], "18");
        assert!(capped["audio"].is_null());
    }

    #[test]
    fn selects_measured_tracks_without_borrowing_another_codecs_limits() {
        let (link, mut info, _) = example();
        let formats = info["formats"].as_array_mut().unwrap();
        let mut above = formats[1].clone();
        above["format_id"] = json!("tall-h264");
        above["height"] = json!(1080);
        formats.push(above.clone());
        above["format_id"] = json!("tall-hevc");
        above["vcodec"] = json!("hvc1.1.6.L120.B0");
        above["fps"] = json!(60);
        formats.push(above);
        let mut device = json!({
            "display":true, "recommended":"video", "tested":true, "max_height":1080, "fps":60,
            "codecs":[{"name":"h264","status":"verified","hardware":true,"height":720,"fps":30},
                {"name":"hevc","status":"verified","hardware":false,"height":1080,"fps":60}],
        });
        let auto = json!({"mode":"auto"});
        let chosen = |info: &Value, settings: &Value, device: &Value| {
            select(&link, info, settings, device).unwrap()
        };
        assert_eq!(chosen(&info, &auto, &device)["video"]["format"], "136");

        device["codecs"][1]["hardware"] = json!(true);
        assert_eq!(
            chosen(&info, &auto, &device)["video"]["format"],
            "tall-hevc"
        );
        assert_eq!(
            chosen(&info, &json!({"mode":"auto","max_height":720}), &device)["video"]["format"],
            "136"
        );
        assert_eq!(
            chosen(&info, &json!({"mode":"auto","hwdec":false}), &device)["video"]["format"],
            "18"
        );
        assert_eq!(
            chosen(&info, &json!({"mode":"video","hwdec":false}), &device)["video"]["format"],
            "tall-h264"
        );

        device["fps"] = json!(30);
        device["codecs"][0]["fps"] = json!(60);
        device["codecs"][1]["fps"] = json!(30);
        assert_eq!(chosen(&info, &auto, &device)["video"]["format"], "299");
    }

    #[test]
    fn selects_only_demonstrated_height_and_frame_rate_pairs() {
        let (link, mut info, _) = example();
        let formats = info["formats"].as_array_mut().unwrap();
        let mut full_hd = formats[1].clone();
        full_hd["format_id"] = json!("1080p30");
        full_hd["height"] = json!(1080);
        full_hd["width"] = json!(1920);
        formats.push(full_hd.clone());
        full_hd["format_id"] = json!("1080p60");
        full_hd["fps"] = json!(60);
        formats.push(full_hd);
        let mut device = json!({
            "display":true, "display_height":1080, "display_refresh":59.94,
            "recommended":"video", "tested":true, "max_height":1080, "fps":30,
            "codecs":[{"name":"h264","status":"verified","hardware":true,"height":1080,"fps":30}],
            "tests":[
                {"name":"h264","status":"passed","hardware":true,"height":1080,"fps":30},
                {"name":"h264","status":"failed","hardware":true,"height":720,"fps":60},
                {"name":"h264","status":"failed","hardware":true,"height":1080,"fps":60},
            ],
        });
        let auto = json!({"mode":"auto"});
        let chosen = |info: &Value, settings: &Value, device: &Value| {
            select(&link, info, settings, device).unwrap()["video"]["format"].clone()
        };

        assert_eq!(chosen(&info, &auto, &device), "1080p30");
        device["tests"][1]["status"] = json!("passed");
        assert_eq!(chosen(&info, &auto, &device), "299");
        assert_eq!(chosen(&info, &json!({"hwdec":false}), &device), "18");

        let mut normal = info.clone();
        normal["formats"]
            .as_array_mut()
            .unwrap()
            .retain(|format| positive(&format["fps"]) <= 30.0);
        assert_eq!(chosen(&normal, &auto, &device), "1080p30");

        device["tests"][2]["status"] = json!("passed");
        assert_eq!(chosen(&info, &auto, &device), "1080p60");
        assert_eq!(chosen(&info, &json!({"max_height":720}), &device), "299");
        device["display_height"] = json!(720);
        assert_eq!(chosen(&info, &auto, &device), "299");
        device["display_refresh"] = json!(50);
        assert_eq!(chosen(&info, &auto, &device), "136");
    }

    #[test]
    fn degraded_pi3_selects_720p30_or_lower_without_losing_audio() {
        let (link, mut info, _) = example();
        let formats = info["formats"].as_array_mut().unwrap();
        let mut full_hd = formats[2].clone();
        full_hd["format_id"] = json!("1080p60");
        full_hd["width"] = json!(1920);
        full_hd["height"] = json!(1080);
        formats.push(full_hd);
        let mut device = json!({
            "model":"Raspberry Pi 3 Model B", "display":true, "display_height":1080,
            "recommended":"video", "tested":true, "max_height":1080, "fps":60,
            "codecs":[{"name":"h264","status":"verified","hardware":true,"height":1080,"fps":60}],
            "tests":[{"name":"h264","status":"passed","hardware":true,"height":1080,"fps":60}]
        });
        let choose =
            |settings: &Value, device: &Value| select(&link, &info, settings, device).unwrap();
        let auto = json!({"mode":"auto"});
        let software = json!({"mode":"auto","hwdec":false});
        assert_eq!(choose(&auto, &device)["video"]["format"], "1080p60");
        let explicit_software = choose(&software, &device);

        crate::hardware::mark_h264_degraded(&mut device);
        for mode in ["auto", "video"] {
            let selected = choose(&json!({"mode":mode}), &device);
            assert_eq!(selected["video"]["format"], "136");
            assert_eq!(selected["audio"]["format"], "140");
        }
        assert_eq!(
            choose(&json!({"max_height":480}), &device)["video"]["format"],
            "18"
        );
        let after = choose(&software, &device);
        assert_eq!(after["video"], explicit_software["video"]);
        assert_eq!(after["audio"], explicit_software["audio"]);
        assert_eq!(device["tests"][0]["fps"], 60);
        assert_eq!(device["codecs"][0]["height"], 1080);
    }

    #[test]
    fn failure_is_not_acceleration_and_measured_software_is_playable() {
        let (link, mut info, _) = example();
        let formats = info["formats"].as_array_mut().unwrap();
        formats[4]["height"] = json!(1080);
        let device = json!({
            "display":true, "recommended":"video", "tested":true, "max_height":1080, "fps":30,
            "codecs":[{"name":"h264","status":"failed","hardware":true},
                {"name":"vp9","status":"verified","hardware":false,"height":1080,"fps":30}],
        });
        for hwdec in [true, false] {
            let auto = json!({"mode":"auto","hwdec":hwdec});
            let output = select(&link, &info, &auto, &device).unwrap();
            assert_eq!(output["video"]["format"], "243");
        }
        let capped = json!({"mode":"auto","max_height":720});
        assert!(select(&link, &info, &capped, &device).unwrap()["video"].is_null());
        let explicit = json!({"mode":"video","max_height":720});
        let output = select(&link, &info, &explicit, &device).unwrap();
        assert_eq!(output["video"]["format"], "136");
    }

    #[test]
    fn strict_and_headless_audio_never_select_visual_media() {
        let (link, info, mut device) = example();
        let scenes = select(&link, &info, &json!({"mode":"audio"}), &device).unwrap();
        assert_eq!(scenes["storyboards"][0]["fragments"][0]["duration"], 24.0);
        assert!(scenes["preview_url"].is_string());
        for settings in [
            json!({"mode":"audio", "scenes":"artwork"}),
            json!({"mode":"video"}),
        ] {
            if settings["mode"] == "video" {
                device["display"] = json!(false);
            }
            let audio = select(&link, &info, &settings, &device).unwrap();
            assert_eq!(audio["audio"]["format"], "140");
            assert!(audio["video"].is_null() && audio["preview_url"].is_null());
            assert_eq!(audio["storyboards"], json!([]));
        }
    }

    #[test]
    fn picks_compatible_audio_for_separate_tracks() {
        let (link, mut info, device) = example();
        let audio = info["formats"][0].clone();
        info["formats"][0]["abr"] = json!(160);
        info["formats"][0]["http_headers"]["User-Agent"] = json!("Different client");
        info["formats"].as_array_mut().unwrap().push(audio);
        let output = select(&link, &info, &json!({}), &device).unwrap();
        assert_eq!(output["video"]["format"], "136");
        assert_eq!(output["audio"]["headers"]["User-Agent"], "LineUp fixture");
    }

    #[test]
    fn explicit_audio_distinguishes_dubs_description_and_stable_volume_without_changing_default() {
        let (link, mut info, device) = example();
        let formats = info["formats"].as_array_mut().unwrap();
        let mut audio = formats[0].clone();
        let mut add = |id, language, note, preference, xtags| {
            audio["format_id"] = json!(id);
            audio["language"] = json!(language);
            audio["format_note"] = json!(note);
            audio["language_preference"] = json!(preference);
            audio["url"] = json!(format!(
                "https://rr1.googlevideo.com/videoplayback?xtags={xtags}"
            ));
            formats.push(audio.clone());
        };
        add(
            "140-0",
            "en-US",
            "English (US) original (default), medium",
            10,
            "acont%3Doriginal%26lang%3Den-US",
        );
        add(
            "251-0",
            "en-US",
            "English (US), medium",
            10,
            "acont%3Doriginal%26lang%3Den-US",
        );
        add(
            "140-1",
            "en-US",
            "English (US) (default), medium",
            5,
            "acont%3Ddubbed-auto%3Alang%3Den-US",
        );
        add(
            "140-2",
            "en-US",
            "English (US), medium",
            -1,
            "acont%3Ddubbed%3Alang%3Den-US",
        );
        add(
            "140-3",
            "en-US-desc",
            "English (US) - descriptive, medium",
            -10,
            "",
        );
        add(
            "140-drc-1",
            "en-US",
            "English (US) (default), medium, DRC",
            5,
            "acont%3Ddubbed-auto%26lang%3Den-US%26drc%3D1",
        );
        add(
            "140-4",
            "en-GB",
            "English (UK), medium",
            -1,
            "acont%3Ddubbed-auto%3Alang%3Den-GB",
        );

        let default = select(&link, &info, &json!({"audio_track":""}), &device).unwrap();
        assert_eq!(default["audio"]["format"], "140-0");
        assert_eq!(default["audio"]["audio_label"], "English (US) (original)");
        assert_eq!(default["audio"]["audio_identity"], "audio_en-us_original");
        assert!(default["audio"].get("audio_track").is_none());
        let catalog = &default["tracks"]["audio"];
        assert_eq!(
            catalog
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["id"] == "audio_en-us_original")
                .count(),
            1
        );
        assert!(
            catalog.as_array().unwrap().iter().any(|row| row
                == &json!({"id":"audio_en-us_original", "label":"English (US) (original)"}))
        );
        assert!(catalog.as_array().unwrap().iter().any(|row| row
            == &json!({
                "id": "audio_en-us_auto", "label": "English (US) (auto-dubbed)"
            })));
        for (id, format) in [
            ("audio_en-us_auto", "140-1"),
            ("audio_en-us_dub", "140-2"),
            ("audio_en-us_description", "140-3"),
            ("audio_en-us_auto_drc", "140-drc-1"),
            ("audio_en-gb_auto", "140-4"),
        ] {
            let selected = select(&link, &info, &json!({"audio_track":id}), &device).unwrap();
            assert_eq!(selected["video"]["format"], "136");
            assert_eq!(selected["audio"]["format"], format);
            assert_eq!(selected["audio"]["audio_track"], id);
        }
        let failure = select(
            &link,
            &info,
            &json!({"audio_track":"audio_de_dub"}),
            &device,
        )
        .unwrap_err();
        assert!(failure.is::<AudioTrackUnavailable>());
    }

    #[test]
    fn automatic_audio_preserves_video_default_cache_keys_and_explicit_overrides() {
        let (link, mut info, device) = example();
        let original = &mut info["formats"][0];
        original["language"] = json!("de");
        original["language_preference"] = json!(10);
        let mut dub = original.clone();
        dub["format_id"] = json!("140-1");
        dub["language"] = json!("fr-FR");
        dub["format_note"] = json!("Français - auto-dubbed");
        dub["language_preference"] = json!(-1);
        info["formats"].as_array_mut().unwrap().push(dub);
        let mut settings = json!({"audio_preferences":["audio_fr_dub"]});
        let selected = select(&link, &info, &settings, &device).unwrap();
        assert_eq!(selected["video"]["format"], "136");
        assert_eq!(selected["audio"]["format"], "140-1");
        assert_eq!(selected["audio"]["audio_track"], "audio_fr-fr_auto");
        assert_eq!(selected["default_audio_id"], "audio_de_original");

        settings["audio_track"] = json!("audio_de_original");
        let explicit = select(&link, &info, &settings, &device).unwrap();
        assert_eq!(explicit["audio"]["format"], "140");
        settings["audio_track"] = Value::Null;
        settings["audio_preferences"] = json!(["audio_en_dub"]);
        let fallback = select(&link, &info, &settings, &device).unwrap();
        assert_eq!(fallback["audio"]["format"], "140");
        assert!(fallback["audio"].get("audio_track").is_none());

        let dub = info["formats"].as_array_mut().unwrap().last_mut().unwrap();
        dub["http_headers"]["User-Agent"] = json!("Different client");
        settings["audio_preferences"] = json!(["audio_fr-fr_auto"]);
        let incompatible = select(&link, &info, &settings, &device).unwrap();
        assert_eq!(incompatible["video"]["format"], "136");
        assert_eq!(incompatible["audio"]["format"], "140");
    }

    #[test]
    fn unrelated_preferences_do_not_change_playable_video_or_default_cache_identity() {
        let (link, mut info, device) = example();
        let formats = info["formats"].as_array_mut().unwrap();
        formats[0]["language"] = json!("en");
        formats[0]["language_preference"] = json!(5);
        let mut original = formats[0].clone();
        original["format_id"] = json!("140-original");
        original["language"] = json!("de");
        original["language_preference"] = json!(10);
        original["http_headers"]["User-Agent"] = json!("Audio-only client");
        formats.push(original);
        let selected = select(
            &link,
            &info,
            &json!({"audio_preferences":["audio_fr_dub"]}),
            &device,
        )
        .unwrap();
        assert_eq!(selected["video"]["format"], "136");
        assert_eq!(selected["audio"]["format"], "140");
        assert_eq!(selected["audio"]["audio_identity"], "audio_en_main");
        assert!(selected["audio"].get("audio_track").is_none());
    }

    #[test]
    fn explicit_audio_never_falls_back_to_muxed_or_to_a_header_compatible_wrong_track() {
        let (link, mut info, device) = example();
        let mut dub = info["formats"][0].clone();
        dub["format_id"] = json!("140-1");
        dub["language"] = json!("fr");
        dub["format_note"] = json!("Français - auto-dubbed, medium");
        dub["http_headers"]["User-Agent"] = json!("Another YouTube client");
        info["formats"].as_array_mut().unwrap().push(dub);
        let settings = json!({"audio_track":"audio_fr_auto"});
        let preferred = select(&link, &info, &settings, &device).unwrap();
        assert!(preferred["video"].is_null());
        assert_eq!(preferred["audio"]["format"], "140-1");
        assert_eq!(preferred["audio"]["audio_track"], "audio_fr_auto");
        assert_eq!(
            select(&link, &info, &json!({}), &device).unwrap()["video"]["format"],
            "136"
        );
    }

    #[test]
    fn does_not_use_combined_or_untrusted_urls_to_satisfy_audio_only() {
        let (link, mut info, device) = example();
        info["formats"][0]["url"] = json!("https://127.0.0.1/videoplayback");
        assert!(select(&link, &info, &json!({"mode":"audio"}), &device).is_err());
        let video = select(&link, &info, &json!({"mode":"auto"}), &device).unwrap();
        assert_eq!(video["video"]["format"], "18");
        assert!(video["audio"].is_null());
    }
}

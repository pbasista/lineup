use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::{Failure, Worker, budget_ms, elapsed_ms};
use crate::youtube::policy::{self, AudioIdentity, AudioRole, CaptionKind, Codec, TextStyle};

const TEXT: TextStyle = TextStyle::SingleLine;
const DIMENSIONS: [(f64, f64); 7] = [
    (426., 240.),
    (640., 360.),
    (854., 480.),
    (1280., 720.),
    (1920., 1080.),
    (2560., 1440.),
    (3840., 2160.),
];
const FAMILIES: [&str; 7] = ["vp9", "vp9-10", "hevc", "hevc-10", "av1", "av1-10", "avc"];

pub(super) fn n(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default()
}
fn s(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}
fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn https_on(input: &str, domain: &str, limit: usize) -> Option<Url> {
    if input.len() > limit || input.contains(['\n', '\r', '\0', '\\']) {
        return None;
    }
    let authority = input.get(8..)?.split(['/', '?', '#']).next()?;
    if !input.get(..8)?.eq_ignore_ascii_case("https://") || authority.contains('@') {
        return None;
    }
    let url = Url::parse(input).ok()?;
    let host = url.host_str()?;
    let raw_host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    (raw_host.eq_ignore_ascii_case(host)
        && url.port().is_none()
        && (host == domain || host.strip_suffix(domain).is_some_and(|p| p.ends_with('.'))))
    .then_some(url)
}

fn image(input: &str, domain: &str) -> Option<Url> {
    let url = https_on(input, domain, 512)?;
    (url.fragment().is_none()
        && !input.chars().any(char::is_whitespace)
        && !input[8..].split(['/', '?', '#']).next()?.contains(':'))
    .then_some(url)
}

fn artwork(input: &str, id: &str) -> bool {
    image(input, "i.ytimg.com").is_some_and(|url| {
        let mut path = url.path().split('/').skip(1);
        url.host_str() == Some("i.ytimg.com")
            && matches!(path.next(), Some("vi" | "vi_webp"))
            && path.next() == Some(id)
            && path.next().is_some_and(|part| !part.is_empty())
            && path.next().is_none()
    })
}

pub(super) fn metadata(id: &str, info: &Value) -> Value {
    policy::video_metadata(id, info, TEXT, artwork)
}

fn direct(format: &Value) -> Option<Url> {
    policy::https_format(format)?;
    if !matches!(format["ext"].as_str(), Some("mp4" | "m4a" | "webm"))
        || format["fragments"]
            .as_array()
            .is_some_and(|f| !f.is_empty())
        || format["is_from_start"] == true
        || s(&format["format_note"]).contains("DAMAGED")
    {
        return None;
    }
    https_on(format["url"].as_str()?, "googlevideo.com", 16384)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Video,
    Audio,
    Inspect,
}

#[derive(Default)]
pub(super) struct Caps<'a> {
    raw: Option<&'a Value>,
    limit: f64,
    prefer_fps: bool,
}

#[derive(Clone, Copy, Default)]
struct QualityTarget {
    hdr: bool,
    edges: (f64, f64),
    fps: f64,
}

impl QualityTarget {
    fn new(hdr: bool, tier: usize, fps: f64) -> Self {
        let edges = tier.checked_sub(1).map_or((0., 0.), |i| DIMENSIONS[i]);
        Self { hdr, edges, fps }
    }
}

impl<'a> Caps<'a> {
    pub(super) fn new(request: &'a Value) -> Self {
        let raw = request.get("caps").filter(|caps| !caps.is_null());
        let requested = n(&request["maxHeight"]);
        let limit = if requested > 0. {
            requested
        } else {
            raw.map_or(0., |caps| n(&caps["maxHeight"]))
        };
        Self {
            raw,
            limit,
            prefer_fps: request["prefer_fps"] == true,
        }
    }

    fn fps(&self, family: usize, tier: usize) -> f64 {
        self.raw.map_or_else(
            || {
                if family < 4 || (family == 6 && tier < 5) {
                    60.
                } else {
                    0.
                }
            },
            |raw| n(&raw[FAMILIES[family]][tier]),
        )
    }

    fn hdr(&self, hdr: &str) -> bool {
        self.raw.is_none_or(|raw| raw[hdr] == true)
    }

    fn audio(&self, format: &Value) -> Option<&'static str> {
        let name = s(&format["acodec"]);
        let codec = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            policy::audio_codec(&name.to_ascii_lowercase())?
        } else {
            policy::audio_codec(name)?
        };
        self.raw
            .and_then(|raw| raw.get("audio"))
            .is_none_or(|audio| array(audio).iter().any(|item| item == codec))
            .then_some(codec)
    }

    fn target(&self, offered_rate: Option<f64>) -> QualityTarget {
        let max_tier = DIMENSIONS
            .iter()
            .rposition(|&(_, short)| self.limit <= 0. || self.limit >= short)
            .unwrap_or_default();
        let hdr_supported = self.hdr("hdr10") || self.hdr("hlg");
        let mut best = None;
        // Decoder limits are not an inventory. YouTube's regular AVC ladder
        // tops out at 1080p; HEVC is only a quality signal when actually offered.
        for family in [0, 1, 4, 5, 6] {
            let hdr = hdr_supported && matches!(family, 1 | 5);
            let ceiling = if family == 6 { max_tier.min(4) } else { max_tier };
            for device_tier in (0..DIMENSIONS.len()).rev() {
                let tier = device_tier.min(ceiling);
                if best.is_some_and(|(best_hdr, best_tier, _)| (hdr, tier) < (best_hdr, best_tier)) {
                    break;
                }
                let fps = self.fps(family, device_tier);
                // Don't assume a 24/30 fps upload has a faster rendition.
                if fps > 0.
                    && offered_rate.is_none_or(|rate| nominal_fps(fps) + 0.001 >= rate)
                {
                    let candidate = (hdr, tier, fps);
                    if best.is_none_or(|old| candidate > old) {
                        best = Some(candidate);
                    }
                }
            }
        }
        best.map_or_else(QualityTarget::default, |(hdr, tier, fps)| {
            QualityTarget::new(hdr, tier, fps)
        })
    }
}

fn video_class(format: &Value) -> Option<(usize, &'static str)> {
    let name = s(&format["vcodec"]);
    let lower;
    let name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = name.to_ascii_lowercase();
        &lower
    } else {
        name
    };
    let mut parts = name.split('.');
    let kind = parts.next()?;
    let profile = parts.next().unwrap_or_default();
    let depth = parts.nth(1).unwrap_or_default();
    let (family, high_depth) = match Codec::read(name)? {
        Codec::Vp9 if !matches!(profile, "1" | "01" | "3" | "03") && depth != "12" => {
            (0, matches!(profile, "2" | "02"))
        }
        Codec::Hevc => (2, profile == "2"),
        Codec::Av1 if depth != "12" => (4, depth == "10"),
        Codec::H264 if !matches!(profile.as_bytes().get(..2), Some(b"6e" | b"7a" | b"f4")) => {
            return Some((6, ""));
        }
        _ => return None,
    };
    let transfer = match kind {
        "vp09" => parts.nth(2),
        "av01" => parts.nth(3),
        _ => None,
    }
    .unwrap_or_default();
    let hdr = match transfer {
        "18" => "hlg",
        "16" => "hdr10",
        "" | "00" | "02" => {
            let note = s(&format["format_note"]);
            let words = || note.split(|ch: char| !ch.is_alphanumeric() && ch != '_');
            if words().any(|word| word.eq_ignore_ascii_case("HLG"))
                || format["dynamic_range"] == "HLG"
            {
                "hlg"
            } else if words()
                .any(|word| word.eq_ignore_ascii_case("HDR") || word.eq_ignore_ascii_case("HDR10"))
            {
                "hdr10"
            } else {
                ""
            }
        }
        _ => "",
    };
    Some((family + usize::from(high_depth || !hdr.is_empty()), hdr))
}

type Score = [f64; 7];

type VideoQuality = [f64; 3];

fn video_quality(score: &Score) -> VideoQuality {
    [score[0], score[1], score[2]]
}

fn record_quality(best: &mut VideoQuality, score: &Score) {
    let quality = video_quality(score);
    if quality > *best {
        *best = quality;
    }
}

pub(crate) fn nominal_fps(fps: f64) -> f64 {
    let nominal = fps.round();
    // The fractional NTSC rate may itself be reported rounded to 2 decimals.
    if (fps - nominal * 1000. / 1001.).abs() <= 0.005 {
        nominal
    } else {
        fps
    }
}

fn video_score(format: &Value, caps: &Caps<'_>) -> Option<Score> {
    let (family, hdr) = video_class(format)?;
    if !hdr.is_empty() && !caps.hdr(hdr) {
        return None;
    }
    let (width, height) = (n(&format["width"]), n(&format["height"]));
    if width <= 0.
        || height <= 0.
        || (caps.limit > 0. && (height > caps.limit || width > 2. * caps.limit))
    {
        return None;
    }
    let fps = n(&format["fps"]);
    let fps = if fps == 0. { 30. } else { fps };
    DIMENSIONS
        .iter()
        .enumerate()
        .any(|(i, &(long, short))| {
            width.max(height) <= long
                && width.min(height) <= short
                && caps.fps(family, i) + 0.001 >= fps
        })
        .then(|| {
            [
                if caps.prefer_fps {
                    nominal_fps(fps)
                } else {
                    0.
                },
                f64::from(u8::from(!hdr.is_empty())),
                width * height,
                if caps.prefer_fps { 0. } else { fps },
                (4 - family / 2) as f64,
                n(&format["source_preference"]),
                n(&format["tbr"]),
            ]
        })
}

fn audio_score(format: &Value, codec: &str, identity: &AudioIdentity<'_>, priority: u8) -> Score {
    let abr = n(&format["abr"]);
    [
        f64::from(priority),
        f64::from(identity.role.default_rank()),
        format["language_preference"].as_f64().unwrap_or(-1.),
        f64::from(u8::from(!identity.drc)),
        f64::from(u8::from(n(&format["audio_channels"]) <= 2.)),
        match codec {
            "aac" => 3.,
            "opus" => 2.,
            _ => 1.,
        },
        if abr == 0. { n(&format["tbr"]) } else { abr },
    ]
}

fn subtitle_url(input: &str, id: &str) -> Option<Url> {
    let url = https_on(input, "youtube.com", 4096)?;
    (url.fragment().is_none() && policy::timed_text(&url, Some(id), true)).then_some(url)
}

fn captions<'a>(infos: impl IntoIterator<Item = &'a Value>, id: &str) -> Vec<Value> {
    policy::captions(
        infos,
        id,
        TEXT,
        160,
        subtitle_url,
        |kind, tag, lang, label, url| {
            let cache_kind = if kind == CaptionKind::Automatic {
                "automatic"
            } else {
                kind.name()
            };
            json!({"id":format!("sub_{}_{lang}",kind.name()), "language":lang, "label":label,
            "cacheId":format!("{tag}:{cache_kind}"), "url":url, "mime":"text/vtt"})
        },
    )
}

fn storyboard(infos: &[Inventory], id: &str) -> Option<Value> {
    let mut boards: Vec<_> = infos
        .iter()
        .flat_map(|source| array(&source.info["formats"]))
        .filter(|f| f["protocol"] == "mhtml")
        .collect();
    boards.sort_by_key(|row| std::cmp::Reverse(row["width"].as_u64().unwrap_or_default()));
    boards.into_iter().find_map(|f| {
        let (width, height, cols, rows) = (
            f["width"].as_u64()?,
            f["height"].as_u64()?,
            f["columns"].as_u64()?,
            f["rows"].as_u64()?,
        );
        if [width, height, cols, rows].contains(&0)
            || width > 320
            || width.saturating_mul(cols) > 3072
            || height.saturating_mul(rows) > 3072
            || cols.saturating_mul(rows) > 400
        {
            return None;
        }
        let sheets = array(&f["fragments"]);
        if sheets.is_empty() || sheets.len() > 1024 {
            return None;
        }
        let mut fragments = Vec::with_capacity(sheets.len());
        for sheet in sheets {
            let raw = sheet["url"].as_str()?;
            let url = image(raw, "ytimg.com")?;
            let path = url
                .path()
                .strip_prefix("/sb/")?
                .strip_prefix(id)?
                .strip_prefix('/')?;
            if path.is_empty() || path.ends_with('/') || n(&sheet["duration"]) <= 0. {
                return None;
            }
            fragments.push(json!({"url":raw,"duration":sheet["duration"]}));
        }
        Some(json!({"width":width,"height":height,"cols":cols,"rows":rows,"fragments":fragments}))
    })
}

fn cache_id(format: &Value, kind: &str) -> String {
    let url = Url::parse(s(&format["url"])).expect("selected direct stream URL");
    let field = |key| {
        url.query_pairs()
            .find_map(|(name, val)| (name == key && !val.is_empty()).then_some(val))
    };
    let tags = field("xtags");
    let mut tags: Vec<_> = tags.as_deref().unwrap_or_default().split(':').collect();
    tags.sort_unstable();
    let itag = field("itag").map_or_else(
        || format["format_id"].clone(),
        |tag| Value::from(tag.into_owned()),
    );
    let size = if n(&format["filesize"]) != 0. {
        format["filesize"].clone()
    } else {
        field("clen").map_or_else(|| 0.into(), |len| Value::from(len.into_owned()))
    };
    let data = json!([
        itag,
        format[kind],
        format["language"],
        size,
        tags.join("&"),
        s(&format["format_note"]).contains("DRC")
    ])
    .to_string();
    // Python used JSON's ASCII escapes when hashing. Keep installed cache keys valid.
    if data.is_ascii() && !data.contains('\u{7f}') {
        return format!("{:x}", Sha256::digest(data.as_bytes()));
    }
    let mut hash = Sha256::new();
    for ch in data.chars() {
        if ch.is_ascii() && ch != '\u{7f}' {
            hash.update([ch as u8]);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                hash.update(format!("\\u{unit:04x}"));
            }
        }
    }
    format!("{:x}", hash.finalize())
}

fn headers(info: &Value, format: &Value) -> Value {
    let mut headers = serde_json::Map::new();
    for source in [info, format] {
        for (key, value) in policy::allowed_headers(&source["http_headers"], TEXT) {
            headers.insert(key.to_owned(), value.clone());
        }
    }
    headers
        .entry("User-Agent")
        .or_insert_with(|| Value::from("LineUp"));
    Value::Object(headers)
}

#[derive(Clone, Copy)]
struct Candidate {
    source: usize,
    format: usize,
    score: Score,
}
struct Track {
    item: Candidate,
    headers: Value,
}

pub(super) struct Inventory {
    pub(super) profile: &'static str,
    pub(super) info: Value,
}

#[derive(Clone, Copy)]
enum Kind {
    Video,
    Audio,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
        }
    }
    fn budget(self) -> u64 {
        match self {
            Self::Video => 2,
            Self::Audio => 3,
        }
    }
}

pub(super) struct Selection<'a> {
    pub(super) infos: Vec<Inventory>,
    pub(super) requested: Option<&'a str>,
    mode: Mode,
    caps: Caps<'a>,
    target: Option<QualityTarget>,
    preferences: Value,
    audio_tracks: BTreeMap<String, Value>,
    default: Option<(String, Score)>,
    has_dubs: bool,
    offered_fps: f64,
    offered_video: VideoQuality,
    offered_muxed: VideoQuality,
    rejected: HashMap<String, Failure>,
    pub(super) head_failure: Option<Failure>,
    pending_audio: Vec<Candidate>,
    video: Option<Track>,
    audio: Option<Track>,
    muxed: Option<Track>,
}

impl<'a> Selection<'a> {
    pub(super) fn new(
        request: &'a Value,
        caps: Caps<'a>,
        requested: Option<&'a str>,
        preferences: Value,
    ) -> Self {
        let mode = match s(&request["mode"]) {
            "audio" => Mode::Audio,
            "video-only" => Mode::Inspect,
            _ => Mode::Video,
        };
        let target = (!caps.prefer_fps).then(|| caps.target(None));
        let rejected = if request["refresh"] == true {
            array(&request["rejected"])
        } else {
            &[]
        };
        let rejected = rejected
            .iter()
            .take(16)
            .filter_map(Value::as_str)
            .map(|url| {
                (
                    url.to_owned(),
                    Failure::new(
                        "stream-rejected",
                        "unavailable",
                        "YouTube did not issue a replacement for the rejected media stream.",
                    ),
                )
            })
            .collect();
        Self {
            infos: Vec::new(),
            requested,
            mode,
            caps,
            target,
            preferences,
            audio_tracks: BTreeMap::new(),
            default: None,
            has_dubs: false,
            offered_fps: 0.,
            offered_video: VideoQuality::default(),
            offered_muxed: VideoQuality::default(),
            rejected,
            head_failure: None,
            pending_audio: Vec::new(),
            video: None,
            audio: None,
            muxed: None,
        }
    }

    fn format(&self, track: Candidate) -> &Value {
        &self.infos[track.source].info["formats"][track.format]
    }
    pub(super) fn inspect(&self) -> bool {
        self.mode == Mode::Inspect
    }
    pub(super) fn audio_only(&self) -> bool {
        self.mode == Mode::Audio
    }
    pub(super) fn playable(&self) -> bool {
        let (v, a) = self.tracks();
        v.is_some() || a.is_some()
    }
    pub(super) fn target_met(&self) -> bool {
        self.quality_met() && self.audio_met()
    }
    pub(super) fn contains_audio(&self, id: &str) -> bool {
        self.audio_tracks.contains_key(id)
    }
    pub(super) fn names(&self) -> (&'static str, Option<&'static str>) {
        let (video, audio) = self.tracks();
        (
            self.infos[video.or(audio).unwrap().item.source].profile,
            audio.map(|a| self.infos[a.item.source].profile),
        )
    }

    fn audio_rank(&self, track: Option<&Track>) -> u8 {
        track
            .filter(|a| self.format(a.item)["vcodec"] == "none")
            .map_or(0, |a| a.item.score[0] as u8)
    }

    fn tracks(&self) -> (Option<&Track>, Option<&Track>) {
        if self.audio_only() {
            return if self.audio.is_some() {
                (None, self.audio.as_ref())
            } else {
                (self.muxed.as_ref(), None)
            };
        }
        if let Some(video) = self.video.as_ref()
            && (self.audio.is_some() || self.inspect())
            && (self.audio_rank(self.audio.as_ref()) > 0
                || self
                    .muxed
                    .as_ref()
                    .is_none_or(|m| video.item.score >= m.item.score))
        {
            return (Some(video), self.audio.as_ref());
        }
        (self.muxed.as_ref(), None)
    }

    pub(super) fn needs_audio(&self) -> bool {
        self.mode == Mode::Video
            && self.audio.is_none()
            && self.video.as_ref().is_some_and(|v| {
                self.muxed
                    .as_ref()
                    .is_none_or(|m| v.item.score > m.item.score)
            })
    }

    pub(super) fn audio_met(&self) -> bool {
        let (video, audio) = self.tracks();
        let chosen = audio.or(video);
        chosen.is_some()
            && self.audio_rank(chosen)
                >= crate::settings::tracks::audio_target(&self.preferences, self.has_dubs)
    }

    pub(super) fn quality_met(&self) -> bool {
        if self.audio_only() {
            return self.playable();
        }
        let (video, audio) = self.tracks();
        let Some(video) = video else { return false };
        let quality = video_quality(&video.item.score);
        // Keep a chance to replace a rejected, better rendition that YouTube
        // actually advertised, regardless of the speculative codec ceiling.
        if quality < self.offered_video
            || (quality < self.offered_muxed && self.audio_rank(audio) == 0)
        {
            return false;
        }
        let QualityTarget {
            hdr,
            edges: (long, short),
            fps,
        } = self
            .target
            .unwrap_or_else(|| self.caps.target(Some(quality[0])));
        let f = self.format(video.item);
        let (width, height) = (n(&f["width"]), n(&f["height"]));
        (!hdr || video.item.score[1] > 0.)
            && (width.max(height) > long || width.min(height) > short)
            && (self.caps.prefer_fps
                || nominal_fps(video.item.score[3]) + 0.001 >= nominal_fps(fps.min(self.offered_fps)))
    }

    pub(super) fn consider(
        &mut self,
        inventory: Inventory,
        worker: &mut Worker<'_>,
        timing: &mut Value,
        deadline: Instant,
    ) -> Result<Option<Failure>, String> {
        let profile = inventory.profile;
        let source = self.infos.len();
        self.infos.push(inventory);
        self.head_failure = None;
        let mut videos = Vec::new();
        let mut audios = Vec::new();
        let mut muxed = Vec::new();
        let preferences = self
            .preferences
            .as_array()
            .is_some_and(|prefs| !prefs.is_empty());
        let formats = array(&self.infos[source].info["formats"]);
        for (format, f) in formats.iter().enumerate() {
            let Some(url) = direct(f) else { continue };
            if f["acodec"] == "none" {
                if !self.audio_only()
                    && let Some(score) = video_score(f, &self.caps)
                {
                    if !self.caps.prefer_fps {
                        self.offered_fps = self.offered_fps.max(score[3]);
                    }
                    record_quality(&mut self.offered_video, &score);
                    videos.push(Candidate {
                        source,
                        format,
                        score,
                    });
                }
                continue;
            }
            if self.inspect() {
                continue;
            }
            let Some(codec) = self.caps.audio(f) else {
                continue;
            };
            if f["vcodec"] == "none" {
                let identity = AudioIdentity::read(f, &url, TEXT);
                let id = identity.id();
                let priority = crate::settings::tracks::audio_priority(
                    &self.preferences,
                    (&identity.language, identity.role.tag(), identity.drc),
                )
                .unwrap_or_default();
                let score = audio_score(f, codec, &identity, priority);
                self.has_dubs |= matches!(identity.role, AudioRole::Dubbed | AudioRole::AutoDubbed);
                if self
                    .default
                    .as_ref()
                    .is_none_or(|(_, old)| score[1..] > old[1..])
                {
                    self.default = Some((id.clone(), score));
                }
                if self.requested.is_none_or(|want| want == id)
                    && self
                        .audio
                        .as_ref()
                        .is_none_or(|old| preferences && score[0] > old.item.score[0])
                {
                    audios.push(Candidate {
                        source,
                        format,
                        score,
                    });
                }
                if !self.audio_tracks.contains_key(&id) {
                    self.audio_tracks.insert(
                        id.clone(),
                        json!({"id":id,"language":identity.language,"label":identity.label()}),
                    );
                }
            } else if self.requested.is_none() {
                let score = if self.audio_only() {
                    let identity = AudioIdentity::read(f, &url, TEXT);
                    let mut score = audio_score(f, codec, &identity, 0);
                    score[6] = -f["tbr"].as_f64().unwrap_or(f64::INFINITY);
                    score
                } else if let Some(score) = video_score(f, &self.caps) {
                    record_quality(&mut self.offered_muxed, &score);
                    score
                } else {
                    continue;
                };
                muxed.push(Candidate {
                    source,
                    format,
                    score,
                });
            }
        }

        let mut pick = |this: &mut Self, candidates, kind, minimum| {
            this.pick(worker, timing, profile, deadline, candidates, kind, minimum)
        };
        if !videos.is_empty() {
            let minimum = self
                .video
                .iter()
                .chain(self.muxed.iter().filter(|_| !preferences))
                .map(|v| v.item.score)
                .max_by(compare);
            match pick(self, videos, Kind::Video, minimum)? {
                Ok(Some(video)) => self.video = Some(video),
                Err(failure) => return Ok(Some(failure)),
                _ => (),
            }
        }
        self.pending_audio.extend(audios);
        if !self.pending_audio.is_empty() && (self.audio_only() || self.video.is_some()) {
            let pending = std::mem::take(&mut self.pending_audio);
            let minimum = self.audio.as_ref().map(|a| a.item.score);
            match pick(self, pending, Kind::Audio, minimum)? {
                Ok(Some(audio)) => self.audio = Some(audio),
                Err(failure) => return Ok(Some(failure)),
                _ => (),
            }
        }
        if !muxed.is_empty()
            && !(self.audio.is_some()
                && (self.audio_only() || self.audio_rank(self.audio.as_ref()) > 0))
        {
            let minimum = self.tracks().0.map(|track| track.item.score);
            match pick(self, muxed, Kind::Video, minimum)? {
                Ok(Some(muxed)) => self.muxed = Some(muxed),
                Err(failure) => return Ok(Some(failure)),
                _ => (),
            }
        }
        Ok(None)
    }

    fn pick(
        &mut self,
        worker: &mut Worker<'_>,
        timing: &mut Value,
        profile: &str,
        deadline: Instant,
        mut candidates: Vec<Candidate>,
        kind: Kind,
        minimum: Option<Score>,
    ) -> Result<Result<Option<Track>, Failure>, String> {
        let head = format!("{profile}{}Head", kind.name());
        let count = format!("{head}Count");
        let last = format!("{head}Last");
        let time = format!("{profile}HeadMs");
        candidates.sort_by(|a, b| compare(&b.score, &a.score));
        for item in candidates {
            if minimum.is_some_and(|old| item.score <= old) {
                break;
            }
            let f = &self.infos[item.source].info["formats"][item.format];
            let url = s(&f["url"]);
            if let Some(failure) = self.rejected.get(url) {
                self.head_failure = Some(failure.clone());
                continue;
            }
            let attempts = timing[&count].as_u64().unwrap_or_default();
            if attempts >= kind.budget() {
                break;
            }
            let budget = budget_ms(deadline);
            if budget == 0 {
                return Ok(Err(Failure::timeout()));
            }
            timing[&count] = (attempts + 1).into();
            let headers = headers(&self.infos[item.source].info, f);
            let start = Instant::now();
            let result =
                worker(&json!({"op":"verify","url":url,"headers":headers,"budgetMs":budget}))?;
            timing[&time] = (timing[&time].as_u64().unwrap_or_default() + elapsed_ms(start)).into();
            if let Some(status) = result["status"].as_u64() {
                if timing[&head].is_null() {
                    timing[&head] = status.into();
                }
                timing[&last] = status.into();
            }
            let reason = s(&result["reason"]);
            if reason.is_empty() && result["status"].as_u64().is_some() {
                return Ok(Ok(Some(Track { item, headers })));
            }
            let failure = Failure::head(reason, result["status"].as_u64());
            if failure.terminal() || failure.reason == "timeout" {
                return Ok(Err(failure));
            }
            let retry = failure.reason == "stream-rejected";
            if retry {
                self.rejected.insert(url.to_owned(), failure.clone());
            }
            self.head_failure = Some(failure);
            if !retry {
                break;
            }
        }
        Ok(Ok(None))
    }

    pub(super) fn result(&self, id: &str, worker_version: &Value) -> Value {
        let (video, audio) = self.tracks();
        let selected = video.or(audio).expect("playback selected");
        let info = &self.infos[selected.item.source].info;
        let mut result = metadata(id, info);
        let fmt = video.map(|v| self.format(v.item)).unwrap_or(&Value::Null);
        if self.inspect() {
            let describe = |fmt: &Value| {
                let hdr = video_class(fmt).map_or("", |(_, hdr)| hdr);
                json!({"format":fmt["format_id"],"width":n(&fmt["width"]),"height":n(&fmt["height"]),
                    "fps":n(&fmt["fps"]),"codec":fmt["vcodec"],"hdr":if hdr.is_empty() { false.into() } else { Value::from(hdr) },
                    "bytes":n(&fmt["filesize"])})
            };
            result["worker"] = worker_version.clone();
            result["video"] = describe(fmt);
            result["candidates"] = array(&info["formats"])
                .iter()
                .filter(|f| f["acodec"] == "none" && direct(f).is_some())
                .map(describe)
                .collect();
            return result;
        }
        let (codec, hdr) = video_class(fmt).map_or(("", ""), |(family, hdr)| {
            (FAMILIES[family].trim_end_matches("-10"), hdr)
        });
        let audio_format = audio.map(|a| self.format(a.item)).unwrap_or(&Value::Null);
        for (key, value) in
            [
                ("video", s(&fmt["url"]).into()),
                ("audio", s(&audio_format["url"]).into()),
                ("videoFormat", s(&fmt["format_id"]).into()),
                ("audioFormat", s(&audio_format["format_id"]).into()),
                ("width", n(&fmt["width"]).into()),
                ("height", n(&fmt["height"]).into()),
                ("fps", n(&fmt["fps"]).into()),
                ("videoCodec", codec.into()),
                ("hdr", (!hdr.is_empty()).into()),
                ("hdrType", hdr.into()),
                ("headers", selected.headers.clone()),
                ("segments", json!([])),
                (
                    "audio_tracks",
                    Value::Array(self.audio_tracks.values().cloned().collect()),
                ),
                ("audio_track", "".into()),
                ("default_audio_id", "".into()),
                ("audioPriority", self.audio_rank(audio.or(video)).into()),
                (
                    "subtitles",
                    Value::Array(captions(
                        std::iter::once(info).chain(self.infos.iter().filter_map(|src| {
                            (!std::ptr::eq(&src.info, info)).then_some(&src.info)
                        })),
                        id,
                    )),
                ),
            ]
        {
            result[key] = value;
        }
        for source in &self.infos {
            if std::ptr::eq(&source.info, info) {
                continue;
            }
            if let Value::Object(fields) = metadata(id, &source.info) {
                for (key, value) in fields {
                    if result[&key].is_null() || (key == "duration" && n(&result[&key]) == 0.) {
                        result[key] = value;
                    }
                }
            }
        }
        let identity_format = self.format(audio.unwrap_or(selected).item);
        if identity_format["acodec"] != "none"
            && let Some(codec) = self.caps.audio(identity_format)
        {
            let url = Url::parse(s(&identity_format["url"])).expect("selected direct stream URL");
            let identity = AudioIdentity::read(identity_format, &url, TEXT);
            let identity_id = identity.id();
            let label = identity.label();
            let default = self
                .default
                .as_ref()
                .map(|(id, _)| id)
                .filter(|_| {
                    audio.is_some()
                        && (self.requested.is_some()
                            || self
                                .preferences
                                .as_array()
                                .is_some_and(|prefs| !prefs.is_empty()))
                })
                .unwrap_or(&identity_id);
            if self.requested.is_some()
                || (audio.is_some() && self.audio_rank(audio) > 0 && &identity_id != default)
            {
                result["audio_track"] = identity_id.as_str().into();
            }
            result["default_audio_id"] = default.as_str().into();
            result["audio_language"] = identity.language.into_owned().into();
            result["audio_label"] = label.into();
            result["audio_identity"] = identity_id.into();
            result["audioCodec"] = codec.into();
        }
        if let Some(sprites) = storyboard(&self.infos, id) {
            result["storyboard"] = sprites;
        }
        if let Some(video) = video {
            result["videoHeaders"] = video.headers.clone();
            result["videoCacheId"] = cache_id(fmt, "vcodec").into();
        }
        if let Some(audio) = audio {
            result["audioHeaders"] = audio.headers.clone();
            result["audioCacheId"] = cache_id(audio_format, "acodec").into();
        }
        result
    }
}

fn compare(a: &Score, b: &Score) -> Ordering {
    a.partial_cmp(b).unwrap_or(Ordering::Equal)
}

pub(super) fn track_catalog(id: &str, infos: &[Value], caps: &Caps<'_>) -> Value {
    let mut audio = BTreeMap::new();
    for info in infos {
        for f in array(&info["formats"]) {
            if f["vcodec"] != "none" || caps.audio(f).is_none() {
                continue;
            }
            let Some(url) = direct(f) else { continue };
            let track = AudioIdentity::read(f, &url, TEXT);
            let id = track.id();
            if !audio.contains_key(&id) {
                audio.insert(
                    id.clone(),
                    json!({"id":id,"label":track.label(),"language":track.language}),
                );
            }
        }
    }
    json!({"audio_tracks":audio.into_values().collect::<Vec<_>>(),"subtitles":captions(infos,id)})
}

pub(super) const FAST: Duration = Duration::from_secs(8);
pub(super) const FULL: Duration = Duration::from_secs(8);
pub(super) const UPGRADE: Duration = Duration::from_secs(3);

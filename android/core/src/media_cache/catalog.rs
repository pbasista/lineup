use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PREFIX: &str = "lineup:1/";
const PENDING_LIMIT: usize = 128;

pub(super) fn playback_key(id: &str, kind: &str, representation: &str) -> Option<String> {
    if !crate::youtube::video_id(id)
        || !matches!(kind, "video" | "audio" | "caption")
        || !(1..=128).contains(&representation.len())
        || !representation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    let mut key = String::with_capacity(
        PREFIX.len()
            + id.len()
            + kind.len()
            + representation.len()
            + representation.bytes().filter(|&b| b == b':').count() * 2
            + 2,
    );
    key.push_str(PREFIX);
    key.push_str(id);
    key.push('/');
    key.push_str(kind);
    key.push('/');
    // Match Uri.encode for the allowed legacy alphabet; only colons need escaping.
    for b in representation.bytes() {
        if b == b':' {
            key.push_str("%3A");
        } else {
            key.push(char::from(b));
        }
    }
    Some(key)
}

fn representation(key: &str) -> Option<(&str, bool)> {
    let (id, rest) = key.strip_prefix(PREFIX)?.split_once('/')?;
    let (kind, _) = rest.split_once('/')?;
    (crate::youtube::video_id(id) && matches!(kind, "audio" | "video"))
        .then_some((id, kind == "audio"))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Metadata {
    pub(super) height: i64,
    pub(super) fps: i64,
    pub(super) muxed: i64,
}

impl Metadata {
    pub(super) fn new(height: i32, fps: f64, muxed: bool) -> Self {
        Self {
            height: i64::from(height),
            // Java Math.round saturates on overflow and rounds half up.
            fps: if fps.is_finite() {
                (fps * 1000.0).max(0.0).round() as i64
            } else {
                0
            },
            muxed: muxed as i64,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Format {
    bytes: i64,
    container: String,
    video: String,
    audio: String,
    height: i32,
    fps: f64,
}

#[derive(Deserialize)]
pub(super) struct Row {
    key: String,
    bytes: i64,
    height: Option<i32>,
    fps: Option<i64>,
    muxed: bool,
    format: Option<Format>,
}

#[derive(Serialize)]
struct Part {
    key: String,
    format: Arc<Format>,
    #[serde(skip)]
    height: i32,
    #[serde(skip)]
    fps: f64,
}

impl Part {
    fn better_video(&self, other: Option<&Self>) -> bool {
        other.is_none_or(|other| {
            self.height
                .cmp(&other.height)
                .then_with(|| self.fps.total_cmp(&other.fps))
                .then_with(|| self.format.bytes.cmp(&other.format.bytes))
                .then_with(|| other.key.cmp(&self.key))
                .is_gt()
        })
    }
}

#[derive(Default)]
struct Clip {
    picture: Option<Part>,
    sound: Option<Part>,
    muxed: Option<Part>,
    audio_bytes: bool,
}

impl Clip {
    fn recipe(&self, audio_only: bool) -> Option<Recipe<'_>> {
        if !audio_only {
            if let (Some(picture), Some(sound)) = (&self.picture, &self.sound)
                && picture.better_video(self.muxed.as_ref())
            {
                return Some(Recipe {
                    primary: picture,
                    secondary: Some(sound),
                    video: true,
                });
            }
            if let Some(muxed) = &self.muxed {
                return Some(Recipe {
                    primary: muxed,
                    secondary: None,
                    video: true,
                });
            }
        }
        let audio = self.sound.as_ref().or(self.muxed.as_ref())?;
        Some(Recipe {
            primary: audio,
            secondary: None,
            video: false,
        })
    }
}

#[derive(Serialize)]
pub(super) struct Recipe<'a> {
    primary: &'a Part,
    secondary: Option<&'a Part>,
    video: bool,
}

impl Recipe<'_> {
    fn description(&self) -> Download {
        let primary = self.primary;
        Download {
            kind: if self.video { "video" } else { "audio" },
            height: if self.video { primary.height } else { 0 },
            fps: if self.video { primary.fps } else { 0.0 },
            bytes: primary
                .format
                .bytes
                .saturating_add(self.secondary.map_or(0, |p| p.format.bytes)),
            codec: match if self.video {
                &primary.format.video
            } else {
                &primary.format.audio
            }
            .as_str()
            {
                "video/avc" => "h264",
                "video/hevc" => "hevc",
                "video/av01" => "av1",
                "video/x-vnd.on2.vp9" => "vp9",
                "audio/mp4a-latm" => "aac",
                "audio/opus" => "opus",
                "audio/vorbis" => "vorbis",
                _ => "",
            },
        }
    }
}

#[derive(Serialize)]
struct Download {
    kind: &'static str,
    height: i32,
    fps: f64,
    bytes: i64,
    codec: &'static str,
}

#[derive(Serialize)]
pub(super) struct Plan<'a> {
    revision: i64,
    rows: Vec<PlanRow<'a>>,
}

#[derive(Serialize)]
struct PlanRow<'a> {
    key: &'a str,
    examined: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<Metadata>,
}

pub(super) struct Catalogue {
    examined: HashMap<String, Arc<Format>>,
    pending: HashMap<String, (u64, Metadata)>,
    next_pending: u64,
    clips: BTreeMap<String, Clip>,
    seen: i64,
}

impl Default for Catalogue {
    fn default() -> Self {
        Self {
            examined: HashMap::new(),
            pending: HashMap::new(),
            next_pending: 0,
            clips: BTreeMap::new(),
            seen: -1,
        }
    }
}

impl Catalogue {
    pub(super) fn remember(
        &mut self,
        key: String,
        fields: Metadata,
        existing: Metadata,
        cached: bool,
    ) -> bool {
        if cached {
            self.pending.remove(&key);
            return fields != existing;
        }
        if fields == existing {
            return false;
        }
        if let Some((_, entry)) = self.pending.get_mut(&key) {
            *entry = fields;
        } else {
            if self.pending.len() == PENDING_LIMIT
                && let Some(oldest) = self
                    .pending
                    .iter()
                    .min_by_key(|(_, (order, _))| *order)
                    .map(|(key, _)| key.clone())
            {
                self.pending.remove(&oldest);
            }
            self.pending.insert(key, (self.next_pending, fields));
            self.next_pending += 1;
        }
        false
    }

    pub(super) fn removed(&mut self, key: &str) {
        self.examined.remove(key);
    }

    pub(super) fn plan<'a>(
        &mut self,
        revision: i64,
        keys: impl Iterator<Item = &'a str>,
    ) -> Option<Plan<'a>> {
        if revision == self.seen {
            return None;
        }
        Some(Plan {
            revision,
            rows: keys
                .filter(|key| representation(key).is_some())
                .map(|key| PlanRow {
                    key,
                    examined: self.examined.get(key).map_or(0, |f| f.bytes),
                    pending: self.pending.remove(key).map(|(_, m)| m),
                })
                .collect(),
        })
    }

    pub(super) fn rebuild(&mut self, revision: i64, rows: Vec<Row>) -> Value {
        self.seen = revision;
        self.clips.clear();
        let mut previous = std::mem::take(&mut self.examined);
        for row in rows {
            let Some((id, audio)) = representation(&row.key) else {
                continue;
            };
            let clip = self.clips.entry(id.to_owned()).or_default();
            clip.audio_bytes |= audio || row.muxed;
            if row.bytes <= 0 {
                continue;
            }
            let format = match row.format {
                Some(format) => Some(Arc::new(format)),
                None => previous
                    .remove(&row.key)
                    .filter(|format| format.bytes == row.bytes),
            };
            let Some(format) = format else { continue };
            self.examined.insert(row.key.clone(), Arc::clone(&format));
            let part = Part {
                key: row.key,
                height: row.height.unwrap_or(format.height),
                fps: row
                    .fps
                    .unwrap_or_else(|| (format.fps * 1000.0).round() as i64)
                    as f64
                    / 1000.0,
                format,
            };
            if !part.format.video.is_empty() {
                if !part.format.audio.is_empty() {
                    clip.audio_bytes = true;
                    if part.better_video(clip.muxed.as_ref()) {
                        clip.muxed = Some(part);
                    }
                } else if part.better_video(clip.picture.as_ref()) {
                    clip.picture = Some(part);
                }
            } else if !part.format.audio.is_empty() {
                clip.audio_bytes = true;
                if clip
                    .sound
                    .as_ref()
                    .is_none_or(|other| part.format.bytes > other.format.bytes)
                {
                    clip.sound = Some(part);
                }
            }
        }
        let mut audio = BTreeMap::new();
        let mut video = BTreeMap::new();
        let mut downloads = BTreeMap::new();
        for (id, clip) in &self.clips {
            let media = clip.recipe(false);
            video.insert(
                id,
                if media.as_ref().is_some_and(|recipe| recipe.video) {
                    "full"
                } else {
                    "partial"
                },
            );
            if clip.audio_bytes {
                audio.insert(
                    id,
                    if clip.sound.is_some() || clip.muxed.is_some() {
                        "full"
                    } else {
                        "partial"
                    },
                );
            }
            if let Some(media) = media {
                downloads.insert(id, media.description());
            }
        }
        json!({"audio": audio, "video": video, "downloads": downloads})
    }

    pub(super) fn entries(&self) -> usize {
        self.clips.len()
    }

    pub(super) fn recipe(&self, id: &str, audio: bool) -> Option<Recipe<'_>> {
        self.clips.get(id)?.recipe(audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_keys_match_existing_media3_index() {
        assert_eq!(
            playback_key("abcdefghijk", "audio", "fr:dub-1.0_en").as_deref(),
            Some("lineup:1/abcdefghijk/audio/fr%3Adub-1.0_en")
        );
        assert!(playback_key("abcdefghijk", "video", "a%3Ab").is_none());
        assert!(playback_key("abcdefghijk", "video", "path/collision").is_none());
        assert!(playback_key("åbcdefghij", "video", "123").is_none());
    }

    fn row(key: &str, bytes: i64, video: &str, audio: &str, height: i32, fps: f64) -> Row {
        Row {
            key: key.to_owned(),
            bytes,
            height: None,
            fps: None,
            muxed: false,
            format: (bytes > 0).then(|| Format {
                bytes,
                video: video.into(),
                audio: audio.into(),
                container: "webm".into(),
                height,
                fps,
            }),
        }
    }

    #[test]
    fn split_export_requires_complete_audio_and_picks_the_best_video() {
        let mut catalogue = Catalogue::default();
        let muxed = "lineup:1/abcdefghijk/video/18";
        let picture = "lineup:1/abcdefghijk/video/244";
        let audio = "lineup:1/abcdefghijk/audio/251";
        let partial = "lineup:1/lmnopqrstuv/audio/251";
        let rows = |audio_bytes| {
            vec![
                row(muxed, 300, "video/avc", "audio/mp4a-latm", 360, 30.0),
                row(picture, 220, "video/x-vnd.on2.vp9", "", 480, 60.0),
                row(audio, audio_bytes, "", "audio/opus", 0, 0.0),
                row(partial, 0, "", "", 0, 0.0),
            ]
        };
        let report = catalogue.rebuild(1, rows(0));
        assert_eq!(report["audio"]["lmnopqrstuv"], "partial");
        assert!(report["downloads"]["lmnopqrstuv"].is_null());
        assert_eq!(
            catalogue.recipe("abcdefghijk", false).unwrap().primary.key,
            muxed
        );
        let report = catalogue.rebuild(2, rows(90));
        assert_eq!(
            report["downloads"]["abcdefghijk"],
            json!({"kind":"video","height":480,"fps":60.0,"bytes":310,"codec":"vp9"})
        );
        assert_eq!(
            catalogue
                .recipe("abcdefghijk", false)
                .unwrap()
                .secondary
                .unwrap()
                .key,
            audio
        );
        assert_eq!(
            catalogue.recipe("abcdefghijk", true).unwrap().primary.key,
            audio
        );
    }
}

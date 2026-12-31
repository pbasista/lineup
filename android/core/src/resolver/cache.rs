use std::{
    cmp::Ordering,
    collections::HashMap,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use url::Url;

use crate::youtube_policy::nominal_fps;

use super::{
    Bounded, bool_at, f64_at, failure, i64_at, info, integer, str_at, warn, worker::MAX_FRAME,
};

const MAX_PREVIOUS: usize = 3;
const MAX_METADATA: u64 = ((MAX_PREVIOUS + 1) * MAX_FRAME) as u64;
const MAX_FRESH_MS: i64 = 20 * 60_000;
const EXPIRY_SAFETY_MS: i64 = 120_000;
const UNKNOWN_EXPIRY_MS: i64 = 120_000;
const FALLBACK_FRESH_MS: i64 = 45_000;
pub(super) const INVENTORY_FRESH_MS: i64 = 5 * 60_000;
const PREFERENCE_LIMIT: usize = 8;
const CATALOGS: [&str; 2] = ["audio_tracks", "subtitles"];
const TRACKS: [(&str, &str, &str, &str); 2] = [
    ("video", "_videoRejected", "videoCacheId", "videoFormat"),
    ("audio", "_audioRejected", "audioCacheId", "audioFormat"),
];
const PREVIEW_FIELDS: [&str; 9] = [
    "id",
    "title",
    "duration",
    "channel",
    "thumbnail",
    "upload_date",
    "view_count",
    "like_count",
    "dislike_count",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Video,
    Audio,
    Sdr,
}

const MODES: [Mode; 3] = [Mode::Video, Mode::Audio, Mode::Sdr];

impl Mode {
    pub(super) fn wire(self) -> &'static str {
        if self == Self::Audio {
            "audio"
        } else {
            "video"
        }
    }

    pub(super) fn cache(self) -> &'static str {
        if self == Self::Sdr {
            "video-sdr"
        } else {
            self.wire()
        }
    }

    pub(super) fn matches(self, candidate: &Value) -> bool {
        self != Self::Sdr || is_sdr(candidate)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Policy {
    pub(super) key: String,
    track: Option<String>,
    preferences: Vec<String>,
    max_height: i64,
    prefer_fps: bool,
}

impl Policy {
    pub(super) fn new(item: &Value, mode: Mode) -> Self {
        let max_height = if mode != Mode::Audio {
            i64_at(item, "max_height").max(0)
        } else {
            0
        };
        let track = item["audio_track"].as_str().map(str::to_owned);
        let preferences: Vec<_> = if track.is_none() {
            item["audio_preferences"]
                .as_array()
                .into_iter()
                .flatten()
                .take(PREFERENCE_LIMIT)
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        let prefer_fps = mode != Mode::Audio && item["prefer_fps"] == true;
        // Keep the metadata v1 identity (Android JSONStringer's compact array)
        // for the default policy, so existing playback entries remain usable.
        let identity = if prefer_fps {
            json!([max_height, track, preferences, true])
        } else {
            json!([max_height, track, preferences])
        };
        Self {
            key: identity.to_string().replace('/', "\\/"),
            track,
            preferences,
            max_height,
            prefer_fps,
        }
    }

    pub(super) fn apply(&self, request: &mut Value) {
        request["prefer_fps"] = json!(self.prefer_fps);
        if self.max_height > 0 {
            request["maxHeight"] = json!(self.max_height);
        }
        if let Some(track) = &self.track {
            request["audio_track"] = json!(track);
        } else if !self.preferences.is_empty() {
            request["audio_preferences"] = json!(self.preferences);
        }
    }

    fn matches(&self, candidate: &Value) -> bool {
        self.key == str_at(candidate, "_policy")
    }

    fn offline(&self, candidate: &Value, preferred: bool) -> bool {
        if self.matches(candidate) != preferred {
            return false;
        }
        if self.max_height > 0 && i64_at(candidate, "height") > self.max_height {
            return false;
        }
        if let Some(track) = self.track.as_deref().filter(|track| !track.is_empty()) {
            return track == str_at(candidate, "audio_identity");
        }
        preferred || str_at(candidate, "audio_track").is_empty()
    }
}

pub(super) struct Cache {
    root: PathBuf,
    rejected: Bounded<i64>,
}

pub(super) struct Selection {
    pub(super) result: Value,
    pub(super) source: &'static str,
}

impl Cache {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            rejected: Bounded::default(),
        }
    }

    fn path(&self, id: &str, mode: Mode) -> PathBuf {
        self.root.join(format!("{id}-{}.json", mode.cache()))
    }

    pub(super) fn read(&self, id: &str, mode: Mode) -> Option<Value> {
        read(&self.path(id, mode), id).ok().flatten()
    }

    fn write(&self, id: &str, mode: Mode, result: &Value) {
        let path = self.path(id, mode);
        let temp = path.with_extension("json.new");
        let result = (|| -> io::Result<()> {
            fs::create_dir_all(&self.root)?;
            let mut output = BufWriter::new(File::create(&temp)?);
            serde_json::to_writer(&mut output, result)?;
            output.flush()?;
            output.get_ref().sync_all()?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
    }

    fn trim(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let mut entries: Vec<_> = entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        if entries.len() <= super::MAX_ENTRIES {
            return;
        }
        let excess = entries.len() - super::MAX_ENTRIES;
        entries.select_nth_unstable_by_key(excess, |entry| entry.0);
        for (_, path) in &entries[..excess] {
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(path.with_extension("json.bak"));
            let _ = fs::remove_file(path.with_extension("json.new"));
        }
    }

    pub(super) fn reject(&mut self, id: &str, url: String, status: i64) {
        for mode in MODES {
            let Some(mut saved) = self.read(id, mode) else {
                continue;
            };
            let mut changed = mark_rejected(&mut saved, &url, status);
            if let Some(previous) = saved["_previous"].as_array_mut() {
                for row in previous {
                    changed |= mark_rejected(row, &url, status);
                }
            }
            if changed {
                self.write(id, mode, &saved);
            }
        }
        self.rejected.insert(url, status, false);
    }

    pub(super) fn rejected_status(&self, candidate: &Value) -> i64 {
        for (track, rejection, ..) in TRACKS {
            let status = i64_at(candidate, rejection);
            if status != 0 {
                return status;
            }
            if let Some(&recent) = self.rejected.get(str_at(candidate, track)) {
                return recent;
            }
        }
        0
    }

    pub(super) fn observed_video(
        &self,
        saved: Option<&Value>,
        spec: &super::Resolve,
    ) -> Option<Value> {
        if spec.mode != Mode::Video || spec.policy.max_height > 0 {
            return None;
        }
        let saved = saved?;
        // Expiration/rejection invalidates the signed URL, not the fact that
        // this item played at this quality under the same playback policy.
        let row = saved_rows(saved)
            .filter(|row| {
                spec.policy.matches(row)
                    && bool_at(row, "_checked")
                    && !str_at(row, "video").is_empty()
                    && i64_at(row, "height") > 0
            })
            .max_by(|a, b| {
                compare_video_quality(a, b, &spec.policy).then_with(|| {
                    (self.rejected_status(a) == 0).cmp(&(self.rejected_status(b) == 0))
                })
            })?;
        Some(json!({
            "width":width(row), "height":i64_at(row,"height"), "fps":video_rate(row),
            "hdr":bool_at(row,"hdr"), "rejected":self.rejected_status(row) != 0,
        }))
    }

    pub(super) fn denied(
        &self,
        mut supplied: Option<Vec<Value>>,
        saved: Option<&Value>,
    ) -> Option<Vec<Value>> {
        if let Some(saved) = saved.filter(|saved| self.rejected_status(saved) != 0) {
            let list = supplied.get_or_insert_with(Vec::new);
            for (track, rejection, ..) in TRACKS {
                let url = str_at(saved, track);
                if i64_at(saved, rejection) != 0 || self.rejected.get(url).is_some() {
                    list.push(json!(url));
                }
            }
        }
        supplied
    }

    pub(super) fn finish(
        &self,
        spec: &super::Resolve,
        disk: Option<Value>,
        mut result: Value,
        can_retain: bool,
    ) -> Selection {
        let super::Resolve {
            id,
            mode,
            policy,
            purpose,
            ..
        } = spec;
        let mode = *mode;
        if bool_at(&result, "_broadcast") {
            result.as_object_mut().unwrap().remove("_broadcast");
            if mode == Mode::Sdr && result["errorKind"] == "no-streams" {
                result = no_sdr();
            }
            return Selection {
                result,
                source: "failure",
            };
        }
        if bool_at(&result, "live") {
            if !mode.matches(&result) {
                return Selection {
                    result: no_sdr(),
                    source: "failure",
                };
            }
            // A signed live playlist has no offline or retained representation.
            return Selection {
                result,
                source: "worker",
            };
        }
        let retain = disk.as_ref().filter(|_| can_retain).and_then(|saved| {
            let now = now_ms();
            saved_rows(saved)
                .enumerate()
                .filter(|(_, row)| {
                    policy.matches(row)
                        && mode.matches(row)
                        && fresh_at(row, now)
                        && self.rejected_status(row) == 0
                })
                .max_by(|(ai, a), (bi, b)| {
                    compare_playback(a, b, mode, policy).then_with(|| bi.cmp(ai))
                })
        });
        if result.get("error").is_none() {
            if !mode.matches(&result) {
                result = no_sdr();
            } else {
                let mut status = self.rejected_status(&result);
                if status == 0 {
                    status = known_rejection(&result, disk.as_ref());
                }
                for other in MODES {
                    if status != 0 {
                        break;
                    }
                    if other != mode {
                        status = known_rejection(&result, self.read(id, other).as_ref());
                    }
                }
                if status == 0 {
                    if let Some((index, row)) = retain
                        && (policy.max_height == 0 || row.get("video_options").is_some())
                        && compare_playback(row, &result, mode, policy).is_gt()
                    {
                        let mut saved = take_row(disk.unwrap(), index);
                        if saved.get("video_options").is_none()
                            && let Some(options) = result.get_mut("video_options").map(Value::take)
                        {
                            saved["video_options"] = options;
                        }
                        return Selection {
                            result: saved,
                            source: "retained",
                        };
                    }
                    save_fields(&mut result, policy, disk);
                    self.write(id, mode, &result);
                    self.trim();
                    return Selection {
                        result,
                        source: "worker",
                    };
                }
                warn(format_args!(
                    "request={purpose} source=cache-check stream_status={status}"
                ));
                result = failure(
                    "rejected",
                    format!("YouTube rejected the media stream (HTTP {status})."),
                );
            }
        }
        if mode == Mode::Sdr && result["errorKind"] == "no-streams" {
            result = no_sdr();
        }
        let error = str_at(&result, "errorKind");
        if let Some((index, _)) = retain
            && matches!(error, "network" | "timeout" | "solver")
        {
            return Selection {
                result: take_row(disk.unwrap(), index),
                source: "retained",
            };
        }
        let mut tail = None;
        if mode != Mode::Sdr {
            tail = offline(self.read(id, Mode::Sdr), policy, mode, &result, tail);
        }
        if mode != Mode::Video {
            tail = offline(self.read(id, Mode::Video), policy, mode, &result, tail);
        }
        tail = offline(disk, policy, mode, &result, tail);
        let source = if tail.is_some() {
            "cache-only"
        } else {
            "failure"
        };
        info(format_args!(
            "request={purpose} source={source} error_kind={}",
            super::token(error)
        ));
        Selection {
            result: tail.unwrap_or(result),
            source,
        }
    }

    /// Keep signed subtitle sources available for subsequent selections, not for the catalog consumer.
    pub(super) fn catalog(&self, id: &str, discovered: &Value) -> Value {
        if bool_at(discovered, "live") {
            return public_catalog(discovered);
        }
        let mut catalog = None;
        for mode in MODES {
            let Some(mut saved) = self.read(id, mode) else {
                continue;
            };
            merge_catalog(&mut saved, discovered);
            if catalog.is_none() {
                catalog = Some(public_catalog(&saved));
            }
            if let Some(previous) = saved["_previous"].as_array_mut() {
                for row in previous {
                    if row.is_object() {
                        merge_catalog(row, discovered);
                    }
                }
            }
            self.write(id, mode, &saved);
        }
        catalog.unwrap_or_else(|| public_catalog(discovered))
    }

    pub(super) fn preview(&self, id: &str) -> Option<Value> {
        MODES
            .into_iter()
            .find_map(|mode| self.read(id, mode).as_ref().and_then(preview_details))
    }

    pub(super) fn segments(&self, id: &str, duration: f64, segments: &[Value]) {
        for mode in MODES {
            let Some(mut saved) = self.read(id, mode) else {
                continue;
            };
            let mut changed = replace_pending_segments(&mut saved, duration, segments);
            if let Some(previous) = saved["_previous"].as_array_mut() {
                for row in previous {
                    changed |= replace_pending_segments(row, duration, segments);
                }
            }
            if changed {
                self.write(id, mode, &saved);
            }
        }
    }
}

fn read(path: &Path, id: &str) -> io::Result<Option<Value>> {
    // Recover old Android AtomicFile backups before reading the same v1 files.
    let backup = path.with_extension("json.bak");
    if backup.exists() {
        fs::rename(backup, path)?;
    }
    let input = File::open(path)?;
    let stale = path.with_extension("json.new");
    if stale.exists() {
        let _ = fs::remove_file(stale);
    }
    let len = input.metadata()?.len();
    if len == 0 || len > MAX_METADATA {
        return Ok(None);
    }
    let mut body = Vec::with_capacity(len as usize);
    input.take(MAX_METADATA + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_METADATA {
        return Ok(None);
    }
    let mut value: Value = serde_json::from_slice(&body)?;
    if str_at(&value, "id") != id || bool_at(&value, "live") {
        return Ok(None);
    }
    if let Some(previous) = value.get_mut("_previous").and_then(Value::as_array_mut) {
        previous.retain(|row| !bool_at(row, "live"));
    }
    Ok(Some(value))
}

fn saved_rows(saved: &Value) -> impl Iterator<Item = &Value> {
    std::iter::once(saved).chain(saved["_previous"].as_array().into_iter().flatten())
}

fn take_row(mut saved: Value, index: usize) -> Value {
    if index == 0 {
        saved
    } else {
        saved["_previous"]
            .as_array_mut()
            .unwrap()
            .swap_remove(index - 1)
    }
}

pub(super) fn for_policy<'a>(saved: Option<&'a Value>, policy: &Policy) -> Option<&'a Value> {
    let saved = saved?;
    if policy.matches(saved) {
        return Some(saved);
    }
    saved["_previous"]
        .as_array()?
        .iter()
        .find(|row| policy.matches(row))
}

// Only called after a successful for_policy lookup. Move the selected row to
// avoid cloning up to four full metadata frames on an otherwise cheap hit.
pub(super) fn take_for_policy(mut saved: Value, policy: &Policy) -> Value {
    if policy.matches(&saved) {
        return saved;
    }
    match saved["_previous"].take() {
        Value::Array(rows) => rows.into_iter().find(|row| policy.matches(row)).unwrap(),
        _ => unreachable!(),
    }
}

pub(super) fn is_sdr(candidate: &Value) -> bool {
    candidate["hdr"] == false
        && str_at(candidate, "hdrType").is_empty()
        && !str_at(candidate, "video").is_empty()
}

fn no_sdr() -> Value {
    failure(
        "sdr-unavailable",
        "YouTube did not offer compatible SDR video. Try Auto.",
    )
}

fn offline(
    saved: Option<Value>,
    policy: &Policy,
    mode: Mode,
    failure: &Value,
    mut tail: Option<Value>,
) -> Option<Value> {
    let Some(mut saved) = saved else {
        return tail;
    };
    // Earlier and even rejected URLs identify completed byte-cache representations;
    // the `_fallbackError` marker prevents these candidates from becoming network sources.
    let mut previous = saved["_previous"].take();
    for preferred in [false, true] {
        if let Some(rows) = previous.as_array_mut() {
            for candidate in rows.iter_mut().rev() {
                if candidate.is_object()
                    && mode.matches(candidate)
                    && policy.offline(candidate, preferred)
                {
                    tail = Some(cache_only(candidate.take(), failure, tail));
                }
            }
        }
        if saved.is_object() && mode.matches(&saved) && policy.offline(&saved, preferred) {
            tail = Some(cache_only(saved.take(), failure, tail));
        }
    }
    tail
}

fn cache_only(mut candidate: Value, failure: &Value, alternate: Option<Value>) -> Value {
    visible(&mut candidate);
    candidate.as_object_mut().unwrap().remove("qualityNotice");
    candidate["_fallbackError"] = failure.clone();
    if let Some(alternate) = alternate {
        candidate["_alternate"] = alternate;
    }
    candidate
}

pub(super) fn visible(result: &mut Value) {
    if result.get("video_options").is_none() && !str_at(result, "video").is_empty() {
        let height = i64_at(result, "height");
        if height > 0 {
            let fps = f64_at(result, "fps")
                .filter(|fps| fps.is_finite() && *fps > 0.)
                .unwrap_or(30.);
            result["video_options"] =
                json!([{"height":height,"fps":fps,"hdr":bool_at(result,"hdr")}]);
        }
    }
    if let Some(info) = result.as_object_mut() {
        for key in [
            "_previous",
            "_policy",
            "_saved",
            "_expires",
            "_checked",
            "_videoRejected",
            "_audioRejected",
        ] {
            info.remove(key);
        }
    }
}

pub(super) fn width(result: &Value) -> i64 {
    let w = i64_at(result, "width");
    if w > 0 {
        w
    } else {
        (i64_at(result, "height") as f32 * (16. / 9.)).round() as i64
    }
}

fn video_rate(row: &Value) -> f64 {
    // The resolver assumes 30 fps for video without a rate, but an
    // audio-only fallback must never outrank playable video on fps.
    if str_at(row, "video").is_empty() {
        0.0
    } else {
        nominal_fps(f64_at(row, "fps").filter(|fps| *fps > 0.0).unwrap_or(30.0))
    }
}

fn compare_video_quality(left: &Value, right: &Value, policy: &Policy) -> Ordering {
    let fps_first = policy.prefer_fps && policy.max_height == 0;
    let priority = if policy.max_height > 0 {
        i64_at(left, "height").cmp(&i64_at(right, "height"))
    } else if fps_first {
        video_rate(left).total_cmp(&video_rate(right))
    } else {
        Ordering::Equal
    };
    priority
        .then_with(|| bool_at(left, "hdr").cmp(&bool_at(right, "hdr")))
        .then_with(|| {
            (i128::from(width(left)) * i128::from(i64_at(left, "height")))
                .cmp(&(i128::from(width(right)) * i128::from(i64_at(right, "height"))))
        })
        .then_with(|| {
            if fps_first {
                Ordering::Equal
            } else {
                video_rate(left).total_cmp(&video_rate(right))
            }
        })
}

fn compare_playback(left: &Value, right: &Value, mode: Mode, policy: &Policy) -> Ordering {
    i64_at(left, "audioPriority")
        .cmp(&i64_at(right, "audioPriority"))
        .then_with(|| {
            if mode == Mode::Audio {
                Ordering::Equal
            } else {
                compare_video_quality(left, right, policy)
                    .then_with(|| codec_preference(left).cmp(&codec_preference(right)))
            }
        })
}

fn codec_preference(row: &Value) -> u8 {
    match str_at(row, "videoCodec") {
        "vp9" => 4,
        "hevc" => 3,
        "av1" => 2,
        "avc" => 1,
        _ => 0,
    }
}

fn mark_rejected(row: &mut Value, url: &str, status: i64) -> bool {
    let mut changed = false;
    if row.is_object() {
        for (track, rejection, ..) in TRACKS {
            if url == str_at(row, track) && i64_at(row, rejection) != status {
                row[rejection] = json!(status);
                changed = true;
            }
        }
    }
    changed
}

fn known_rejection(candidate: &Value, saved: Option<&Value>) -> i64 {
    let Some(saved) = saved else {
        return 0;
    };
    for row in std::iter::once(saved).chain(saved["_previous"].as_array().into_iter().flatten()) {
        for (track, rejection, ..) in TRACKS {
            let status = i64_at(row, rejection);
            if status != 0 {
                let url = str_at(row, track);
                if url == str_at(candidate, "video") || url == str_at(candidate, "audio") {
                    return status;
                }
            }
        }
    }
    0
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as i64)
}

fn fresh_at(result: &Value, now: i64) -> bool {
    bool_at(result, "_checked")
        && integer(result, "_saved").is_some_and(|saved| now >= saved)
        && now < i64_at(result, "_expires")
}

pub(super) fn degraded_quality(result: &Value) -> bool {
    !str_at(result, "qualityNotice").is_empty()
        || !matches!(str_at(result, "qualityDowngrade"), "" | "inventory-limited")
}

pub(super) fn fresh_quality(result: &Value, spec: &super::Resolve) -> bool {
    let now = now_ms();
    if !fresh_at(result, now) {
        return false;
    }
    let age = now.saturating_sub(i64_at(result, "_saved"));
    if bool_at(result, "audioFallback") && age >= INVENTORY_FRESH_MS {
        return false;
    }
    if spec.mode == Mode::Audio {
        return true;
    }
    // Older capped results might have chosen a lower height for HDR or FPS.
    if spec.policy.max_height > 0 && result.get("video_options").is_none() {
        return false;
    }
    // Legacy metadata does not distinguish an exhausted inventory from a fallback.
    let Some(reason) = result.get("qualityDowngrade") else {
        return false;
    };
    if !degraded_quality(result) {
        return match reason.as_str() {
            Some("") => true,
            Some("inventory-limited") => age < INVENTORY_FRESH_MS,
            _ => false,
        };
    }
    // A just-verified fallback is usable to fill the gapless queue. A
    // completed speculative resolve must not pin that quality for a new play.
    spec.priority == super::Priority::Next && age < FALLBACK_FRESH_MS
}

fn save_fields(result: &mut Value, policy: &Policy, saved: Option<Value>) {
    let now = now_ms();
    let expiry = TRACKS
        .iter()
        .map(|(track, ..)| str_at(result, track))
        .filter(|url| !url.is_empty())
        .map(|url| url_expiry(url).unwrap_or(now + UNKNOWN_EXPIRY_MS))
        .fold(now + MAX_FRESH_MS, i64::min);
    result["_policy"] = json!(policy.key);
    result["_saved"] = json!(now);
    result["_expires"] = json!(expiry);
    // Earlier application versions saved unverified streams; they are still usable offline.
    result["_checked"] = json!(true);
    if let Some(mut saved) = saved {
        let previous = saved
            .as_object_mut()
            .and_then(|saved| saved.remove("_previous"));
        let keep: Vec<_> = std::iter::once(saved)
            .chain(
                previous
                    .and_then(|rows| match rows {
                        Value::Array(rows) => Some(rows),
                        _ => None,
                    })
                    .into_iter()
                    .flatten(),
            )
            .filter(|row| row.is_object() && !same_representation(result, row))
            .take(MAX_PREVIOUS)
            .collect();
        if !keep.is_empty() {
            result["_previous"] = Value::Array(keep);
        }
    }
}

fn url_expiry(url: &str) -> Option<i64> {
    let url = Url::parse(url).ok()?;
    let (_, value) = url.query_pairs().find(|(key, _)| key == "expire")?;
    value
        .parse::<i64>()
        .ok()?
        .checked_mul(1000)?
        .checked_sub(EXPIRY_SAFETY_MS)
}

fn same_representation(left: &Value, right: &Value) -> bool {
    fn identity<'a>(row: &'a Value, track: &str, cache_id: &str, format: &str) -> &'a str {
        row[cache_id]
            .as_str()
            .or_else(|| row[format].as_str())
            .unwrap_or_else(|| str_at(row, track))
    }
    str_at(left, "_policy") == str_at(right, "_policy")
        && TRACKS.iter().all(|&(track, _, cache_id, format)| {
            identity(left, track, cache_id, format) == identity(right, track, cache_id, format)
        })
}

fn merge_catalog(result: &mut Value, discovered: &Value) {
    for kind in CATALOGS {
        let Some(fresh) = discovered[kind].as_array().filter(|rows| !rows.is_empty()) else {
            continue;
        };
        let previous = match result[kind].take() {
            Value::Array(rows) => rows,
            _ => Vec::new(),
        };
        let mut indexes = HashMap::with_capacity(previous.len() + fresh.len());
        let mut rows = Vec::new();
        let mut insert = |key, row| {
            let index = *indexes.entry(key).or_insert(rows.len());
            if index < rows.len() {
                rows[index] = row;
            } else {
                rows.push(row);
            }
        };
        for row in previous.into_iter().filter(Value::is_object) {
            let id = row["id"]
                .as_str()
                .unwrap_or_else(|| str_at(&row, "cacheId"))
                .to_owned();
            insert(id, row);
        }
        for row in fresh.iter().filter(|row| row.is_object()) {
            insert(str_at(row, "id").to_owned(), row.clone());
        }
        result[kind] = Value::Array(rows);
    }
}

fn public_catalog(result: &Value) -> Value {
    let mut catalog = json!({});
    for kind in CATALOGS {
        catalog[kind] = Value::Array(result[kind].as_array().into_iter().flatten()
            .filter(|row| !str_at(row, "id").is_empty()).map(|row| json!({
                "id": str_at(row, "id"), "label": str_at(row, "label"), "language": str_at(row, "language"),
            })).collect());
    }
    catalog
}

pub(super) fn preview_details(result: &Value) -> Option<Value> {
    (!str_at(result, "channel").is_empty()).then(|| {
        Value::Object(
            PREVIEW_FIELDS
                .into_iter()
                .filter_map(|key| Some((key.into(), result.get(key)?.clone())))
                .collect(),
        )
    })
}

fn replace_pending_segments(row: &mut Value, duration: f64, segments: &[Value]) -> bool {
    if !bool_at(row, "segmentsPending") || f64_at(row, "duration") != Some(duration) {
        return false;
    }
    row["segments"] = json!(segments);
    row.as_object_mut().unwrap().remove("segmentsPending");
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::{Priority, Resolve};

    const ID: &str = "abcDE_f-g12";

    fn resolve(mode: Mode, item: Value) -> Resolve {
        Resolve {
            id: ID.into(),
            mode,
            probe_hdr: false,
            refresh: false,
            rejected: None,
            policy: Policy::new(&item, mode),
            purpose: "current",
            submitted: 0,
            priority: Priority::Current,
        }
    }

    #[test]
    fn live_playlists_never_replace_or_inherit_vod_disk_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let spec = resolve(Mode::Video, json!({}));
        let vod = json!({
            "id":ID, "video":"https://example.test/uhd","height":2160,
            "_policy":spec.policy.key,"_checked":true,"_saved":0,"_expires":i64::MAX,
            "audioPriority":255,
        });
        cache.write(ID, Mode::Video, &vod);
        let live = json!({
            "id":ID,"live":true,"live_kind":"hls","height":480,"hdr":false,
            "video":"https://manifest.googlevideo.com/api/manifest/hls_playlist/live-signed-url"
        });
        for mode in MODES {
            let spec = resolve(mode, json!({}));
            let selection = cache.finish(&spec, cache.read(ID, mode), live.clone(), true);
            assert_eq!(selection.result, live);
            assert_eq!(
                cache.read(ID, mode),
                (mode == Mode::Video).then(|| vod.clone())
            );
        }
        let unavailable = cache.finish(
            &spec,
            cache.read(ID, Mode::Video),
            json!({"_broadcast":true,"errorKind":"network","error":"Broadcast unavailable"}),
            true,
        );
        assert_eq!(
            unavailable.result,
            json!({"errorKind":"network","error":"Broadcast unavailable"})
        );
    }

    #[test]
    fn live_track_catalog_does_not_read_or_update_cached_vod_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let vod = json!({
            "id":ID,
            "subtitles":[{"id":"sub_manual_en","language":"en","label":"English","url":"https://example.test/sub"}],
        });
        let tracks = json!([{"id":"audio_en_main","language":"en","label":"English"}]);
        cache.write(ID, Mode::Video, &vod);
        let live = cache.catalog(
            ID,
            &json!({"live":true,"audio_tracks":tracks,"subtitles":[]}),
        );
        assert_eq!(live, json!({"audio_tracks":tracks,"subtitles":[]}));
        assert_eq!(cache.read(ID, Mode::Video), Some(vod));
    }

    #[test]
    fn degraded_preloads_are_not_current_hits_or_long_lived_next_hits() {
        let now = now_ms();
        let mut saved = json!({
            "_checked":true, "_saved":now - 100, "_expires":now + 600_000,
            "qualityDowngrade":"inventory-limited", "qualityNotice":"limited",
        });
        let mut spec = resolve(Mode::Video, json!({}));
        assert!(!fresh_quality(&saved, &spec));
        spec.priority = Priority::Intent;
        assert!(!fresh_quality(&saved, &spec));
        spec.priority = Priority::Next;
        assert!(fresh_quality(&saved, &spec));
        saved["_saved"] = json!(now - FALLBACK_FRESH_MS);
        assert!(!fresh_quality(&saved, &spec));
        saved.as_object_mut().unwrap().remove("qualityNotice");
        spec.priority = Priority::Current;
        assert!(fresh_quality(&saved, &spec));
    }

    #[test]
    fn a_degraded_preload_cannot_supersede_a_still_valid_better_cached_stream() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let spec = resolve(Mode::Video, json!({}));
        let lower = json!({
            "video":"https://example.test/hd","height":1080,"fps":30,
            "qualityDowngrade":"inventory-limited","qualityNotice":"limited",
        });
        let mut saved = lower.clone();
        saved["_policy"] = json!(spec.policy.key);
        saved["_previous"] = json!([{
            "video":"https://example.test/uhd","height":2160,"fps":60,"hdr":true,
            "_policy":spec.policy.key,"_checked":true,"_saved":0,"_expires":i64::MAX,
        }]);

        let selected = cache.finish(&spec, Some(saved), lower, true);
        assert_eq!(selected.result["video"], "https://example.test/uhd");
        assert!(selected.result.get("qualityNotice").is_none());
    }

    #[test]
    fn quality_history_preserves_verified_stronger_rejected_video_for_the_same_policy() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let spec = resolve(Mode::Video, json!({}));
        let capped = resolve(Mode::Video, json!({"max_height":1080}));
        let sdr = resolve(Mode::Sdr, json!({}));
        let fps_first = resolve(Mode::Video, json!({"prefer_fps":true}));
        let saved = json!({
            "video":"https://example.test/hd","height":1080,"fps":30,
            "_policy":spec.policy.key,"_checked":true,
            "_previous":[
                {
                    "video":"https://example.test/uhd","height":2160,"fps":59.94,"hdr":true,
                    "_policy":spec.policy.key,"_checked":true,"_expires":0,"_videoRejected":403,
                },
                {
                    "video":"https://example.test/8k","height":4320,"fps":60,"hdr":true,
                    "_policy":spec.policy.key,"_checked":false,
                },
                {
                    "video":"https://example.test/hd60","height":1080,"fps":60,
                    "_policy":fps_first.policy.key,"_checked":true,
                },
            ],
        });
        assert_eq!(
            cache.observed_video(Some(&saved), &spec),
            Some(json!({"width":3840,"height":2160,"fps":60.,"hdr":true,"rejected":true})),
        );
        assert_eq!(
            cache.observed_video(Some(&saved), &fps_first),
            Some(json!({"width":1920,"height":1080,"fps":60.,"hdr":false,"rejected":false})),
        );
        assert!(cache.observed_video(Some(&saved), &capped).is_none());
        assert!(cache.observed_video(Some(&saved), &sdr).is_none());
    }

    #[test]
    fn fps_policy_separates_video_cache_hits_but_uses_legacy_keys_for_default_and_audio() {
        let legacy = json!({"_policy":r#"[1080,"en\/original",[]]"#});
        let mut item = json!({"max_height":1080, "audio_track":"en/original"});
        let default = Policy::new(&item, Mode::Video);
        assert_eq!(for_policy(Some(&legacy), &default), Some(&legacy));
        let mut request = json!({});
        default.apply(&mut request);
        assert_eq!(
            request,
            json!({"maxHeight":1080, "audio_track":"en/original", "prefer_fps":false}),
        );
        let audio = Policy::new(&item, Mode::Audio);

        item["prefer_fps"] = json!(true);
        let fps_first = Policy::new(&item, Mode::Video);
        assert!(for_policy(Some(&legacy), &fps_first).is_none());
        let mut request = json!({});
        fps_first.apply(&mut request);
        assert_eq!(
            request,
            json!({"maxHeight":1080, "audio_track":"en/original", "prefer_fps":true}),
        );

        let audio_with_preference = Policy::new(&item, Mode::Audio);
        assert_eq!(audio_with_preference.key, audio.key);
        let mut request = json!({});
        audio_with_preference.apply(&mut request);
        assert_eq!(
            request,
            json!({"audio_track":"en/original", "prefer_fps":false})
        );
    }

    #[test]
    fn fps_first_cache_retention_loses_to_higher_rate_but_not_to_ntsc_rounding() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let hi_rate = json!({
            "id": ID, "video": "https://example.test/hd60", "height": 1080, "fps": 60, "hdr": false,
        });

        for (prefer_fps, saved_rate, saved_hdr, expected) in [
            (false, 30.0, true, "retained"),
            (true, 30.0, true, "worker"),
            (true, 59.94, false, "retained"),
        ] {
            let spec = resolve(Mode::Video, json!({ "prefer_fps": prefer_fps }));
            let saved = json!({
                "id": ID, "video": "https://example.test/uhd", "height": 2160,
                "fps": saved_rate, "hdr": saved_hdr, "_policy": spec.policy.key,
                "_checked": true, "_saved": 0, "_expires": i64::MAX,
            });
            assert_eq!(
                cache
                    .finish(&spec, Some(saved), hi_rate.clone(), true)
                    .source,
                expected,
            );
        }
    }

    #[test]
    fn capped_cache_does_not_keep_lower_hdr_over_a_taller_eligible_offer() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        for prefer_fps in [false, true] {
            let spec = resolve(
                Mode::Video,
                json!({"max_height":1000,"prefer_fps":prefer_fps}),
            );
            let saved = json!({
                "id": ID, "video":"https://example.test/hd", "height":720, "fps":60, "hdr":true,
                "_policy":spec.policy.key, "_checked":true, "_saved":0, "_expires":i64::MAX,
                "video_options":[{"height":720,"fps":60,"hdr":true}],
            });
            let wide = json!({
                "id": ID, "video":"https://example.test/wide", "width":2560, "height":1000,
                "fps":30, "hdr":false, "video_options":[{"height":1000,"fps":30,"hdr":false}],
            });
            let selected = cache.finish(&spec, Some(saved), wide, true);
            assert_eq!(selected.result["video"], "https://example.test/wide");

            let offline = cache.finish(
                &spec,
                cache.read(ID, Mode::Video),
                failure("offline", "Offline"),
                false,
            );
            assert_eq!(offline.result["video"], "https://example.test/wide");
            assert_eq!(
                offline.result["video_options"],
                json!([{"height":1000,"fps":30,"hdr":false}])
            );
        }
    }

    #[test]
    fn fps_first_cache_retention_never_favors_audio_fallback_over_video() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let spec = resolve(Mode::Video, json!({ "prefer_fps": true }));
        let saved = json!({
            "id": ID, "audio": "https://example.test/audio", "audioFallback": true,
            "_policy": spec.policy.key, "_checked": true, "_saved": 0, "_expires": i64::MAX,
        });
        let video = json!({
            "id": ID, "video": "https://example.test/cinema", "height": 720, "fps": 24,
        });
        let selected = cache.finish(&spec, Some(saved), video, true);
        assert_eq!(selected.result["video"], "https://example.test/cinema");
    }

    #[test]
    fn legacy_atomic_backup_supplies_offline_sdr_with_the_requested_track() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let path = cache.path(ID, Mode::Sdr);
        let legacy = json!({
            "id": ID, "_policy": "[720,\"en-original\",[]]",
            "video": "https://example.test/hdr", "hdr": true, "audio_identity": "en-original",
            "_previous": [
                { "id": ID, "video": "https://example.test/too-large", "hdr": false, "height": 1080,
                    "audio_identity": "en-original" },
                { "id": ID, "video": "https://example.test/wrong-language", "hdr": false, "height": 480,
                    "audio_identity": "es-original" },
                { "id": ID, "video": "https://example.test/sdr", "hdr": false, "height": 720,
                    "audio_identity": "en-original", "_videoRejected": 403 }
            ]
        });
        fs::write(&path, "interrupted old write").unwrap();
        fs::write(path.with_extension("json.bak"), legacy.to_string()).unwrap();

        for prefer_fps in [false, true] {
            let spec = resolve(
                Mode::Sdr,
                json!({ "max_height": 720, "audio_track": "en-original", "prefer_fps": prefer_fps }),
            );
            let selected = cache.finish(
                &spec,
                cache.read(ID, Mode::Sdr),
                failure("offline", "Offline"),
                false,
            );
            assert_eq!(selected.result["video"], "https://example.test/sdr");
            assert_eq!(selected.result["_fallbackError"]["errorKind"], "offline");
            assert!(selected.result.get("_videoRejected").is_none());
            assert!(selected.result.get("_alternate").is_none());
        }
    }

    #[test]
    fn rejection_in_another_mode_cannot_be_reselected_for_the_network() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let spec = resolve(Mode::Audio, json!({}));
        let same = "https://example.test/rejected";
        cache.write(
            ID,
            Mode::Video,
            &json!({
                "id": ID, "video": "https://example.test/video", "_previous": [
                    { "id": ID, "audio": same, "_audioRejected": 403 },
                ]
            }),
        );
        let selected = cache.finish(&spec, None, json!({ "id": ID, "audio": same }), false);
        assert_eq!(selected.result["_fallbackError"]["errorKind"], "rejected");
        assert!(cache.read(ID, Mode::Audio).is_none());
    }
}

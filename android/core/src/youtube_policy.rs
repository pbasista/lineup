//! Rust resolver policy over the single, serial yt-dlp worker. The worker
//! owns client sessions and transport; Rust never sends a second metadata
//! request just to compare inventories or construct a catalog.
#[path = "youtube_selection.rs"]
mod selection;

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{
    settings::{Platform, tracks},
    youtube::{
        self,
        policy::{self, Fallback, Profile},
    },
};
pub(crate) use selection::nominal_fps;
use selection::{Caps, FAST, FULL, Inventory, Selection, UPGRADE, metadata, n, track_catalog};

type Worker<'a> = dyn FnMut(&Value) -> Result<Value, String> + 'a;
const SOLVER_BACKOFF: Duration = Duration::from_secs(300);
const UPGRADE_BACKOFF: Duration = Duration::from_secs(30);
const REQUEST: Duration = Duration::from_secs(35);
const RATE: &str = "YouTube is rate-limiting requests. Try again later.";
const RESTRICTED: &str = "This YouTube item is restricted. LineUp only supports public anonymous access.";

fn budget_ms(deadline: Instant) -> u64 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_millis() as u64
}
fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

pub(crate) fn playlist(mut response: Value) -> Value {
    let Some(Value::Array(mut items)) = response.get_mut("items").map(Value::take) else {
        return response;
    };
    for info in &mut items {
        *info = metadata(info["id"].as_str().unwrap_or_default(), info);
    }
    let text = |field: &str| policy::text(&response[field], 120, policy::TextStyle::SingleLine);
    let mut title = text("title");
    if title.is_empty() {
        title = response["id"].as_str().unwrap_or_default().to_owned();
    }
    let mut owner = text("channel");
    if owner.is_empty() {
        owner = text("uploader");
    }
    json!({"title":title,"owner":owner,"items":items})
}

#[derive(Clone)]
struct Failure {
    reason: &'static str,
    response: Value,
}

impl Failure {
    fn new(reason: &'static str, kind: &str, message: impl Into<String>) -> Self {
        Self {
            reason,
            response: json!({"errorKind":kind,"error":message.into()}),
        }
    }

    fn timeout() -> Self {
        Self::new(
            "timeout",
            "timeout",
            "Could not resolve YouTube metadata in time.",
        )
    }

    fn no_streams(inspect_audio: bool) -> Self {
        Self::new(
            "no-streams",
            "no-streams",
            if inspect_audio {
                "YouTube did not offer a compatible audio stream."
            } else {
                "YouTube did not offer a compatible non-DRM video and audio stream."
            },
        )
    }

    fn terminal(&self) -> bool {
        matches!(
            self.reason,
            "verification" | "rate" | "restricted" | "http-rejected" | "unsupported"
        )
    }

    fn head(reason: &str, status: Option<u64>) -> Self {
        match (reason, status) {
            ("rate", _) => Self::new("rate", "access", RATE),
            ("restricted", _) => Self::new("restricted", "access", RESTRICTED),
            ("http-rejected", None | Some(200 | 206)) => Self::new(
                "http-rejected",
                "rejected",
                "YouTube did not return a playable media response.",
            ),
            ("timeout", _) => Self::timeout(),
            (_, None) => Self::new(
                "network",
                "network",
                "Could not reach YouTube to verify the media stream.",
            ),
            (reason, Some(status)) => {
                let (reason, kind) = match reason {
                    "http-rejected" => ("http-rejected", "rejected"),
                    "stream-rejected" => ("stream-rejected", "rejected"),
                    "network" => ("network", "network"),
                    _ => ("unavailable", "unavailable"),
                };
                Self::new(
                    reason,
                    kind,
                    format!("YouTube refused the media stream (HTTP {status})."),
                )
            }
        }
    }

    fn inventory(response: &mut Value) -> Self {
        let reason = match response["reason"]
            .as_str()
            .or_else(|| response["errorKind"].as_str())
        {
            Some("verification") => "verification",
            Some("rate") => "rate",
            Some("restricted") => "restricted",
            Some("http-rejected") => "http-rejected",
            Some("unsupported") => "unsupported",
            Some("timeout") => "timeout",
            Some("solver") => "solver",
            Some("network") => "network",
            Some("temporary") => "temporary",
            Some("metadata") => "metadata",
            Some("no-streams") => "no-streams",
            Some("runtime-unavailable") => "runtime-unavailable",
            Some("uncached") => "uncached",
            _ => "unavailable",
        };
        let error = response["error"].take();
        let kind = response["errorKind"].take();
        if error.is_string() && kind.is_string() {
            Self {
                reason,
                response: json!({"error":error,"errorKind":kind}),
            }
        } else {
            Self::new(reason, "unavailable", "YouTube metadata is unavailable.")
        }
    }
}

#[derive(Default)]
pub(crate) struct Resolver {
    retry_at: Cell<Option<Instant>>,
    upgrade_retry_at: Cell<Option<Instant>>,
}

#[derive(Default)]
struct WorkerState {
    recent: Vec<Value>,
    unavailable: bool,
    version: Value,
}

impl WorkerState {
    fn has(&self, profile: &str) -> bool {
        self.recent.iter().any(|name| name == profile)
    }
}

#[derive(Default)]
struct Outcome {
    reason: &'static str,
    failure: Option<Failure>,
}

impl Outcome {
    fn failed(failure: Failure) -> Self {
        Self {
            reason: failure.reason,
            failure: Some(failure),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InventoryMode {
    Normal,
    Refresh,
    Cached,
}

struct Request<'a> {
    id: &'a str,
    state: WorkerState,
    timing: Value,
    worker: &'a mut Worker<'a>,
}

impl Request<'_> {
    fn inventory(
        &mut self,
        profile: &'static str,
        deadline: Instant,
        mode: InventoryMode,
        sponsor: bool,
    ) -> Result<Result<(Inventory, bool), Failure>, String> {
        let budget = budget_ms(deadline);
        if budget == 0 && mode != InventoryMode::Cached {
            return Ok(Err(Failure::timeout()));
        }
        let mut response = (self.worker)(&json!({"op":"inventory","id":self.id,"profile":profile,
            "budgetMs":budget,"refresh":mode == InventoryMode::Refresh,"sponsor":sponsor,
            "cacheOnly":mode == InventoryMode::Cached}))?;
        if let Some(fields) = response["_timing"].take().as_object_mut() {
            self.timing.as_object_mut().unwrap().append(fields);
        }
        if let Some(recent) = response["recentProfiles"].take().as_array_mut() {
            self.state.recent = std::mem::take(recent);
        }
        self.state.unavailable = response["runtimeAvailable"] == false;
        if response["worker"].is_string() {
            self.state.version = response["worker"].take();
        }
        if response["error"].is_string() || response["reason"] == "uncached" {
            return Ok(Err(Failure::inventory(&mut response)));
        }
        let mut info = response["info"].take();
        if let Some(parts) = response["parts"].as_u64() {
            let decode = |buffer: &mut Vec<u8>, part: &Value| {
                STANDARD
                    .decode_vec(
                        part["chunk"]
                            .as_str()
                            .ok_or("Missing YouTube inventory chunk")?,
                        buffer,
                    )
                    .map_err(|_| "Invalid YouTube inventory chunk")
            };
            if !(1..=16).contains(&parts) {
                return Err("YouTube inventory is too large.".into());
            }
            let mut buffer = Vec::new();
            decode(&mut buffer, &response)?;
            for i in 1..parts {
                let part = (self.worker)(&json!({"op":"inventoryPart","part":i}))?;
                decode(&mut buffer, &part)?;
            }
            info = serde_json::from_slice(&buffer).map_err(|_| "Invalid YouTube inventory")?;
        }
        let failure = if info["id"] != self.id
            || !policy::on_demand(&info)
            || info["title"].as_str().is_none_or(str::is_empty)
        {
            Some(Failure::new(
                "unsupported",
                "unavailable",
                "Only on-demand YouTube videos are supported.",
            ))
        } else if policy::restricted(&info) || n(&info["age_limit"]) >= 18. || info["has_drm"] == true {
            Some(Failure::new("restricted", "access", RESTRICTED))
        } else if (info["availability"].is_null() && n(&info["duration"]) <= 0.)
            || (!info["availability"].is_null() && !policy::public_vod(&info))
        {
            Some(Failure::new(
                "unavailable",
                "unavailable",
                "YouTube did not provide public video metadata.",
            ))
        } else {
            None
        };
        Ok(failure.map_or_else(
            || {
                Ok((
                    Inventory { profile, info },
                    response["solverFailed"] == true,
                ))
            },
            Err,
        ))
    }

    fn attempt(
        &mut self,
        profile: &'static str,
        deadline: Instant,
        selection: &mut Selection<'_>,
        mode: InventoryMode,
        sponsor: bool,
    ) -> Result<Outcome, String> {
        let start = Instant::now();
        let result = match self.inventory(profile, deadline, mode, sponsor)? {
            Err(failure) if mode == InventoryMode::Cached && failure.reason == "uncached" => {
                return Ok(Outcome {
                    reason: "uncached",
                    failure: None,
                });
            }
            Err(failure) => Outcome::failed(failure),
            Ok((info, solver_failed)) => {
                let playable = selection.playable();
                let error = selection.consider(info, self.worker, &mut self.timing, deadline)?;
                if let Some(error) = error {
                    if playable && error.reason == "http-rejected" {
                        // This HEAD denied only a candidate, not the public
                        // streams already accepted. Stop probing the upgrade.
                        Outcome {
                            reason: error.reason,
                            failure: None,
                        }
                    } else {
                        Outcome::failed(error)
                    }
                } else if profile == "fresh" && selection.playable() && {
                    let (video, audio) = selection.names();
                    video == profile || audio == Some(profile)
                } {
                    (self.worker)(&json!({"op":"renew","id":self.id}))?;
                    selection_outcome(selection, profile, solver_failed)
                } else {
                    selection_outcome(selection, profile, solver_failed)
                }
            }
        };
        self.timing[profile] = elapsed_ms(start).into();
        self.timing[format!("{profile}Outcome")] = match result.reason {
            "" => "ok",
            "unsupported" => "unavailable",
            other => other,
        }
        .into();
        Ok(result)
    }
}

fn selection_outcome(selection: &mut Selection<'_>, profile: &str, solver_failed: bool) -> Outcome {
    if selection.target_met() {
        return Outcome::default();
    }
    if let Some(failure) = selection.head_failure.take() {
        return Outcome::failed(failure);
    }
    if solver_failed && !selection.playable() {
        return Outcome::failed(Failure::new(
            "solver",
            "solver",
            "The bundled yt-dlp JavaScript solver could not resolve this video.",
        ));
    }
    if selection.playable() {
        return Outcome {
            reason: if solver_failed {
                "partial-result"
            } else if matches!(profile, "fast" | "fresh") {
                "reduced-formats"
            } else {
                "inventory-limited"
            },
            failure: None,
        };
    }
    Outcome::failed(Failure::no_streams(selection.audio_only()))
}

impl Resolver {
    pub(crate) fn resolve(
        &self,
        request: &Value,
        mut worker: impl FnMut(&Value) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let id = request["id"].as_str().filter(|id| youtube::video_id(id));
        let Some(id) = id else {
            return Ok(json!({"error":"Invalid YouTube ID."}));
        };
        let start = Instant::now();
        let mut rpc = Request {
            id,
            worker: &mut worker,
            state: WorkerState::default(),
            timing: json!({}),
        };
        let result = if request["op"] == "tracks" {
            self.catalog(&mut rpc, request, start)
        } else if request["op"] == "resolve"
            && matches!(
                request["mode"].as_str(),
                Some("audio" | "video" | "video-only")
            )
        {
            self.playback(&mut rpc, request, start)
        } else {
            return Ok(json!({"error":"Invalid resolver request."}));
        };
        if result.is_err() {
            self.retry_at.set(None);
            self.upgrade_retry_at.set(None);
        }
        let mut result = result?;
        rpc.timing["total"] = elapsed_ms(start).into();
        result["_timing"] = rpc.timing;
        Ok(result)
    }

    fn cooling_down(&self) -> bool {
        self.retry_at
            .get()
            .is_some_and(|when| when > Instant::now())
    }

    fn catalog(
        &self,
        rpc: &mut Request<'_>,
        request: &Value,
        start: Instant,
    ) -> Result<Value, String> {
        let deadline = start + FULL + FAST;
        let mut selected = None;
        let mut last_error = None;
        for profile in [Profile::Full, Profile::Recovery, Profile::Fast] {
            let name = profile.name();
            let started = Instant::now();
            let cached = profile == Profile::Full && self.cooling_down();
            let inventory = rpc.inventory(
                name,
                deadline.min(started + if profile == Profile::Full { FULL } else { FAST }),
                if cached {
                    InventoryMode::Cached
                } else {
                    InventoryMode::Normal
                },
                false,
            )?;
            if !cached {
                rpc.timing[name] = elapsed_ms(started).into();
                rpc.timing[format!("{name}Outcome")] = inventory
                    .as_ref()
                    .map_or_else(|error| error.reason, |_| "ok")
                    .into();
            }
            match inventory {
                Ok((info, _)) => {
                    selected = Some(info);
                    break;
                }
                Err(error)
                    if error.terminal()
                        || (!cached && matches!(error.reason, "unavailable" | "metadata")) =>
                {
                    return Ok(error.response);
                }
                Err(error) => {
                    if profile == Profile::Full
                        && error.reason == "timeout"
                        && n(&rpc.timing["fullSolverRuns"]) > 0.
                    {
                        self.retry_at.set(Some(Instant::now() + SOLVER_BACKOFF));
                    }
                    last_error = Some(error.response);
                }
            }
        }
        let recent = std::mem::take(&mut rpc.state.recent);
        let mut infos = Vec::with_capacity(recent.len());
        for profile in recent {
            let name = [Profile::Full, Profile::Recovery, Profile::Fast]
                .into_iter()
                .map(Profile::name)
                .find(|&name| profile == name);
            let Some(name) = name else { continue };
            if selected.as_ref().is_some_and(|info| info.profile == name) {
                infos.push(selected.take().unwrap().info);
            } else if let Ok((info, _)) =
                rpc.inventory(name, deadline, InventoryMode::Cached, false)?
            {
                infos.push(info.info);
            }
        }
        if let Some(info) = selected {
            infos.push(info.info);
        }
        if infos.is_empty() {
            return Ok(last_error.unwrap_or_else(|| {
                Failure::new(
                    "unavailable",
                    "unavailable",
                    "YouTube did not provide a track catalog.",
                )
                .response
            }));
        }
        Ok(track_catalog(rpc.id, &infos, &Caps::new(request)))
    }

    fn playback(
        &self,
        rpc: &mut Request<'_>,
        request: &Value,
        start: Instant,
    ) -> Result<Value, String> {
        // Keep the worker's strict stream-ID language grammar; Android settings
        // accept a wider legacy grammar only for persisted preferences.
        let requested = request["audio_track"].as_str().filter(|id| !id.is_empty());
        if (!request["audio_track"].is_null() && !request["audio_track"].is_string())
            || requested.is_some_and(|id| tracks::audio(Platform::Linux, id).is_none())
        {
            return Ok(Failure::new(
                "audio-track-unavailable",
                "audio-track-unavailable",
                "Invalid YouTube audio track.",
            )
            .response);
        }
        let preferences = if request["audio_track"].is_null() {
            Value::Array(
                request["audio_preferences"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(tracks::PREFERENCE_LIMIT)
                    .filter(|value| {
                        value
                            .as_str()
                            .is_some_and(|id| tracks::valid_audio(Platform::Linux, id))
                    })
                    .cloned()
                    .collect(),
            )
        } else {
            json!([])
        };
        let mut selection = Selection::new(request, Caps::new(request), requested, preferences);
        let deadline = start + REQUEST;
        let sponsor = !selection.inspect();
        let mut outcome = rpc.attempt(
            "fast",
            deadline.min(start + FAST),
            &mut selection,
            if request["refresh"] == true {
                InventoryMode::Refresh
            } else {
                InventoryMode::Normal
            },
            sponsor,
        )?;
        let rejected = outcome.reason == "stream-rejected";
        if rejected {
            rpc.timing["fallback"] = outcome.reason.into();
            let fresh = rpc.attempt(
                "fresh",
                deadline.min(Instant::now() + FAST),
                &mut selection,
                InventoryMode::Normal,
                false,
            )?;
            outcome = Outcome {
                reason: fresh.reason,
                failure: fresh.failure.or(outcome.failure),
            };
        }
        let Outcome {
            reason,
            mut failure,
        } = outcome;
        if failure.as_ref().is_some_and(Failure::terminal) {
            return Ok(failure.unwrap().response);
        }
        let mut downgrade = "";
        if matches!(
            reason,
            "no-streams"
                | "partial-result"
                | "reduced-formats"
                | "solver"
                | "timeout"
                | "stream-rejected"
                | "temporary"
        ) && !selection.target_met()
        {
            if rpc.timing["fallback"].is_null() {
                rpc.timing["fallback"] = reason.into();
            }
            let soft_audio =
                selection.quality_met() && !selection.audio_met() && reason != "stream-rejected";
            let skip_full = request["skipFull"] == true;
            let upgrade_cooldown = request["probeHdr"] != true
                && self
                    .upgrade_retry_at
                    .get()
                    .is_some_and(|retry| retry > Instant::now());
            let profiles = if reason == "temporary" {
                // One normal extraction after a transport or server failure.
                // Do not renew a signed URL that was never offered or probed.
                &[Profile::Full][..]
            } else if soft_audio {
                Fallback::Preference.profiles()
            } else if rejected {
                Fallback::Replacement.profiles()
            } else {
                Fallback::Playback.profiles()
            };
            for &profile in profiles {
                if selection.target_met() || (soft_audio && skip_full) {
                    break;
                }
                let playable = selection.playable();
                let needs_audio = selection.needs_audio();
                let optional = playable && !needs_audio;
                let mut mode = InventoryMode::Normal;
                let budget = if profile == Profile::Recovery {
                    if playable && !(needs_audio || soft_audio) {
                        continue;
                    }
                    if playable { UPGRADE } else { FAST }
                } else {
                    let blocked = if optional && skip_full {
                        Some(("cooldown", "cooldown"))
                    } else if self.cooling_down() || (optional && upgrade_cooldown) {
                        Some(("full-timeout", "cooldown"))
                    } else if rpc.state.unavailable {
                        Some(("runtime-unavailable", "runtime-unavailable"))
                    } else {
                        None
                    };
                    if let Some((reason, outcome)) = blocked {
                        downgrade = reason;
                        rpc.timing["fullOutcome"] = outcome.into();
                        if !rpc.state.has("full") {
                            continue;
                        }
                        // A recent full inventory can still be useful, but it
                        // must not turn into a network request if it expires.
                        mode = InventoryMode::Cached;
                    }
                    if playable { UPGRADE } else { FULL }
                };
                let result = rpc.attempt(
                    profile.name(),
                    deadline.min(Instant::now() + budget),
                    &mut selection,
                    mode,
                    false,
                )?;
                if result.reason == "uncached" {
                    continue;
                }
                if result.failure.as_ref().is_some_and(Failure::terminal) {
                    return Ok(result.failure.unwrap().response);
                }
                failure = result.failure.or(failure);
                if profile == Profile::Full {
                    if result.reason == "timeout"
                        && !selection.infos.iter().any(|info| info.profile == "full")
                    {
                        if n(&rpc.timing["fullSolverRuns"]) > 0. {
                            self.retry_at.set(Some(Instant::now() + SOLVER_BACKOFF));
                        } else if optional {
                            // Even the pre-solver part can outlast the short
                            // upgrade budget. Don't make successive playable
                            // requests pay that budget; keep essential retries.
                            self.upgrade_retry_at
                                .set(Some(Instant::now() + UPGRADE_BACKOFF));
                        }
                    }
                    downgrade = match result.reason {
                        "inventory-limited" | "no-streams" => "inventory-limited",
                        "stream-rejected" => "stream-rejected",
                        "timeout" => "full-timeout",
                        "solver" | "partial-result" => "full-solver",
                        "network" | "temporary" => "full-network",
                        "runtime-unavailable" => "runtime-unavailable",
                        _ => "full-unavailable",
                    };
                }
                if matches!(result.reason, "http-rejected" | "unavailable" | "metadata") {
                    break;
                }
            }
        }
        if !selection.playable() {
            if let Some(id) = requested
                && !selection.infos.is_empty()
                && !selection.contains_audio(id)
            {
                return Ok(Failure::new(
                    "audio-track-unavailable",
                    "audio-track-unavailable",
                    "The selected YouTube audio track is not available.",
                )
                .response);
            }
            return Ok(failure
                .unwrap_or_else(|| {
                    Failure::new(
                        "no-streams",
                        "no-streams",
                        "YouTube did not offer compatible playback formats.",
                    )
                })
                .response);
        }
        let (profile, audio) = selection.names();
        rpc.timing["selectedProfile"] = profile.into();
        if let Some(audio) = audio {
            rpc.timing["selectedAudioProfile"] = audio.into();
        }
        let mut result = selection.result(rpc.id, &rpc.state.version);
        result["audioFallback"] = (!selection.audio_met()).into();
        if !selection.audio_only() {
            result["qualityDowngrade"] = if selection.quality_met() {
                ""
            } else if downgrade.is_empty() {
                "inventory-limited"
            } else {
                downgrade
            }
            .into();
        }
        if !selection.inspect() && n(&result["duration"]) > 0. {
            let mut segments =
                (rpc.worker)(&json!({"op":"sponsor","id":rpc.id,"duration":result["duration"]}))?;
            if let Some(fields) = segments.as_object_mut().filter(|fields| !fields.is_empty()) {
                result.as_object_mut().unwrap().append(fields);
            } else {
                result["segmentsPending"] = true.into();
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "abcdefghijk";
    const AUDIO: &str = "https://r1.googlevideo.com/videoplayback?itag=140&clen=1024&xtags=lang%3Den%3Aacont%3Doriginal";
    const HD: &str = "https://r1.googlevideo.com/videoplayback?itag=137";
    const HDR: &str = "https://r2.googlevideo.com/videoplayback?itag=337";
    const DUB: &str =
        "https://r2.googlevideo.com/videoplayback?itag=140&xtags=lang%3Dfr%3Aacont%3Ddubbed";

    fn table(formats: Value) -> Value {
        json!({"runtimeAvailable":true,"info":{"id":ID,"title":"Fixture","duration":120,
            "availability":"public","formats":formats}})
    }

    fn audio(url: &str, language: &str) -> Value {
        json!({"url":url,"format_id":"140","acodec":"mp4a.40.2","vcodec":"none",
            "language":language,"protocol":"https","ext":"m4a"})
    }

    fn video(url: &str, format: &str, codec: &str, width: u64, height: u64) -> Value {
        json!({"url":url,"format_id":format,"acodec":"none","vcodec":codec,"width":width,
            "height":height,"fps":30,"dynamic_range":"HDR10","format_note":"HDR10",
            "protocol":"https","ext":"webm"})
    }

    #[test]
    fn hdr_upgrade_reuses_verified_audio_and_keeps_legacy_byte_cache_key() {
        let request = json!({"op":"resolve","id":ID,"mode":"video"});
        let mut verified_audio = 0;
        let result = Resolver::default()
            .resolve(&request, |request| match request["op"].as_str().unwrap() {
                "inventory" if request["profile"] == "fast" => Ok(table(json!([
                    video(HD, "137", "avc1.640028", 1920, 1080),
                    audio(AUDIO, "en")
                ]))),
                "inventory" if request["profile"] == "full" => Ok(table(json!([video(
                    HDR,
                    "337",
                    "vp09.02.51.10.01.09.18",
                    3840,
                    2160
                )]))),
                "verify" => {
                    if request["url"] == AUDIO {
                        verified_audio += 1;
                    }
                    Ok(json!({"status":200}))
                }
                "sponsor" => Ok(json!({"segmentsPending":true})),
                _ => panic!("unexpected worker operation"),
            })
            .unwrap();
        assert_eq!(result["video"], HDR);
        assert_eq!(result["hdrType"], "hlg");
        assert_eq!(result["audio"], AUDIO);
        assert_eq!(
            result["audioCacheId"],
            "e13df1fe2a6636c5ccddafb9f45a3c25221f9c905933b09d9c62a2d73f432881"
        );
        assert_eq!(verified_audio, 1);
    }

    fn at_rate(mut format: Value, fps: f64) -> Value {
        format["fps"] = fps.into();
        format
    }

    fn philips(prefer_fps: bool) -> Value {
        json!({"op":"resolve","id":ID,"mode":"video","prefer_fps":prefer_fps,
            "caps":{"hdr10":true,"hlg":true,"avc":[30,60,60,60,60,60,30.34],
                "vp9":[0,30,30,30,30,30,30],"hevc":[60,60,60,60,60,60,32.24],
                "hevc-10":[60,60,60,60,60,60,32.24],"audio":["aac"]}})
    }

    fn sdr(mut format: Value, fps: f64) -> Value {
        format["dynamic_range"] = "SDR".into();
        format["format_note"] = "".into();
        if format["vcodec"].as_str().unwrap().starts_with("avc1") {
            format["ext"] = "mp4".into();
        }
        at_rate(format, fps)
    }

    const HD60: &str = "https://r1.googlevideo.com/videoplayback?itag=299";
    const UHD: &str = "https://r1.googlevideo.com/videoplayback?itag=313";

    fn avc60(url: &str) -> Value {
        sdr(video(url, "299", "avc1.64002a", 1920, 1080), 60.)
    }

    #[test]
    fn philips_finishes_verified_1080p60_without_a_speculative_upgrade() {
        let replacement = "https://r2.googlevideo.com/videoplayback?itag=299";
        for renew in [false, true] {
            let mut verified = Vec::new();
            let result = Resolver::default()
                .resolve(&philips(true), |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => {
                        let mut formats = vec![avc60(HD60), audio(AUDIO, "en")];
                        if !renew {
                            formats.push(sdr(video(UHD, "313", "vp09.00.51.08", 3840, 2160), 30.));
                        }
                        Ok(table(json!(formats)))
                    }
                    "inventory" if renew && request["profile"] == "fresh" => {
                        Ok(table(json!([avc60(replacement), audio(AUDIO, "en")])))
                    }
                    "verify" => {
                        let url = request["url"].as_str().unwrap();
                        let result = if renew && url == HD60 {
                            json!({"status":403,"reason":"stream-rejected"})
                        } else {
                            json!({"status":200})
                        };
                        verified.push(url.to_owned());
                        Ok(result)
                    }
                    "renew" if renew => Ok(json!({})),
                    "sponsor" => Ok(json!({"segmentsPending":true})),
                    _ => panic!("verified 1080p60 shouldn't wait for another inventory"),
                })
                .unwrap();
            assert_eq!(result["video"], if renew { replacement } else { HD60 });
            assert_eq!(result["audio"], AUDIO);
            assert_eq!(result["qualityDowngrade"], "");
            assert_eq!(
                verified,
                if renew { vec![HD60, replacement, AUDIO] } else { vec![HD60, AUDIO] }
            );
        }
    }

    #[test]
    fn recovered_video_still_looks_for_a_preferred_dub_without_invoking_full() {
        let replacement = "https://r2.googlevideo.com/videoplayback?itag=299";
        for dub_available in [true, false] {
            let mut request = philips(true);
            request["audio_preferences"] = json!(["audio_fr_dub"]);
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => {
                        Ok(table(json!([avc60(HD60)])))
                    }
                    "inventory" if request["profile"] == "fresh" => {
                        Ok(table(json!([avc60(replacement), audio(AUDIO, "en")])))
                    }
                    "inventory" if request["profile"] == "recovery" => {
                        Ok(table(if dub_available {
                            json!([audio(DUB, "fr")])
                        } else {
                            json!([])
                        }))
                    }
                    "verify" if request["url"] == HD60 => {
                        Ok(json!({"status":403,"reason":"stream-rejected"}))
                    }
                    "verify" => Ok(json!({"status":200})),
                    "renew" => Ok(json!({})),
                    "sponsor" => Ok(json!({"segmentsPending":true})),
                    _ => panic!("missing optional audio preference shouldn't invoke full"),
                })
                .unwrap();
            assert_eq!(result["video"], replacement);
            assert_eq!(result["audio"], if dub_available { DUB } else { AUDIO });
            assert_eq!(result["audioFallback"], !dub_available);
            assert_eq!(result["qualityDowngrade"], "");
        }
    }

    #[test]
    fn philips_can_upgrade_to_4k_sdr_at_the_upload_rate() {
        for prefer_fps in [false, true] {
            for (fps, upgrade) in [(23.976, false), (29.97, true)] {
                let result = Resolver::default()
                    .resolve(&philips(prefer_fps), |request| match request["op"].as_str().unwrap() {
                        "inventory" if request["profile"] == "fast" => {
                            let (url, format, codec, width, height) = if upgrade {
                                (HD, "137", "avc1.640028", 1920, 1080)
                            } else {
                                (UHD, "313", "vp09.00.51.08", 3840, 2160)
                            };
                            Ok(table(json!([
                                sdr(video(url, format, codec, width, height), fps), audio(AUDIO, "en")
                            ])))
                        }
                        "inventory" if upgrade && request["profile"] == "full" => Ok(table(json!([
                            sdr(video(UHD, "313", "vp09.00.51.08", 3840, 2160), fps)
                        ]))),
                        "verify" => Ok(json!({"status":200})),
                        "sponsor" => Ok(json!({"segmentsPending":true})),
                        _ => panic!("4K SDR shouldn't wait for an unoffered HDR codec"),
                    })
                    .unwrap();
                assert_eq!(result["video"], UHD);
                assert_eq!(result["hdr"], false);
                assert_eq!(result["fps"], fps);
                assert_eq!(result["qualityDowngrade"], "");
            }
        }
    }

    #[test]
    fn philips_recovers_an_actually_offered_hevc_upgrade() {
        let hevc = "https://r1.googlevideo.com/videoplayback?test=hevc";
        let replacement = "https://r2.googlevideo.com/videoplayback?test=hevc";
        let offered = |url| {
            let mut format = at_rate(video(url, "hevc", "hvc1.2.4.L153.B0", 2560, 1440), 60.);
            format["ext"] = "mp4".into();
            format
        };
        let result = Resolver::default()
            .resolve(&philips(true), |request| match request["op"].as_str().unwrap() {
                "inventory" if request["profile"] == "fast" => {
                    Ok(table(json!([avc60(HD60), offered(hevc), audio(AUDIO, "en")])))
                }
                "inventory" if request["profile"] == "fresh" => {
                    Ok(table(json!([offered(replacement)])))
                }
                "verify" if request["url"] == hevc => {
                    Ok(json!({"status":403,"reason":"stream-rejected"}))
                }
                "verify" => Ok(json!({"status":200})),
                "renew" => Ok(json!({})),
                "sponsor" => Ok(json!({"segmentsPending":true})),
                _ => panic!("recoverable HEVC upgrade shouldn't require full extraction"),
            })
            .unwrap();
        assert_eq!(result["video"], replacement);
        assert_eq!(result["videoCodec"], "hevc");
        assert_eq!(result["hdrType"], "hdr10");
        assert_eq!(result["audio"], AUDIO);
        assert_eq!(result["qualityDowngrade"], "");
    }

    #[test]
    fn a_capable_decoder_can_still_upgrade_to_4k60_hdr() {
        for prefer_fps in [false, true] {
            let mut request = philips(prefer_fps);
            request["caps"]["vp9-10"] = json!([60,60,60,60,60,60,60]);
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => {
                        Ok(table(json!([avc60(HD60), audio(AUDIO, "en")])))
                    }
                    "inventory" if request["profile"] == "full" => Ok(table(json!([at_rate(
                        video(HDR, "337", "vp09.02.51.10.01.09.18", 3840, 2160),
                        59.94
                    )]))),
                    "verify" => Ok(json!({"status":200})),
                    "sponsor" => Ok(json!({"segmentsPending":true})),
                    _ => panic!("unexpected worker operation"),
                })
                .unwrap();
            assert_eq!(result["video"], HDR);
            assert_eq!(result["hdrType"], "hlg");
            assert_eq!(result["fps"], 59.94);
            assert_eq!(result["audio"], AUDIO);
            assert_eq!(result["qualityDowngrade"], "");
        }
    }

    #[test]
    fn optional_timeout_backs_off_other_requests_without_blocking_essential_full() {
        let resolver = Resolver::default();
        for (index, scenario) in ["timeout", "cooldown", "cached", "expired", "probe", "essential"]
            .into_iter()
            .enumerate()
        {
            let id = format!("abcdefghij{index}");
            let mut request = philips(true);
            request["id"] = id.as_str().into();
            if scenario == "probe" {
                request["probeHdr"] = true.into();
            } else if scenario == "essential" {
                request["audio_track"] = "audio_fr_dub".into();
            }
            let result = resolver
                .resolve(&request, |request| {
                    let inventory = |formats| {
                        let mut response = table(formats);
                        response["info"]["id"] = id.as_str().into();
                        response
                    };
                    match request["op"].as_str().unwrap() {
                        "inventory" if request["profile"] == "fast" => {
                            let hd720 = "https://r1.googlevideo.com/videoplayback?itag=298";
                            let mut response = inventory(json!([
                                sdr(video(hd720, "298", "avc1.640020", 1280, 720), 60.),
                                audio(AUDIO, "en")
                            ]));
                            if matches!(scenario, "cached" | "expired") {
                                response["recentProfiles"] = json!(["fast", "full"]);
                            }
                            Ok(response)
                        }
                        "inventory" if request["profile"] == "full" => match scenario {
                            "timeout" => {
                                assert!(
                                    request["budgetMs"].as_u64().unwrap()
                                        <= UPGRADE.as_millis() as u64
                                );
                                Ok(json!({"reason":"timeout","errorKind":"timeout","error":"Timed out",
                                    "_timing":{"fullSolverRuns":0}}))
                            }
                            "expired" => {
                                assert_eq!(request["cacheOnly"], true);
                                Ok(json!({"reason":"uncached","recentProfiles":["fast"]}))
                            }
                            "cached" | "probe" | "essential" => {
                                assert_eq!(request["cacheOnly"], scenario == "cached");
                                let audio = if scenario == "essential" {
                                    assert!(
                                        request["budgetMs"].as_u64().unwrap()
                                            > UPGRADE.as_millis() as u64
                                    );
                                    audio(DUB, "fr")
                                } else {
                                    audio(AUDIO, "en")
                                };
                                Ok(inventory(json!([avc60(HD60), audio])))
                            }
                            _ => panic!("cooldown shouldn't launch full extraction"),
                        },
                        "verify" => Ok(json!({"status":200})),
                        "sponsor" => Ok(json!({"segmentsPending":true})),
                        _ => panic!("unexpected worker operation"),
                    }
                })
                .unwrap();
            if matches!(scenario, "timeout" | "cooldown" | "expired") {
                assert_eq!(result["height"], 720.);
                assert_eq!(result["qualityDowngrade"], "full-timeout");
                assert_eq!(
                    result["_timing"]["fullOutcome"],
                    if scenario == "timeout" { "timeout" } else { "cooldown" }
                );
            } else {
                assert_eq!(result["video"], HD60);
                assert_eq!(
                    result["audio"],
                    if scenario == "essential" { DUB } else { AUDIO }
                );
                assert_eq!(result["qualityDowngrade"], "");
            }
        }
    }

    #[test]
    fn frame_rate_priority_stops_at_the_best_playable_rate() {
        let hdr_fast = "https://r2.googlevideo.com/videoplayback?itag=339";
        for (prefer_fps, hdr_cap, expected) in
            [(false, 30., HDR), (true, 30., HD), (true, 59.94, hdr_fast)]
        {
            let request = json!({"op":"resolve","id":ID,"mode":"video","prefer_fps":prefer_fps,
                "caps":{"hdr10":true,"avc":[60,60,60,60,60,0,0],"vp9-10":[30,30,30,30,30,30,hdr_cap]}});
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => Ok(table(json!([
                        video(HDR, "337", "vp09.02.51.10", 3840, 2160),
                        at_rate(video(hdr_fast, "339", "vp09.02.51.10", 3840, 2160), 59.94),
                        at_rate(video(HD, "137", "avc1.640028", 1920, 1080), 60.),
                        audio(AUDIO, "en")
                    ]))),
                    "verify" => Ok(json!({"status":200})),
                    "sponsor" => Ok(json!({"segmentsPending":true})),
                    _ => panic!("a better playable tier is not available"),
                })
                .unwrap();
            assert_eq!(result["video"], expected);
            assert_eq!(result["qualityDowngrade"], "");
        }
    }

    #[test]
    fn frame_rate_priority_can_finish_with_a_faster_muxed_rendition() {
        let request = json!({"op":"resolve","id":ID,"mode":"video","prefer_fps":true,
            "caps":{"hdr10":true,"avc":[60,60,60,60,60,0,0],"vp9-10":[30,30,30,30,30,30,30]}});
        let mut muxed = at_rate(video(HD, "137", "avc1.640028", 1920, 1080), 60.);
        muxed["acodec"] = "mp4a.40.2".into();
        muxed["ext"] = "mp4".into();
        let result = Resolver::default()
            .resolve(&request, |request| match request["op"].as_str().unwrap() {
                "inventory" if request["profile"] == "fast" => Ok(table(json!([
                    video(HDR, "337", "vp09.02.51.10", 3840, 2160),
                    muxed,
                    audio(AUDIO, "en")
                ]))),
                "verify" => Ok(json!({"status":200})),
                "sponsor" => Ok(json!({"segmentsPending":true})),
                _ => panic!("a better playable tier is not available"),
            })
            .unwrap();
        assert_eq!(result["video"], HD);
        assert_eq!(result["audio"], "");
        assert_eq!(result["qualityDowngrade"], "");
    }

    #[test]
    fn frame_rate_priority_preserves_sdr_and_resolution_caps() {
        let uhd = "https://r1.googlevideo.com/videoplayback?itag=315";
        for (max_height, expected) in [(0, "315"), (1080, "137")] {
            let request = json!({"op":"resolve","id":ID,"mode":"video-only","prefer_fps":true,
                "maxHeight":max_height,"caps":{"hdr10":false,"hlg":false,
                "avc":[60,60,60,60,60,0,0],"vp9":[60,60,60,60,60,60,60],"vp9-10":[60,60,60,60,60,60,60]}});
            let mut sdr = at_rate(video(uhd, "315", "vp09.00.51.08", 3840, 2160), 59.94);
            sdr["format_note"] = "2160p60".into();
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => Ok(table(json!([
                        at_rate(video(HDR, "337", "vp09.02.51.10", 3840, 2160), 60.),
                        sdr,
                        at_rate(video(HD, "137", "avc1.640028", 1920, 1080), 60.)
                    ]))),
                    "verify" => Ok(json!({"status":200})),
                    _ => panic!("a better playable tier is not available"),
                })
                .unwrap();
            assert_eq!(result["video"]["format"], expected);
            assert_eq!(result["video"]["hdr"], false);
        }
    }

    #[test]
    fn frame_rate_priority_upgrades_reduced_inventory_without_probing_complete_30_fps() {
        let sd = "https://r1.googlevideo.com/videoplayback?itag=136";
        for (width, height, expect_upgrade) in [(1280, 720, true), (1920, 1080, false)] {
            let request = json!({"op":"resolve","id":ID,"mode":"video-only","prefer_fps":true,
                "caps":{"avc":[60,60,60,60,60,0,0]}});
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => {
                        let fast = video(sd, "136", "avc1.640028", width, height);
                        Ok(table(json!([fast])))
                    }
                    "inventory" if expect_upgrade && request["profile"] == "full" => {
                        assert!(
                            request["budgetMs"].as_u64().unwrap() <= UPGRADE.as_millis() as u64
                        );
                        Ok(table(json!([at_rate(
                            video(HD, "137", "avc1.640028", 1920, 1080),
                            60.
                        )])))
                    }
                    "verify" => Ok(json!({"status":200})),
                    _ => panic!("unexpected worker operation"),
                })
                .unwrap();
            assert_eq!(
                result["video"]["fps"],
                if expect_upgrade { 60. } else { 30. }
            );
            assert_eq!(result["qualityDowngrade"], "");
        }
    }

    #[test]
    fn unmatched_dub_preference_uses_the_lightweight_catalog() {
        let request =
            json!({"op":"resolve","id":ID,"mode":"audio","audio_preferences":["audio_fr_dub"]});
        let result = Resolver::default()
            .resolve(&request, |request| match request["op"].as_str().unwrap() {
                "inventory" if request["profile"] == "fast" => {
                    Ok(table(json!([audio(AUDIO, "en")])))
                }
                "inventory" if request["profile"] == "recovery" => {
                    Ok(table(json!([audio(DUB, "fr")])))
                }
                "verify" => Ok(json!({"status":200})),
                "sponsor" => Ok(json!({"segmentsPending":true})),
                _ => panic!("language upgrade unexpectedly used the solver"),
            })
            .unwrap();
        assert_eq!(result["audio"], DUB);
        assert_eq!(result["default_audio_id"], "audio_en_original");
        assert_eq!(result["audio_track"], "audio_fr_dub");
        assert_eq!(result["audioFallback"], false);
    }

    #[test]
    fn inventory_denials_and_permanent_failures_stop_without_probing_media() {
        for (reason, kind, status) in [
            ("verification", "access", None),
            ("rate", "access", Some(429)),
            ("restricted", "access", None),
            ("http-rejected", "rejected", Some(403)),
            ("metadata", "metadata", None),
            ("unavailable", "unavailable", None),
            ("metadata", "network", None),
        ] {
            for (op, profile) in [("resolve", "fast"), ("tracks", "full")] {
                let request = json!({"op":op,"id":ID,"mode":"audio"});
                let mut attempted = false;
                let result = Resolver::default()
                    .resolve(&request, |request| {
                        assert!(!std::mem::replace(&mut attempted, true));
                        assert_eq!(request["op"], "inventory");
                        assert_eq!(request["profile"], profile);
                        let mut result = json!({"reason":reason,"errorKind":kind,"error":"Not playable"});
                        if let Some(status) = status {
                            result["_timing"] = json!({(format!("{profile}ExtractStatus")):status});
                        }
                        Ok(result)
                    })
                    .unwrap();
                assert_eq!(result["errorKind"], kind);
                let timing = &result["_timing"];
                assert_eq!(timing[format!("{profile}Outcome")], reason);
                assert_eq!(timing[format!("{profile}ExtractStatus")], json!(status));
                assert!(timing[format!("{profile}HeadMs")].is_null());
                assert!(timing["fallback"].is_null());
            }
        }
    }

    #[test]
    fn restricted_metadata_is_not_probed_even_if_it_contains_a_signed_url() {
        for (key, value) in [
            ("availability", json!("subscriber_only")),
            ("age_limit", json!(18)),
            ("has_drm", json!(true)),
        ] {
            let request = json!({"op":"resolve","id":ID,"mode":"audio"});
            let mut attempted = false;
            let result = Resolver::default()
                .resolve(&request, |request| {
                    assert!(!std::mem::replace(&mut attempted, true));
                    assert_eq!(request["op"], "inventory");
                    let mut result = table(json!([audio(AUDIO, "en")]));
                    result["info"][key] = value.clone();
                    Ok(result)
                })
                .unwrap();
            assert_eq!(result["errorKind"], "access");
            assert_eq!(result["_timing"]["fastOutcome"], "restricted");
        }
    }

    #[test]
    fn temporary_metadata_failure_gets_one_normal_extraction_not_a_url_renewal() {
        let request = json!({"op":"resolve","id":ID,"mode":"audio"});
        for recovered in [false, true] {
            let mut profiles = Vec::new();
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" => {
                        let profile = request["profile"].as_str().unwrap();
                        let count = profiles.len();
                        assert!(count < 2);
                        profiles.push(profile.to_owned());
                        if count == 1 && recovered {
                            Ok(table(json!([audio(AUDIO, "en")])))
                        } else {
                            Ok(json!({"runtimeAvailable":true,"reason":"temporary","errorKind":"network",
                                "error":"YouTube could not provide metadata (HTTP 503)."}))
                        }
                    }
                    "verify" if recovered => Ok(json!({"status":200})),
                    "sponsor" if recovered => Ok(json!({"segmentsPending":true})),
                    _ => panic!("unexpected worker operation"),
                })
                .unwrap();
            assert_eq!(profiles, ["fast", "full"]);
            let timing = &result["_timing"];
            assert_eq!(timing["fallback"], "temporary");
            assert!(timing["fastHeadMs"].is_null());
            if recovered {
                assert_eq!(result["audio"], AUDIO);
                assert_eq!(timing["selectedProfile"], "full");
            } else {
                assert_eq!(result["errorKind"], "network");
                assert!(timing["fullHeadMs"].is_null());
            }
        }
    }

    #[test]
    fn explicit_media_denials_do_not_trigger_url_renewal() {
        let request = json!({"op":"resolve","id":ID,"mode":"audio"});
        for (status, reason, kind) in [
            (401, "http-rejected", "rejected"),
            (403, "http-rejected", "rejected"),
            (429, "rate", "access"),
            (451, "restricted", "access"),
        ] {
            let mut tried_head = false;
            let result = Resolver::default()
                .resolve(&request, |request| match request["op"].as_str().unwrap() {
                    "inventory" if request["profile"] == "fast" => {
                        Ok(table(json!([audio(AUDIO, "en")])))
                    }
                    "verify" => {
                        assert!(!std::mem::replace(&mut tried_head, true));
                        Ok(json!({"status":status,"reason":reason}))
                    }
                    _ => panic!("unexpected worker operation"),
                })
                .unwrap();
            assert_eq!(result["errorKind"], kind);
            assert_eq!(result["_timing"]["fastOutcome"], reason);
            assert_eq!(result["_timing"]["fastAudioHead"], status);
            assert!(result["_timing"]["fastExtractStatus"].is_null());
        }
    }

    #[test]
    fn authorization_denial_on_an_upgrade_does_not_discard_verified_public_tracks() {
        let request = json!({"op":"resolve","id":ID,"mode":"video"});
        let mut denied = false;
        let result = Resolver::default()
            .resolve(&request, |request| match request["op"].as_str().unwrap() {
                "inventory" if request["profile"] == "fast" => Ok(table(json!([
                    video(HD, "137", "avc1.640028", 1920, 1080),
                    audio(AUDIO, "en")
                ]))),
                "inventory" if request["profile"] == "full" => Ok(table(json!([video(
                    HDR, "337", "vp09.02.51.10.01.09.18", 3840, 2160
                )]))),
                "verify" if request["url"] == HDR => {
                    assert!(!std::mem::replace(&mut denied, true));
                    Ok(json!({"status":401,"reason":"http-rejected"}))
                }
                "verify" => {
                    assert!(!denied);
                    Ok(json!({"status":200}))
                }
                "sponsor" => Ok(json!({"segmentsPending":true})),
                _ => panic!("unexpected worker operation"),
            })
            .unwrap();
        assert_eq!(result["video"], HD);
        assert_eq!(result["audio"], AUDIO);
        assert_eq!(result["_timing"]["fullOutcome"], "http-rejected");
        assert_eq!(result["_timing"]["fullVideoHead"], 401);
    }

    #[test]
    fn rejected_signed_url_is_not_rechecked_and_recovery_precedes_solver() {
        let request = json!({"op":"resolve","id":ID,"mode":"audio"});
        let mut rejected = false;
        let result = Resolver::default()
            .resolve(&request, |request| match request["op"].as_str().unwrap() {
                "inventory" if matches!(request["profile"].as_str(), Some("fast" | "fresh")) => {
                    Ok(table(json!([audio(AUDIO, "en")])))
                }
                "inventory" if request["profile"] == "recovery" => {
                    Ok(table(json!([audio(DUB, "fr")])))
                }
                "verify" if request["url"] == AUDIO => {
                    assert!(!std::mem::replace(&mut rejected, true));
                    Ok(json!({"status":403,"reason":"stream-rejected"}))
                }
                "verify" if request["url"] == DUB => Ok(json!({"status":200})),
                "sponsor" => Ok(json!({"segmentsPending":true})),
                _ => panic!("unexpected worker operation"),
            })
            .unwrap();
        assert_eq!(result["audio"], DUB);
        assert_eq!(result["_timing"]["selectedProfile"], "recovery");
        assert_eq!(result["_timing"]["fastOutcome"], "stream-rejected");
        assert_eq!(result["_timing"]["fastAudioHead"], 403);
        assert!(result["_timing"]["fastExtractStatus"].is_null());
    }
}

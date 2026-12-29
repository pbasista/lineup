mod extract;
mod media;
mod network;
mod preferences;
mod preview;
mod sponsor;
mod subtitles;

pub(crate) use media::{VideoPolicy, audio_codec, h264_codec};
pub(crate) use network::PublicDns;
pub(crate) use preferences::{
    audio_preference, audio_priority, preferred_subtitle, valid_audio_preference,
    valid_subtitle_preference,
};
pub(crate) use preview::{PlaylistMetadata, PreviewMetadata, playlist_preview, preview_metadata};
pub(crate) use sponsor::SponsorSegment;
pub(crate) use subtitles::subtitle;

use std::{
    collections::VecDeque,
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{Instant as Deadline, timeout_at},
};
use url::Url;

use extract::Profile;

const MAX_URL: usize = 8192;
const TABLE_TTL: Duration = Duration::from_secs(300);
const SPECULATION_BACKOFF: Duration = Duration::from_secs(120);
pub(crate) const VIDEO_DETAIL_FIELDS: [&str; 4] =
    ["upload_date", "view_count", "like_count", "dislike_count"];

#[derive(Serialize)]
struct Link {
    id: String,
    start: f64,
    list: bool,
    url: String,
}

fn token(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn video_id(value: &str) -> bool {
    value.len() == 11 && token(value)
}

fn playlist_id(value: &str) -> bool {
    value == "RDMM"
        || (value.len() <= 128
            && token(value)
            && [
                "PL", "RD", "UU", "OLAK5uy_", "FL", "LL", "UL", "PU", "TL", "EC",
            ]
            .iter()
            .any(|prefix| {
                value
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.len() >= 10)
            }))
}

fn seconds(value: &str) -> Option<f64> {
    fn decimal(value: &str) -> Option<f64> {
        (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            .then(|| value.parse::<f64>().ok())?
    }
    let total = if let Some(total) = decimal(value) {
        total
    } else {
        let mut total = 0.0;
        let mut previous = 3601;
        let mut start = 0;
        for (i, b) in value.bytes().enumerate() {
            let unit = match b {
                b'0'..=b'9' | b'.' => continue,
                b'h' => 3600,
                b'm' => 60,
                b's' => 1,
                _ => return None,
            };
            if unit >= previous {
                return None;
            }
            total += decimal(&value[start..i])? * f64::from(unit);
            previous = unit;
            start = i + 1;
        }
        if start == 0 || start != value.len() {
            return None;
        }
        total
    };
    (total <= 365.0 * 24.0 * 3600.0).then_some(total)
}

fn parse_link(input: &str, entire_playlist: bool) -> Result<Link> {
    let input = input.trim();
    ensure!(
        input.len() <= MAX_URL
            && !input.contains(['\\', '@'])
            && !input.bytes().any(|b| b.is_ascii_control()),
        "Invalid YouTube URL"
    );
    let url = Url::parse(input).map_err(|_| anyhow::anyhow!("Enter a complete YouTube URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Invalid YouTube URL"
    );
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let (path_id, is_playlist_path) = match url.host_str() {
        Some("youtu.be") => (path.strip_prefix('/'), false),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com") => {
            match path {
                "/watch" => (None, false),
                "/playlist" => (None, true),
                _ => {
                    let id = ["/shorts/", "/live/", "/embed/"]
                        .iter()
                        .find_map(|prefix| path.strip_prefix(prefix));
                    ensure!(id.is_some(), "Unsupported YouTube link");
                    (id, false)
                }
            }
        }
        _ => bail!("Only YouTube links are supported"),
    };
    let (mut video, mut list, mut t, mut start, mut time_continue) = (None, None, None, None, None);
    for (name, value) in url.query_pairs() {
        let field = match name.as_ref() {
            "v" => &mut video,
            "list" => &mut list,
            "t" => &mut t,
            "start" => &mut start,
            "time_continue" => &mut time_continue,
            _ => continue,
        };
        ensure!(
            field.replace(value).is_none(),
            "Duplicate YouTube link parameter"
        );
    }
    let video = if is_playlist_path {
        None
    } else if let Some(id) = path_id {
        ensure!(video_id(id), "Invalid YouTube video ID");
        Some(id)
    } else {
        video.as_deref()
    };
    if is_playlist_path || entire_playlist || video.is_none() {
        let id = list
            .as_deref()
            .filter(|id| playlist_id(id))
            .ok_or_else(|| anyhow::anyhow!("Link does not contain a supported YouTube playlist"))?;
        return Ok(Link {
            id: id.into(),
            start: 0.0,
            list: true,
            url: format!("https://www.youtube.com/playlist?list={id}"),
        });
    }
    let id = video
        .filter(|id| video_id(id))
        .ok_or_else(|| anyhow::anyhow!("Invalid YouTube video ID"))?;
    let start = t
        .as_deref()
        .or(start.as_deref())
        .or(time_continue.as_deref())
        .or_else(|| url.fragment().and_then(|f| f.strip_prefix("t=")))
        .map(|value| seconds(value).ok_or_else(|| anyhow::anyhow!("Invalid YouTube start time")))
        .transpose()?
        .unwrap_or(0.0);
    let mut url = format!("https://www.youtube.com/watch?v={id}");
    if start > 0.0 {
        use std::fmt::Write;
        write!(url, "&t={start}").expect("writing to String cannot fail");
    }
    Ok(Link {
        id: id.into(),
        start,
        list: false,
        url,
    })
}

pub fn parse(url: &str, playlist: bool) -> Result<Value> {
    Ok(serde_json::to_value(parse_link(url, playlist)?)?)
}

const PROFILES: [Profile; 3] = [Profile::Fast, Profile::Recovery, Profile::Full];

struct Table {
    resolved: Instant,
    info: Arc<Value>,
}

// Keep only the current and prefetched videos. Do not discard one client's
// working streams when another supplies supplemental audio or captions.
struct Tables {
    id: String,
    profiles: [Option<Table>; PROFILES.len()],
    probed: bool,
    selected: Option<Profile>,
}

#[derive(Default)]
struct Recent {
    profiles: [Option<Arc<Value>>; PROFILES.len()],
    probed: bool,
    selected: Option<Profile>,
}

impl Recent {
    fn get(&self, profile: Profile) -> Option<&Value> {
        self.profiles[profile as usize].as_deref()
    }

    fn extend_catalog(&self, tracks: &mut Value, id: &str, except: Option<Profile>) {
        for profile in PROFILES {
            if Some(profile) != except
                && let Some(info) = self.get(profile)
            {
                merge_track_catalog(tracks, media::tracks(info, id));
            }
        }
    }
}

#[derive(Default)]
struct ResolverState {
    tables: VecDeque<Tables>,
    backoff: Option<(Instant, extract::Terminal)>,
}

#[derive(Clone, Default)]
pub struct Resolver {
    state: Arc<Mutex<ResolverState>>,
    primer: extract::Primer,
}

fn public_vod(info: &Value) -> bool {
    matches!(info["availability"].as_str(), Some("public" | "unlisted"))
        && matches!(
            info["live_status"].as_str(),
            None | Some("not_live" | "was_live")
        )
}

pub(crate) fn merge_track_catalog(current: &mut Value, previous: Value) {
    // Keep current URLs on duplicates; either client can expose tracks the
    // other does not. Reuse an incoming or previous array when one is empty.
    let Value::Object(previous) = previous else {
        return;
    };
    for (kind, old) in previous {
        let Value::Array(old) = old else {
            continue;
        };
        if let Some(new) = current[&kind].as_array_mut().filter(|new| !new.is_empty()) {
            let count = new.len();
            for track in old {
                let id = &track["id"];
                if !new[..count].iter().any(|entry| &entry["id"] == id) {
                    new.push(track);
                }
            }
        } else {
            current[kind] = Value::Array(old);
        }
    }
}

pub(crate) fn terminal_extraction(error: &anyhow::Error) -> bool {
    error.is::<extract::Terminal>()
}

pub(crate) fn blocks_speculation(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<extract::Terminal>()
        .is_some_and(|terminal| terminal.limits_speculation())
}

pub(crate) fn reusable_media(media: &Value, allow_unknown_expiry: bool) -> bool {
    let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
        return false;
    };
    ["audio", "video"].iter().all(|&track| {
        media[track].is_null()
            || media[track]["expires"]
                .as_u64()
                .map_or(allow_unknown_expiry, |end| end > now.as_secs() + 90)
    })
}

enum Rejected {
    Expired,
    Unavailable(anyhow::Error),
}

struct Selection<'a> {
    link: &'a Link,
    settings: &'a Value,
    device: &'a Value,
    wants_video: bool,
    best: Option<(Profile, Value)>,
    other_tracks: Value,
}

impl<'a> Selection<'a> {
    fn new(link: &'a Link, settings: &'a Value, device: &'a Value) -> Self {
        Self {
            link,
            settings,
            device,
            wants_video: VideoPolicy::requested(settings, device),
            best: None,
            other_tracks: Value::Null,
        }
    }

    fn enough(&self, selected: &Value) -> bool {
        !self.wants_video || !selected["video"].is_null()
    }

    fn has_playback(&self) -> bool {
        self.best
            .as_ref()
            .is_some_and(|(_, selected)| self.enough(selected))
    }

    fn rank(&self, selected: &Value) -> (bool, u8) {
        (
            self.enough(selected),
            media::audio_score(self.settings, selected),
        )
    }

    fn consider(
        &mut self,
        profile: Profile,
        info: &Value,
        diagnostic: &[u8],
        allow_unknown_expiry: bool,
    ) -> std::result::Result<(), Rejected> {
        let mut selected = match media::select(self.link, info, self.settings, self.device) {
            Ok(selected) => selected,
            Err(error) => {
                merge_track_catalog(&mut self.other_tracks, media::tracks(info, &self.link.id));
                return Err(Rejected::Unavailable(
                    if error.is::<media::AudioTrackUnavailable>() {
                        error
                    } else {
                        extract::diagnostic(diagnostic).unwrap_or(error)
                    },
                ));
            }
        };
        if !reusable_media(&selected, allow_unknown_expiry) {
            merge_track_catalog(&mut self.other_tracks, selected["tracks"].take());
            return Err(Rejected::Expired);
        }

        // Never trade playable video for a better language match. At equal
        // rank prefer the first client, but keep both catalogs.
        let mut candidate = (profile, selected);
        let better = self
            .best
            .as_ref()
            .is_some_and(|(_, current)| self.rank(&candidate.1) > self.rank(current));
        if let Some(current) = &mut self.best {
            if better {
                std::mem::swap(current, &mut candidate);
            }
            merge_track_catalog(&mut current.1["tracks"], candidate.1["tracks"].take());
        } else {
            self.best = Some(candidate);
        }
        Ok(())
    }

    fn finish(self, resolver: &Resolver, full: bool) -> Option<Value> {
        self.best
            .map(|best| resolver.finish_selection(&self.link.id, best, self.other_tracks, full))
    }
}

impl Resolver {
    pub(crate) async fn prime(&self, tool: &Path) -> Result<()> {
        extract::prime(&self.primer, tool).await
    }

    pub(crate) fn discard_prime(&self) {
        self.primer.discard();
    }

    pub(crate) fn prime_ready(&self) -> bool {
        self.primer.is_ready()
    }

    pub(crate) fn prime_pressured(&self) -> bool {
        self.primer.pressured()
    }

    pub(crate) fn maintain_prime(&self, tool: Option<&Path>) -> bool {
        self.primer.maintain(tool)
    }

    fn speculation_gate(&self) -> Option<extract::Terminal> {
        self.state
            .lock()
            .unwrap()
            .backoff
            .filter(|(until, _)| Instant::now() < *until)
            .map(|(_, error)| error)
    }

    pub(crate) fn can_speculate(&self) -> bool {
        self.speculation_gate().is_none()
    }

    fn recent(&self, id: &str, refresh: bool) -> Option<Recent> {
        let mut state = self.state.lock().unwrap();
        let tables = &mut state.tables;
        tables.retain_mut(|video| {
            for table in &mut video.profiles {
                if table
                    .as_ref()
                    .is_some_and(|table| table.resolved.elapsed() >= TABLE_TTL)
                {
                    table.take();
                }
            }
            video.profiles.iter().any(Option::is_some)
        });
        let index = tables.iter().position(|video| video.id == id)?;
        let video = &tables[index];
        let recent = Recent {
            profiles: std::array::from_fn(|i| video.profiles[i].as_ref().map(|t| t.info.clone())),
            probed: video.probed,
            selected: video.selected,
        };
        if refresh {
            tables.remove(index);
        }
        Some(recent)
    }

    fn remember(&self, info: Value, profile: Profile) {
        if info["live_status"] == "is_live" {
            return;
        }
        let id = info["id"].as_str().unwrap();
        let mut state = self.state.lock().unwrap();
        let tables = &mut state.tables;
        let mut video = if let Some(index) = tables.iter().position(|video| video.id == id) {
            tables.remove(index).unwrap()
        } else {
            if tables.len() == 2 {
                tables.pop_front();
            }
            Tables {
                id: id.into(),
                profiles: Default::default(),
                probed: false,
                selected: None,
            }
        };
        video.profiles[profile as usize] = Some(Table {
            resolved: Instant::now(),
            info: Arc::new(info),
        });
        tables.push_back(video);
    }

    fn mark_probed(&self, id: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(video) = state.tables.iter_mut().find(|video| video.id == id) {
            video.probed = true;
        }
    }

    fn finish_selection(
        &self,
        id: &str,
        (profile, mut selected): (Profile, Value),
        other_tracks: Value,
        full: bool,
    ) -> Value {
        if let Some(video) = self
            .state
            .lock()
            .unwrap()
            .tables
            .iter_mut()
            .find(|video| video.id == id)
        {
            video.selected = Some(profile);
        }
        merge_track_catalog(&mut selected["tracks"], other_tracks);
        if full {
            selected["tracks_full"] = true.into();
        }
        selected
    }

    async fn extract(
        &self,
        tool: &Path,
        link: &Link,
        profile: Profile,
        deadline: Deadline,
        explicit: bool,
    ) -> Result<(Value, Vec<u8>)> {
        if !explicit && let Some(error) = self.speculation_gate() {
            return Err(error.into());
        }
        let started = crate::startup::enabled().then(Instant::now);
        let result = timeout_at(
            deadline,
            extract::video(tool, &link.url, profile, &self.primer),
        )
        .await;
        let timed_out = result.is_err();
        let result = result
            .context("YouTube extraction timed out")
            .and_then(|result| result)
            .and_then(|(info, diagnostic)| {
                ensure!(
                    info["id"].as_str() == Some(link.id.as_str()),
                    "YouTube did not return the requested video"
                );
                reject_restricted_output(&info, &diagnostic)?;
                Ok((info, diagnostic))
            });
        if let Some(started) = started {
            let client = match profile {
                Profile::Fast => "fast",
                Profile::Recovery => "recovery",
                Profile::Full => "full",
            };
            let outcome = match &result {
                Ok(_) => "ok",
                Err(_) if timed_out => "timeout",
                Err(_) => "failed",
            };
            let _ = writeln!(
                io::stderr().lock(),
                "lineup_profile resolver client={client} outcome={outcome} elapsed_ms={}",
                started.elapsed().as_millis()
            );
        }
        match &result {
            Err(error) => {
                if let Some(&terminal) = error.downcast_ref::<extract::Terminal>()
                    && terminal.limits_speculation()
                {
                    self.state.lock().unwrap().backoff =
                        Some((Instant::now() + SPECULATION_BACKOFF, terminal));
                }
            }
            Ok(_) if explicit => self.state.lock().unwrap().backoff = None,
            _ => (),
        }
        result
    }

    pub(crate) async fn tracks(&self, tool: &Path, id: &str) -> Result<Value> {
        ensure!(video_id(id), "Invalid YouTube video ID");
        let cached = self.recent(id, false).unwrap_or_default();
        let mut tracks = if let Some(info) = cached.get(Profile::Full) {
            media::tracks(info, id)
        } else {
            self.discover(tool, id, Profile::Full, extract::VIDEO_TIMEOUT, true)
                .await?
        };
        cached.extend_catalog(&mut tracks, id, Some(Profile::Full));
        Ok(tracks)
    }

    pub(crate) async fn quick_tracks(&self, tool: &Path, id: &str) -> Result<Value> {
        ensure!(video_id(id), "Invalid YouTube video ID");
        let cached = self.recent(id, false).unwrap_or_default();
        let mut tracks = Value::Null;
        if cached.get(Profile::Full).is_none()
            && cached.get(Profile::Recovery).is_none()
            && !cached.probed
        {
            match cached.get(Profile::Fast) {
                Some(info) if public_vod(info) && self.can_speculate() => {
                    let result = self
                        .discover(
                            tool,
                            id,
                            Profile::Recovery,
                            extract::QUICK_TRACK_TIMEOUT,
                            false,
                        )
                        .await;
                    self.mark_probed(id);
                    if let Ok(discovered) = result {
                        tracks = discovered;
                    }
                }
                None => {
                    return self
                        .discover(tool, id, Profile::Fast, extract::QUICK_TRACK_TIMEOUT, false)
                        .await;
                }
                _ => (),
            }
        }
        cached.extend_catalog(&mut tracks, id, None);
        Ok(tracks)
    }

    async fn discover(
        &self,
        tool: &Path,
        id: &str,
        profile: Profile,
        budget: Duration,
        explicit: bool,
    ) -> Result<Value> {
        let link = Link {
            id: id.into(),
            start: 0.0,
            list: false,
            url: format!("https://www.youtube.com/watch?v={id}"),
        };
        let (info, diagnostic) = self
            .extract(tool, &link, profile, Deadline::now() + budget, explicit)
            .await?;
        let tracks = media::tracks(&info, id);
        // Keep better diagnostics when a format-less extraction was a transient failure.
        if tracks["subtitles"].as_array().is_some_and(Vec::is_empty)
            && info["formats"].as_array().is_none_or(Vec::is_empty)
            && let Some(error) = extract::diagnostic(&diagnostic)
        {
            return Err(error);
        }
        self.remember(info, profile);
        Ok(tracks)
    }

    pub async fn resolve(
        &self,
        tool: &Path,
        url: &str,
        settings: &Value,
        device: &Value,
        refresh: bool,
    ) -> Result<Value> {
        self.resolve_with_intent(tool, url, settings, device, refresh, true)
            .await
    }

    pub(crate) async fn resolve_speculative(
        &self,
        tool: &Path,
        url: &str,
        settings: &Value,
        device: &Value,
        refresh: bool,
    ) -> Result<Value> {
        if let Some(error) = self.speculation_gate() {
            return Err(error.into());
        }
        self.resolve_with_intent(tool, url, settings, device, refresh, false)
            .await
    }

    async fn resolve_with_intent(
        &self,
        tool: &Path,
        url: &str,
        settings: &Value,
        device: &Value,
        refresh: bool,
        explicit: bool,
    ) -> Result<Value> {
        let link = parse_link(url, false)?;
        ensure!(!link.list, "Choose a video to play");
        let mut selection = Selection::new(&link, settings, device);
        let deadline = Deadline::now() + extract::VIDEO_TIMEOUT;
        let cached = self.recent(&link.id, refresh).unwrap_or_default();
        let mut recovery_failure = None;
        let mut full = false;

        if refresh {
            // Do not reuse signed URLs after failed playback. Try one alternate
            // for known unrestricted VOD and verify its actual chosen streams.
            if cached.selected == Some(Profile::Fast)
                && cached.get(Profile::Fast).is_some_and(public_vod)
            {
                // A cold CLI (notably the Python zipapp on ARM) can take
                // longer to start than a warm worker's entire recovery budget.
                // Reserve at least half the overall deadline for Full.
                let budget = if self.prime_ready() {
                    extract::RECOVERY_TIMEOUT
                } else {
                    extract::VIDEO_TIMEOUT / 2
                };
                let recovery_deadline = (Deadline::now() + budget).min(deadline);
                let recovery = async {
                    // Only the outer timeout owns the shorter deadline. If the
                    // inner timeout wins, it looks like a fatal extractor error.
                    let (info, diagnostic) = self
                        .extract(tool, &link, Profile::Recovery, deadline, explicit)
                        .await?;
                    let selected = match media::select(&link, &info, settings, device) {
                        Ok(selected)
                            if selection.enough(&selected) && reusable_media(&selected, true) =>
                        {
                            selected
                        }
                        _ => {
                            return Err(extract::diagnostic(&diagnostic)
                                .unwrap_or_else(|| extract::NoFormats.into()));
                        }
                    };
                    media::verify(&selected).await?;
                    Ok((info, selected))
                };
                match timeout_at(recovery_deadline, recovery).await {
                    Ok(Ok((info, selected))) => {
                        self.remember(info, Profile::Recovery);
                        return Ok(self.finish_selection(
                            &link.id,
                            (Profile::Recovery, selected),
                            Value::Null,
                            false,
                        ));
                    }
                    Ok(Err(error))
                        if error.is::<extract::NoFormats>() || error.is::<media::Unplayable>() =>
                    {
                        recovery_failure = Some(error);
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        recovery_failure =
                            Some(anyhow::anyhow!("YouTube media recovery timed out"));
                    }
                }
            }
        } else {
            let mut try_fast = cached.get(Profile::Fast).is_none();
            let mut probe_safe = cached.get(Profile::Fast).is_some_and(public_vod);
            full = cached.get(Profile::Full).is_some();
            for profile in PROFILES {
                if let Some(info) = cached.get(profile) {
                    let result = selection.consider(profile, info, &[], false);
                    try_fast |=
                        profile == Profile::Fast && matches!(result, Err(Rejected::Expired));
                }
            }
            if try_fast && !selection.has_playback() {
                match self
                    .extract(tool, &link, Profile::Fast, deadline, explicit)
                    .await
                {
                    Ok((info, diagnostic)) => {
                        probe_safe = public_vod(&info);
                        let _ = selection.consider(Profile::Fast, &info, &diagnostic, true);
                        self.remember(info, Profile::Fast);
                    }
                    Err(error) if error.is::<extract::NoFormats>() => (),
                    Err(error) => return Err(error),
                }
            }

            // visionOS can already expose multiple tracks. For a meaningful
            // miss (e.g. a chosen dub), try one bounded JS-less alternate.
            // Incidental default-language or role misses never invoke Full.
            if !full
                && probe_safe
                && !cached.probed
                && cached.get(Profile::Recovery).is_none()
                && self.can_speculate()
                && selection.best.as_ref().is_some_and(|(_, selected)| {
                    selection.enough(selected) && preferences::probe_audio(settings, selected)
                })
            {
                let quick_deadline = deadline.min(Deadline::now() + extract::QUICK_TRACK_TIMEOUT);
                let alternate = self
                    .extract(tool, &link, Profile::Recovery, quick_deadline, false)
                    .await;
                self.mark_probed(&link.id);
                if let Ok((info, diagnostic)) = alternate {
                    let _ = selection.consider(Profile::Recovery, &info, &diagnostic, true);
                    self.remember(info, Profile::Recovery);
                }
            }
            if selection.has_playback() {
                return Ok(selection.finish(self, full).unwrap());
            }
        }

        // Full extraction is for real playback shortfalls, explicit missing
        // tracks, and manual discovery, not soft automatic preferences.
        let failure = match self
            .extract(tool, &link, Profile::Full, deadline, explicit)
            .await
        {
            Ok((info, diagnostic)) => {
                let error = selection
                    .consider(Profile::Full, &info, &diagnostic, true)
                    .err()
                    .map(|rejected| match rejected {
                        Rejected::Expired => {
                            anyhow::anyhow!("YouTube returned expired or expiring media URLs")
                        }
                        Rejected::Unavailable(error) => error,
                    });
                self.remember(info, Profile::Full);
                full = true;
                error
            }
            Err(error) if terminal_extraction(&error) => return Err(error),
            Err(error) => Some(error),
        };
        if let Some(selected) = selection.finish(self, full) {
            return Ok(selected);
        }
        let failure = failure.unwrap();
        Err(match recovery_failure {
            Some(error) => {
                let message = format!("{failure} (fast recovery also failed: {error})");
                failure.context(message)
            }
            None => failure,
        })
    }
}

pub async fn playlist(tool: &Path, url: &str, tx: mpsc::Sender<Value>) -> Result<()> {
    let link = parse_link(url, true)?;
    extract::playlist(tool, &link.url, &tx).await
}

pub(crate) async fn segments(id: &str) -> Result<Vec<SponsorSegment>> {
    sponsor::segments(id).await
}

fn text(value: &Value, limit: usize) -> String {
    clean_text(value.as_str().unwrap_or_default(), limit)
}

fn clean_text(value: &str, limit: usize) -> String {
    let mut text: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect();
    text.truncate(text.trim_end().len());
    let start = text.len() - text.trim_start().len();
    if start != 0 {
        drop(text.drain(..start));
    }
    text
}

const PLAYLIST_TITLE_LIMIT: usize = 120;

pub(crate) fn clean_playlist_title(value: &str) -> Option<String> {
    let mut title = String::new();
    let mut len = 0;
    for c in value.chars() {
        let c = if c.is_whitespace() {
            if title.is_empty() || title.ends_with(' ') {
                continue;
            }
            ' '
        } else if c.is_control() {
            continue;
        } else {
            c
        };
        title.push(c);
        len += 1;
        if len == PLAYLIST_TITLE_LIMIT {
            break;
        }
    }
    if title.ends_with(' ') {
        title.pop();
    }
    (!title.is_empty()).then_some(title)
}

pub(crate) fn playlist_import_name(mut title: String, owner: Option<String>) -> String {
    let Some(mut owner) = owner else {
        return title;
    };
    const SEPARATOR: &str = " - ";
    if title == owner
        || title
            .strip_prefix(owner.as_str())
            .is_some_and(|rest| rest.starts_with(SEPARATOR))
    {
        return title;
    }

    fn truncate(text: &mut String, limit: usize) {
        if let Some((end, _)) = text.char_indices().nth(limit) {
            text.truncate(text[..end].trim_end().len());
        }
    }
    // Keep the title visible even if the library appends a collision suffix.
    let budget = PLAYLIST_TITLE_LIMIT - SEPARATOR.len();
    let title_room = title
        .chars()
        .take(budget / 2)
        .count()
        .max(" (999)".len() + 1);
    truncate(&mut owner, budget - title_room);
    truncate(&mut title, budget - owner.chars().count());
    owner.push_str(SEPARATOR);
    owner.push_str(&title);
    owner
}

fn reject_restricted_output(info: &Value, diagnostic: &[u8]) -> Result<()> {
    if extract::retryable_formats(info, diagnostic) {
        return Ok(());
    }
    Err(extract::diagnostic(diagnostic)
        .filter(terminal_extraction)
        .unwrap_or_else(|| extract::Terminal::RESTRICTED.into()))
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

fn item(id: &str, info: &Value, start: f64) -> Value {
    let mut title = text(&info["title"], 384);
    let availability = info["availability"].as_str().unwrap_or_default();
    let status = match (availability, title.as_str()) {
        ("private", _) | (_, "[Private video]") => "private",
        (_, "[Deleted video]") => "deleted",
        ("premium_only" | "subscriber_only" | "needs_auth", _) | (_, "[Unavailable video]") => {
            "unavailable"
        }
        _ => "ready",
    };
    if title.is_empty() {
        title.push_str(id);
    }
    let channel = ["channel", "uploader"]
        .iter()
        .map(|k| text(&info[k], 192))
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let thumbnail = info["thumbnail"]
        .as_str()
        .into_iter()
        .chain(
            info["thumbnails"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .filter_map(|t| t["url"].as_str()),
        )
        .find(|url| network::image_url(url, id, false))
        .unwrap_or_default();
    let duration = info["duration"]
        .as_f64()
        .filter(|d| *d > 0.0)
        .unwrap_or(0.0);
    let mut item = json!({"key": format!("{:032x}", rand::random::<u128>()), "id": id, "title": title,
        "channel": channel, "duration": duration, "thumbnail": thumbnail, "start": start, "status": status});
    project_video_details(&mut item, info);
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_details_omit_impossible_dates_and_noninteger_counts() {
        for date in [
            "19000229",
            "20240230",
            "20240431",
            "20241301",
            "20240100",
            "２０２４",
            "NA",
        ] {
            let item = item(
                "abcdefghijk",
                &json!({"upload_date":date, "view_count":-1, "like_count":1.5, "dislike_count":"0"}),
                0.0,
            );
            assert!(
                VIDEO_DETAIL_FIELDS
                    .iter()
                    .all(|&key| item.get(key).is_none())
            );
        }
        let item = item(
            "abcdefghijk",
            &json!({"upload_date":"20000229", "view_count":u64::MAX, "like_count":0, "dislike_count":null}),
            0.0,
        );
        assert_eq!(item["upload_date"], "2000-02-29");
        assert_eq!(item["view_count"], u64::MAX);
        assert_eq!(item["like_count"], 0);
        assert!(item.get("dislike_count").is_none());
    }

    #[tokio::test]
    async fn switch_to_audio_reselects_fresh_tracks_but_retry_discards_them() {
        let resolver = Resolver::default();
        resolver.remember(
            json!({"id":"abcdefghijk","formats":[
                {"format_id":"140","acodec":"mp4a.40.2","vcodec":"none","protocol":"https",
                "url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}
            ]}),
            extract::Profile::Full,
        );
        let result = resolver
            .resolve(
                Path::new("/nonexistent"),
                "https://youtu.be/abcdefghijk",
                &json!({"mode":"audio"}),
                &json!({"display":true}),
                false,
            )
            .await
            .unwrap();
        assert_eq!(result["audio"]["format"], "140");
        assert!(result["video"].is_null());
        assert!(resolver.recent("abcdefghijk", true).is_some());
        assert!(resolver.recent("abcdefghijk", false).is_none());
    }

    fn profile_fixture(
        availability: &str,
        recovery_response: &str,
        full_response: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        profile_fixture_with_fast(
            availability,
            r#"[{"format_id":"140","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}]"#,
            recovery_response,
            full_response,
        )
    }

    fn profile_fixture_with_fast(
        availability: &str,
        fast_formats: &str,
        recovery_response: &str,
        full_response: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("yt-dlp");
        let invocations = dir.path().join("profiles");
        fs::write(
            &tool,
            format!(
                r#"#!/bin/sh
for arg do
    if [ "$arg" = 'youtube:player_client=visionos;skip=hls,dash' ]; then
        printf 'fast\n' >> '{}'
        printf '%s\n' '{{"id":"abcdefghijk","title":"Fixture","availability":"{availability}"}}'
        printf '%s\n' '{fast_formats}'
        exit 0
    fi
    if [ "$arg" = 'youtube:player_client=ios_producer;skip=hls,dash' ]; then
        printf 'recovery\n' >> '{}'
        {recovery_response}
    fi
done
printf 'full\n' >> '{}'
{full_response}
"#,
                invocations.display(),
                invocations.display(),
                invocations.display(),
                fast_formats = fast_formats.lines().collect::<String>(),
            ),
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, tool)
    }

    #[tokio::test]
    async fn audio_starts_fast_and_video_or_refresh_uses_full_when_needed() {
        let (dir, tool) = profile_fixture(
            "public",
            "exit 1",
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public"}'
printf '%s\n' '[{"format_id":"18","acodec":"mp4a.40.2","vcodec":"avc1.42001e","height":360,"width":640,"fps":30,"protocol":"https","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}]'"#,
        );
        let url = "https://youtu.be/abcdefghijk";
        let audio = json!({"mode":"audio"});
        let video = json!({"mode":"video"});
        let device = json!({"display":true});
        let resolver = Resolver::default();
        let profiles = || std::fs::read_to_string(dir.path().join("profiles")).unwrap();

        let selected = resolver
            .resolve(&tool, url, &audio, &device, false)
            .await
            .unwrap();
        assert_eq!(selected["audio"]["format"], "140");
        assert_eq!(profiles(), "fast\n");

        let selected = resolver
            .resolve(&tool, url, &video, &device, false)
            .await
            .unwrap();
        assert_eq!(selected["video"]["format"], "18");
        assert_eq!(profiles(), "fast\nfull\n");

        let selected = resolver
            .resolve(&tool, url, &video, &device, true)
            .await
            .unwrap();
        assert_eq!(selected["video"]["format"], "18");
        assert_eq!(profiles(), "fast\nfull\nfull\n");
    }

    #[tokio::test]
    async fn discovery_upgrades_fast_metadata_and_reuses_full_for_explicit_tracks() {
        let (dir, tool) = profile_fixture(
            "public",
            "exit 1",
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public","automatic_captions":{"fr":[{"ext":"vtt","name":"French","url":"https://www.youtube.com/api/timedtext?v=abcdefghijk&kind=asr&fmt=vtt"}]}}'
printf '%s\n' '[{"format_id":"140-1","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"fr","format_note":"Français - auto-dubbed, medium","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}]'"#,
        );
        let id = "abcdefghijk";
        let url = "https://youtu.be/abcdefghijk";
        let resolver = Resolver::default();
        let cold = resolver
            .resolve(&tool, url, &Value::Null, &Value::Null, false)
            .await
            .unwrap();
        assert_eq!(cold["audio"]["format"], "140");
        assert!(cold["tracks"]["subtitles"].as_array().unwrap().is_empty());
        let discovered = resolver.tracks(&tool, id).await.unwrap();
        assert_eq!(discovered["subtitles"][0]["id"], "sub_auto_fr");

        let request = json!({"audio_track":"audio_fr_auto"});
        let selected = resolver
            .resolve(
                Path::new("/nonexistent"),
                url,
                &request,
                &Value::Null,
                false,
            )
            .await
            .unwrap();
        assert_eq!(selected["audio"]["format"], "140-1");
        assert_eq!(selected["tracks"], discovered);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("profiles")).unwrap(),
            "fast\nfull\n"
        );
    }

    #[tokio::test]
    async fn an_unlabeled_default_does_not_escalate_a_learned_language_miss() {
        let (dir, tool) = profile_fixture("public", "exit 1", "exit 1");
        let resolver = Resolver::default();
        let settings = json!({
            "audio_preferences":["audio_en_main"],
            "subtitles_enabled":true,"subtitle_preferences":["sub_auto_fr"],
        });
        for _ in 0..2 {
            let selected = resolver
                .resolve(
                    &tool,
                    "https://youtu.be/abcdefghijk",
                    &settings,
                    &Value::Null,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(selected["audio"]["audio_identity"], "audio_und_main");
            assert!(selected["tracks_full"].is_null());
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("profiles")).unwrap(),
            "fast\n"
        );
    }

    #[tokio::test]
    async fn the_primary_catalog_ranks_dubs_regions_and_original_before_escalating() {
        let (dir, tool) = profile_fixture_with_fast(
            "public",
            r#"[
{"format_id":"139","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"de","abr":48,"format_note":"Deutsch - original","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"},
{"format_id":"140","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"fr","abr":128,"url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"},
{"format_id":"140-1","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"fr-FR","abr":192,"format_note":"Français - auto-dubbed","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}
]"#,
            "printf 'ERROR: Requested format is not available\\n' >&2\nexit 1",
            "exit 1",
        );
        let resolver = Resolver::default();
        let url = "https://youtu.be/abcdefghijk";
        let profiles = || std::fs::read_to_string(dir.path().join("profiles")).unwrap();
        for (preferences, expected, invocations) in [
            (json!(["audio_fr-fr_auto"]), "audio_fr-fr_auto", "fast\n"),
            (json!(["original"]), "audio_de_original", "fast\n"),
            (
                json!(["audio_fr-ca_main", "audio_fr-fr_auto"]),
                "audio_fr_main",
                "fast\nrecovery\n",
            ),
            (
                json!(["audio_ja_main"]),
                "audio_de_original",
                "fast\nrecovery\n",
            ),
        ] {
            let selected = resolver
                .resolve(
                    &tool,
                    url,
                    &json!({"audio_preferences":preferences}),
                    &Value::Null,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(selected["audio"]["audio_identity"], expected);
            assert_eq!(profiles(), invocations);
        }
    }

    #[tokio::test]
    async fn a_bounded_alternate_finds_a_dub_without_losing_video_or_the_primary_catalog() {
        let (dir, tool) = profile_fixture_with_fast(
            "public",
            r#"[
{"format_id":"140","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"en","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"},
{"format_id":"136","acodec":"none","vcodec":"avc1.4d401f","height":720,"width":1280,"fps":30,"protocol":"https","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}
]"#,
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public"}'
printf '%s\n' '[{"format_id":"140-1","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"fr","format_note":"Français - auto-dubbed","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}]'
exit 0"#,
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public"}'
printf '%s\n' '[{"format_id":"140-2","acodec":"mp4a.40.2","vcodec":"none","protocol":"https","language":"es","url":"https://r1.googlevideo.com/videoplayback?expire=4102444800"}]'"#,
        );
        let resolver = Resolver::default();
        let url = "https://youtu.be/abcdefghijk";
        let mut settings = json!({"mode":"video","audio_preferences":["audio_fr_auto"]});
        let device = json!({"display":true,"max_height":720});
        let selected = resolver
            .resolve(&tool, url, &settings, &device, false)
            .await
            .unwrap();
        assert_eq!(selected["video"]["format"], "136");
        assert_eq!(selected["audio"]["audio_identity"], "audio_en_main");
        assert_eq!(selected["tracks"]["audio"][1]["id"], "audio_fr_auto");
        let profiles = || std::fs::read_to_string(dir.path().join("profiles")).unwrap();
        assert_eq!(profiles(), "fast\nrecovery\n");

        let tracks = resolver.tracks(&tool, "abcdefghijk").await.unwrap();
        assert_eq!(tracks["audio"].as_array().unwrap().len(), 3);
        settings["mode"] = json!("audio");
        let selected = resolver
            .resolve(&tool, url, &settings, &device, false)
            .await
            .unwrap();
        assert_eq!(selected["audio"]["audio_identity"], "audio_fr_auto");
        assert_eq!(selected["tracks"]["audio"].as_array().unwrap().len(), 3);
        assert_eq!(profiles(), "fast\nrecovery\nfull\n");
    }

    #[tokio::test]
    async fn quick_automatic_captions_do_not_replace_manual_full_discovery() {
        let (dir, tool) = profile_fixture(
            "public",
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public","automatic_captions":{"fr":[{"ext":"vtt","url":"https://www.youtube.com/api/timedtext?v=abcdefghijk&kind=asr&fmt=vtt"}]}}'
printf '%s\n' '[]'
exit 0"#,
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public","subtitles":{"es":[{"ext":"vtt","url":"https://www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt"}]}}'
printf '%s\n' '[]'"#,
        );
        let resolver = Resolver::default();
        let url = "https://youtu.be/abcdefghijk";
        resolver
            .resolve(&tool, url, &Value::Null, &Value::Null, false)
            .await
            .unwrap();

        let quick = resolver.quick_tracks(&tool, "abcdefghijk").await.unwrap();
        assert_eq!(quick["subtitles"][0]["id"], "sub_auto_fr");
        assert_eq!(quick["audio"][0]["id"], "audio_und_main");
        let profiles = || std::fs::read_to_string(dir.path().join("profiles")).unwrap();
        assert_eq!(profiles(), "fast\nrecovery\n");

        let tracks = resolver.tracks(&tool, "abcdefghijk").await.unwrap();
        assert_eq!(tracks["subtitles"][0]["id"], "sub_manual_es");
        assert_eq!(tracks["subtitles"][1]["id"], "sub_auto_fr");
        assert_eq!(tracks["audio"], quick["audio"]);
        let selected = resolver
            .resolve(&tool, url, &Value::Null, &Value::Null, false)
            .await
            .unwrap();
        assert_eq!(selected["audio"]["format"], "140");
        assert_eq!(selected["tracks_full"], true);
        assert_eq!(profiles(), "fast\nrecovery\nfull\n");
    }

    #[tokio::test]
    async fn an_optional_dub_probe_does_not_retry_or_replace_the_default_on_failure() {
        let (dir, tool) = profile_fixture(
            "public",
            "printf 'ERROR: HTTP Error 429: Too Many Requests\\n' >&2\nexit 1",
            "exit 1",
        );
        let resolver = Resolver::default();
        for _ in 0..2 {
            let selected = resolver
                .resolve(
                    &tool,
                    "https://youtu.be/abcdefghijk",
                    &json!({"audio_preferences":["audio_fr_auto"]}),
                    &Value::Null,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(selected["audio"]["format"], "140");
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("profiles")).unwrap(),
            "fast\nrecovery\n"
        );
    }

    #[tokio::test]
    async fn refresh_attempts_one_recovery_and_does_not_retry_terminal_or_api_refusals() {
        for (recovery_response, expected, ran_full) in [
            (
                "printf 'ERROR: Requested format is not available\\n' >&2\nexit 1",
                "Could not reach",
                true,
            ),
            (
                "printf 'WARNING: Skipping unsupported client \"ios_producer\"\\n' >&2\nexit 0",
                "Could not reach",
                true,
            ),
            (
                "printf 'WARNING: HTTP Error 429: Too Many Requests\\n' >&2\nexit 0",
                "rate-limiting",
                false,
            ),
            (
                "printf 'ERROR: Sign in to confirm you’re not a bot\\n' >&2\nexit 1",
                "confirm it isn't a bot",
                false,
            ),
            (
                "printf 'ERROR: HTTP Error 403: Forbidden\\n' >&2\nexit 1",
                "YouTube refused the request",
                false,
            ),
        ] {
            let (dir, tool) = profile_fixture(
                "public",
                recovery_response,
                "printf 'ERROR: Unable to download webpage\\n' >&2\nexit 1",
            );
            let resolver = Resolver::default();
            let url = "https://youtu.be/abcdefghijk";
            let settings = json!({"mode":"audio"});
            let initial = resolver
                .resolve(&tool, url, &settings, &Value::Null, false)
                .await
                .unwrap();
            assert_eq!(initial["audio"]["format"], "140");

            let error = resolver
                .resolve(&tool, url, &settings, &Value::Null, true)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            if ran_full {
                assert!(error.to_string().contains("no usable formats"), "{error}");
            }
            assert_eq!(
                std::fs::read_to_string(dir.path().join("profiles")).unwrap(),
                if ran_full {
                    "fast\nrecovery\nfull\n"
                } else {
                    "fast\nrecovery\n"
                },
            );
        }
    }

    #[tokio::test]
    async fn request_gates_pause_speculation_without_blocking_explicit_extraction() {
        for (response, pauses) in [
            (
                r#"printf 'WARNING: Sign in to confirm you’re not a bot\n' >&2
printf '%s\n' '{"id":"abcdefghijk","availability":"public"}' '[]'"#,
                true,
            ),
            (
                "printf 'ERROR: HTTP Error 429: Too Many Requests\\n' >&2\nexit 1",
                true,
            ),
            (
                "printf 'ERROR: This video is private\\n' >&2\nexit 1",
                false,
            ),
        ] {
            let (dir, tool) = profile_fixture("public", "exit 1", response);
            let resolver = Resolver::default();
            let url = "https://youtu.be/abcdefghijk";
            let settings = json!({"mode":"audio"});
            let profiles = || std::fs::read_to_string(dir.path().join("profiles")).unwrap();

            let failure = resolver
                .resolve_speculative(&tool, url, &settings, &Value::Null, true)
                .await
                .unwrap_err();
            assert!(terminal_extraction(&failure));
            assert_eq!(blocks_speculation(&failure), pauses);
            assert_eq!(resolver.clone().can_speculate(), !pauses);
            assert!(Resolver::default().can_speculate());
            if pauses {
                let gated = resolver
                    .resolve_speculative(&tool, url, &settings, &Value::Null, false)
                    .await
                    .unwrap_err();
                assert_eq!(gated.to_string(), failure.to_string());
                assert_eq!(profiles(), "full\n");
            }

            let selected = resolver
                .resolve(&tool, url, &settings, &Value::Null, false)
                .await
                .unwrap();
            assert_eq!(selected["audio"]["format"], "140");
            assert!(resolver.can_speculate());
            assert_eq!(profiles(), "full\nfast\n");
        }
    }

    #[tokio::test]
    async fn video_shortfall_keeps_fast_audio_only_after_nonterminal_failure() {
        for (error, can_play_audio) in [
            ("unable to download webpage", true),
            ("Sign in to confirm your age", false),
        ] {
            let (dir, tool) = profile_fixture(
                "public",
                "exit 1",
                &format!("printf 'ERROR: {error}\\n' >&2\nexit 1"),
            );
            let result = Resolver::default()
                .resolve(
                    &tool,
                    "https://youtu.be/abcdefghijk",
                    &json!({"mode":"video"}),
                    &json!({"display":true}),
                    false,
                )
                .await;
            if can_play_audio {
                let selected = result.unwrap();
                assert_eq!(selected["audio"]["format"], "140");
                assert!(selected["video"].is_null());
            } else {
                assert!(result.unwrap_err().to_string().contains("restricted"));
            }
            assert_eq!(
                std::fs::read_to_string(dir.path().join("profiles")).unwrap(),
                "fast\nfull\n"
            );
        }
    }

    #[tokio::test]
    async fn restricted_metadata_stops_even_when_extractor_prints_a_track() {
        let (dir, tool) = profile_fixture("needs_auth", "exit 1", "exit 1");
        let failure = Resolver::default()
            .resolve(
                &tool,
                "https://youtu.be/abcdefghijk",
                &json!({"mode":"audio"}),
                &Value::Null,
                false,
            )
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("restricted"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("profiles")).unwrap(),
            "fast\n"
        );
    }

    #[tokio::test]
    async fn full_fallback_does_not_replace_playable_audio_with_expired_video() {
        let (_dir, tool) = profile_fixture(
            "public",
            "printf 'ERROR: Requested format is not available\\n' >&2\nexit 1",
            r#"printf '%s\n' '{"id":"abcdefghijk","title":"Fixture","availability":"public","subtitles":{"es":[{"ext":"vtt","url":"https://www.youtube.com/api/timedtext?v=abcdefghijk&fmt=vtt"}]}}'
printf '%s\n' '[{"format_id":"18","acodec":"mp4a.40.2","vcodec":"avc1.42001e","height":360,"width":640,"fps":30,"protocol":"https","url":"https://r1.googlevideo.com/videoplayback?expire=1"}]'"#,
        );
        let resolver = Resolver::default();
        let url = "https://youtu.be/abcdefghijk";
        let settings = json!({"mode":"video"});
        let device = json!({"display":true});
        let selected = resolver
            .resolve(&tool, url, &settings, &device, false)
            .await
            .unwrap();
        assert_eq!(selected["audio"]["format"], "140");
        assert!(selected["video"].is_null());
        assert_eq!(selected["tracks"]["subtitles"][0]["id"], "sub_manual_es");
        assert_eq!(selected["tracks_full"], true);

        let error = resolver
            .resolve(&tool, url, &settings, &device, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("expired or expiring media URLs"));
    }

    #[test]
    fn prefetched_tracks_do_not_reuse_expired_urls_or_old_unknown_expirations() {
        let mut media = json!({"video":{"expires":4102444800u64},"audio":{"expires":1}});
        assert!(!reusable_media(&media, true));
        media["audio"]["expires"] = Value::Null;
        assert!(reusable_media(&media, true));
        assert!(!reusable_media(&media, false));
        media["audio"]["expires"] = json!(4102444800u64);
        assert!(reusable_media(&media, false));
    }

    #[test]
    fn parses_video_and_collection_choices_without_forwarding_untrusted_parameters() {
        let input = "https://music.youtube.com/watch?v=abcdefghijk&list=PLabcdefghij&t=1h2m3.5s&si=tracking";
        assert_eq!(
            parse(input, false).unwrap(),
            json!({"id":"abcdefghijk", "start":3723.5,
            "list":false, "url":"https://www.youtube.com/watch?v=abcdefghijk&t=3723.5"})
        );
        assert_eq!(
            parse(input, true).unwrap()["url"],
            "https://www.youtube.com/playlist?list=PLabcdefghij"
        );
        assert_eq!(
            parse("https://www.youtube.com/playlist?list=RDabcdefghijk", false).unwrap()["list"],
            true
        );
        assert_eq!(
            parse("http://youtu.be/abcdefghijk#t=15s", false).unwrap()["start"],
            15.0
        );
        assert_eq!(
            parse("https://m.youtube.com/shorts/abcdefghijk/?start=27", false).unwrap()["start"],
            27.0
        );
    }

    #[test]
    fn rejects_ambiguous_non_youtube_and_out_of_range_links() {
        for input in [
            "https://youtube.com.evil.test/watch?v=abcdefghijk",
            "https://youtube.com@evil.test/watch?v=abcdefghijk",
            "https://youtube.com:8080/watch?v=abcdefghijk",
            "file:///tmp/watch",
            "https://127.0.0.1/watch?v=abcdefghijk",
            "https://youtube.com/redirect?v=abcdefghijk",
            "https://youtu.be/abcdefghijk/other",
            "https://youtube.com/watch?v=abcdefghijk&v=lmnopqrstuv",
            "https://youtu.be/abcdefghijk?t=1s2m",
            "https://youtu.be/abcdefghijk?t=-1",
            "https://youtu.be/abcdefghijk?t=9999999999999",
        ] {
            assert!(parse(input, false).is_err(), "{input}");
        }
    }
}

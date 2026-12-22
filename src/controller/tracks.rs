use std::{io::Write, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tempfile::TempPath;

use super::{Controller, Job, Phase, Update, media, remote::Focus};
use crate::{
    library::{PREFERENCE_LIMIT, text, youtube},
    source,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Audio,
    Subtitle,
}

impl Kind {
    pub(super) fn op(self) -> &'static str {
        match self {
            Self::Audio => "audio_track",
            Self::Subtitle => "subtitle",
        }
    }

    fn catalog_key(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Subtitle => "subtitles",
        }
    }
}

enum Work {
    QuickCatalog {
        _job: Job,
    },
    Catalog {
        _job: Job,
        action: Option<Discovery>,
    },
    Caption {
        _job: Job,
        id: String,
        label: String,
        automatic: bool,
    },
}

#[derive(Clone, Copy)]
enum Discovery {
    Cycle {
        kind: Kind,
        previous: bool,
        enable: bool,
    },
    EnableSubtitle,
}

enum Cycle {
    Unchanged,
    Discover,
    Select(String),
}

struct Caption {
    id: String,
    label: String,
    path: TempPath,
    automatic: bool,
}

fn caption_id(caption: &Option<Arc<Caption>>) -> &str {
    caption.as_deref().map_or("", |caption| caption.id.as_str())
}

// Keep the submitted WebVTT file alive until mpv has acknowledged its open.
// Off and a replacement may arrive while that request is in flight.
struct Submission(Option<Arc<Caption>>);

enum CaptionAck {
    Idle,
    SendNext,
    FindFallback,
}

fn catalog_entry<'a>(catalog: &'a Value, kind: &str, id: &str) -> Option<&'a Value> {
    catalog[kind]
        .as_array()?
        .iter()
        .find(|track| track["id"] == id)
}

fn remember(settings: &mut Value, kind: Kind, id: &str, enable: bool) -> bool {
    let mut changed = false;
    let (key, preference) = match kind {
        Kind::Audio => {
            let Some(preference) = source::audio_preference(id) else {
                return false;
            };
            ("audio_preferences", preference)
        }
        Kind::Subtitle => {
            if !id.is_empty() && !source::valid_subtitle_preference(id) {
                return false;
            }
            if enable || id.is_empty() {
                let enabled = !id.is_empty();
                if settings["subtitles_enabled"] != enabled {
                    settings["subtitles_enabled"] = enabled.into();
                    changed = true;
                }
            }
            if id.is_empty() {
                return changed;
            }
            ("subtitle_preferences", id)
        }
    };
    let preferences = settings[key].as_array_mut().expect("validated preferences");
    if preferences.first().is_some_and(|p| p == preference) {
        return changed;
    }
    if let Some(index) = preferences.iter().position(|p| p == preference) {
        preferences[..=index].rotate_right(1);
    } else {
        preferences.truncate(PREFERENCE_LIMIT - 1);
        preferences.insert(0, preference.into());
    }
    true
}

#[derive(Default)]
pub(super) struct Tracks {
    // Extractor results contain signed URLs. Only the option labels and IDs
    // belong in browser snapshots, never in the persisted library.
    catalog: Value,
    options: Value,
    pub audio: String,
    explicit_audio: bool,
    default_audio_id: String,
    default_audio_label: String,
    caption: Option<Arc<Caption>>,
    pending: Option<Submission>,
    job: Option<Work>,
    request: u64,
    discovered: bool,
    quick_attempted: bool,
    failed_captions: Vec<String>,
    pub error: String,
    ready: bool,
    started: bool,
    pub(super) video: bool,
}

impl Tracks {
    pub fn audio_screen(&self) -> bool {
        self.ready && !self.video
    }

    pub fn apply_audio(&self, settings: &mut Value) {
        if self.explicit_audio {
            if self.audio.is_empty() {
                // Both explicit Default and failure recovery must bypass the
                // remembered preference for this clip, not erase it globally.
                settings["audio_preferences"] = json!([]);
                settings["audio_track"] = json!("");
            } else {
                settings["audio_track"] = json!(self.audio);
            }
        }
    }

    pub fn restore_default_audio(&mut self) {
        self.audio.clear();
        self.explicit_audio = true;
    }

    pub fn reset_audio(&mut self) {
        self.audio.clear();
        self.explicit_audio = false;
    }

    fn cancel_work(&mut self) {
        self.job = None;
        // A completed task may already have queued its response. Generation
        // alone cannot distinguish a second choice within the same clip.
        self.request = self.request.wrapping_add(1);
    }

    fn busy(&self) -> bool {
        matches!(
            self.job,
            Some(
                Work::Catalog { .. }
                    | Work::Caption {
                        automatic: false,
                        ..
                    }
            )
        ) || self.pending.is_some()
    }

    pub fn invalidate(&mut self) {
        self.cancel_work();
        self.pending = None;
        self.ready = false;
        self.started = false;
        self.video = false;
    }

    fn merge_catalog(&mut self, mut catalog: Value) {
        let previous = &self.catalog;
        self.failed_captions.retain(|id| {
            // A refreshed catalogue may replace a failed signed URL.
            catalog_entry(&catalog, "subtitles", id).is_none_or(|new| {
                catalog_entry(previous, "subtitles", id).is_some_and(|old| new["url"] == old["url"])
            })
        });
        source::merge_track_catalog(&mut catalog, self.catalog.take());
        self.set_catalog(catalog);
    }

    fn set_catalog(&mut self, catalog: Value) {
        let mut options = json!({});
        for kind in ["audio", "subtitles"] {
            options[kind] = Value::Array(
                catalog[kind]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|track| json!({"id":track["id"],"label":track["label"]}))
                    .collect(),
            );
        }
        self.options = options;
        self.catalog = catalog;
    }

    pub fn prepare(&mut self, media: &mut Value) {
        self.video = !media["video"].is_null();
        self.discovered |= media["tracks_full"] == true;
        if !self.explicit_audio {
            text(&media["audio"], "audio_track").clone_into(&mut self.audio);
        }
        if let Some(catalog) = media.get_mut("tracks").filter(|c| c.is_object()) {
            self.merge_catalog(catalog.take());
        }
        // Older cache entries may have an exact audio ID but no display label.
        if media["audio"]["audio_label"].is_null()
            && let Some(id) = media["audio"]["audio_track"].as_str()
            && let Some(track) = self.entry("audio", id)
        {
            media["audio"]["audio_label"] = track["label"].clone();
        }
        let mut default = text(media, "default_audio_id");
        if self.audio.is_empty() && media["audio"].is_object() {
            text(&media["audio"], "audio_label").clone_into(&mut self.default_audio_label);
            if default.is_empty() {
                default = text(&media["audio"], "audio_identity");
            }
        }
        if !default.is_empty() {
            default.clone_into(&mut self.default_audio_id);
        }
    }

    fn entry(&self, kind: &str, id: &str) -> Option<&Value> {
        catalog_entry(&self.catalog, kind, id)
    }

    fn find(&self, kind: &str, id: &str) -> Result<&Value> {
        self.entry(kind, id)
            .context("That track is unavailable. Refresh the track list.")
    }

    fn default_audio_id(&self) -> Option<&str> {
        if !self.default_audio_id.is_empty() {
            return Some(&self.default_audio_id);
        }
        if self.default_audio_label.is_empty() {
            return None;
        }
        let mut matches = self.options["audio"]
            .as_array()?
            .iter()
            .filter(|track| track["label"] == self.default_audio_label.as_str())
            .filter_map(|track| track["id"].as_str());
        let id = matches.next()?;
        // A display label may be shared by more than one explicit track.
        matches.next().is_none().then_some(id)
    }

    // Keep every controller's selected option in sync even when the explicit
    // choice and the default refer to the same playing stream.
    fn choose_audio(&mut self, id: &str) -> bool {
        self.explicit_audio = true;
        self.error.clear();
        if self.audio == id {
            return false;
        }
        let same_stream = self.default_audio_id().is_some_and(|default| {
            (self.audio.is_empty() && id == default) || (id.is_empty() && self.audio == default)
        });
        id.clone_into(&mut self.audio);
        !same_stream
    }

    fn subtitle_id(&self) -> &str {
        if let Some(Work::Caption { id, .. }) = &self.job {
            id
        } else {
            caption_id(&self.caption)
        }
    }

    fn preferred_subtitle(&self, settings: &Value) -> Option<(u8, &Value)> {
        if settings["subtitles_enabled"] != true {
            return None;
        }
        self.subtitle_match(settings)
    }

    fn subtitle_match(&self, settings: &Value) -> Option<(u8, &Value)> {
        let options = self.catalog["subtitles"].as_array()?;
        source::preferred_subtitle(
            &settings["subtitle_preferences"],
            options.iter().filter(|track| {
                !self
                    .failed_captions
                    .iter()
                    .any(|id| track["id"] == id.as_str())
            }),
        )
    }

    fn next(&self, kind: Kind, previous: bool) -> Option<&str> {
        let (current, default) = match kind {
            Kind::Audio => (self.audio.as_str(), self.default_audio_id()),
            Kind::Subtitle => (self.subtitle_id(), None),
        };
        let ids = self.options[kind.catalog_key()]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|track| track["id"].as_str())
            .filter(|id| !id.is_empty() && Some(*id) != default);
        fn step<'a>(
            mut ids: impl Iterator<Item = &'a str>,
            current: &str,
            default: Option<&str>,
        ) -> Option<&'a str> {
            if current.is_empty() || Some(current) == default {
                ids.next()
            } else {
                // The empty ID restores default audio or disables subtitles.
                Some(
                    ids.find(|id| *id == current)
                        .and_then(|_| ids.next())
                        .unwrap_or(""),
                )
            }
        }
        if previous {
            step(ids.rev(), current, default)
        } else {
            step(ids, current, default)
        }
    }

    fn join_discovery(&mut self, request: Option<Discovery>) -> bool {
        if let Some(Work::Catalog { action, .. }) = &mut self.job {
            if request.is_some() {
                *action = request;
            }
            return true;
        }
        false
    }

    fn request_cycle(&mut self, kind: Kind, previous: bool, enable: bool) -> Cycle {
        if !self.ready
            || self.join_discovery(Some(Discovery::Cycle {
                kind,
                previous,
                enable,
            }))
        {
            return Cycle::Unchanged;
        }
        self.error.clear();
        match self.next(kind, previous) {
            Some(id) => Cycle::Select(id.to_owned()),
            None if !self.discovered => Cycle::Discover,
            None => Cycle::Unchanged,
        }
    }

    fn finish_catalog(&mut self, catalog: Value, settings: &Value) -> Option<(Kind, String, bool)> {
        let action = match self.job.take()? {
            Work::QuickCatalog { .. } => None,
            Work::Catalog { action, .. } => {
                self.discovered = true;
                action
            }
            Work::Caption { .. } => return None,
        };
        self.merge_catalog(catalog);
        match action {
            Some(Discovery::Cycle {
                kind,
                previous,
                enable,
            }) => self
                .next(kind, previous)
                .map(|id| (kind, id.to_owned(), enable)),
            Some(Discovery::EnableSubtitle) => self
                .subtitle_to_enable(settings)
                .map(|id| (Kind::Subtitle, id.to_owned(), true)),
            None => None,
        }
    }

    fn subtitle_to_enable(&self, settings: &Value) -> Option<&str> {
        self.subtitle_match(settings)
            .and_then(|(_, track)| track["id"].as_str())
            .or_else(|| self.next(Kind::Subtitle, false))
            .filter(|id| !id.is_empty())
    }

    fn stop_caption_work(&mut self, keep_discovery: bool) {
        match &mut self.job {
            Some(Work::Caption { .. }) => self.cancel_work(),
            Some(Work::QuickCatalog { .. }) if !keep_discovery => self.cancel_work(),
            Some(Work::Catalog { action, .. })
                if matches!(
                    action,
                    Some(
                        Discovery::Cycle {
                            kind: Kind::Subtitle,
                            ..
                        } | Discovery::EnableSubtitle
                    )
                ) =>
            {
                *action = None
            }
            _ => {}
        }
    }

    pub fn snapshot(&self) -> Value {
        let mut result = self.options.clone();
        result["video"] = json!(self.video);
        result["audio_id"] = json!(self.audio);
        result["subtitle_id"] = json!(self.subtitle_id());
        result["loading"] = json!(!self.ready || self.busy());
        result["error"] = json!(self.error);
        result
    }

    fn acknowledged(&mut self, event: &Value) -> CaptionAck {
        let Some(Submission(sent)) = self
            .pending
            .take_if(|pending| Some(caption_id(&pending.0)) == event["id"].as_str())
        else {
            return CaptionAck::Idle;
        };
        let same = match (&sent, &self.caption) {
            (Some(sent), Some(wanted)) => Arc::ptr_eq(sent, wanted),
            (None, None) => true,
            _ => false,
        };
        if !same {
            return CaptionAck::SendNext;
        }
        let error = text(event, "error");
        if !error.is_empty() {
            error.clone_into(&mut self.error);
            self.caption = None;
            if let Some(sent) = sent
                && sent.automatic
            {
                self.failed_captions.push(sent.id.clone());
                return CaptionAck::FindFallback;
            }
        }
        CaptionAck::Idle
    }
}

pub(super) struct Response {
    request: u64,
    result: TrackResult,
}

enum TrackResult {
    Catalog(Result<Value>),
    Caption(Result<TempPath>),
}

async fn download(track: &Value, dir: PathBuf) -> Result<TempPath> {
    let data = source::subtitle(track).await?;
    tokio::task::spawn_blocking(move || {
        let mut file = tempfile::Builder::new()
            .suffix(".vtt")
            .tempfile_in(dir.canonicalize()?)?;
        file.write_all(&data)?;
        Ok(file.into_temp_path())
    })
    .await?
}

impl Controller {
    pub(super) fn track_controls(&self) -> (bool, bool) {
        let audio = self.phase.wants_media() && self.current().is_some_and(youtube);
        (audio, audio && self.tracks.video)
    }

    pub(super) fn track_notice(&self) -> &str {
        let Focus::Track(kind) = self.focus else {
            return "";
        };
        let tracks = &self.tracks;
        if matches!(
            tracks.job,
            Some(Work::QuickCatalog { .. } | Work::Catalog { .. })
        ) {
            "Finding tracks…"
        } else if !tracks.ready || tracks.job.is_some() || tracks.pending.is_some() {
            "Updating tracks…"
        } else if !tracks.error.is_empty() {
            &tracks.error
        } else if tracks.discovered && tracks.next(kind, false).is_none() {
            match kind {
                Kind::Audio => "No alternate audio tracks found",
                Kind::Subtitle => "No subtitles found",
            }
        } else {
            ""
        }
    }

    pub(super) async fn track_command(&mut self, command: &Value) -> Result<()> {
        let index = self
            .lib
            .index()
            .filter(|&index| {
                let item = &self.lib.queue[index];
                item["key"] == command["key"] && youtube(item)
            })
            .context("Choose the currently playing YouTube video")?;
        let kind = match text(command, "op") {
            "audio_track" => Some(Kind::Audio),
            "subtitle" => Some(Kind::Subtitle),
            "tracks" => None,
            _ => unreachable!(),
        };
        if let Some(kind) = kind
            && command["cycle"] == true
        {
            if self.phase != Phase::Loaded || (kind == Kind::Subtitle && !self.tracks.video) {
                return Ok(());
            }
            let previous = command["previous"] == true;
            let enable = command["enable"] != false;
            return match self.tracks.request_cycle(kind, previous, enable) {
                Cycle::Unchanged => Ok(()),
                Cycle::Select(id) => self.select_track(kind, &id, enable).await,
                Cycle::Discover => {
                    let action = Discovery::Cycle {
                        kind,
                        previous,
                        enable,
                    };
                    let result = self.discover_tracks(index, Some(action), false);
                    if let Err(error) = &result {
                        self.tracks.error = media::diagnostic(error);
                    }
                    result
                }
            };
        }
        let id = text(command, "id");
        if kind == Some(Kind::Subtitle) && id.is_empty() && command["enable"] != true {
            return self.select_track(Kind::Subtitle, id, true).await;
        }
        ensure!(
            self.phase == Phase::Loaded && self.tracks.ready,
            "Wait for playback to start"
        );
        match kind {
            Some(Kind::Subtitle) if id.is_empty() && command["enable"] == true => {
                ensure!(self.tracks.video, "Subtitles require video playback");
                let preferences = self.lib.settings["subtitle_preferences"]
                    .as_array()
                    .is_some_and(|prefs| !prefs.is_empty());
                let choices = self.tracks.options["subtitles"]
                    .as_array()
                    .is_some_and(|tracks| !tracks.is_empty());
                let needs_match = preferences
                    && self
                        .tracks
                        .subtitle_match(&self.lib.settings)
                        .is_none_or(|(score, _)| score != u8::MAX);
                if !self.tracks.discovered && self.tool.is_some() && (!choices || needs_match) {
                    return self.discover_tracks(index, Some(Discovery::EnableSubtitle), false);
                }
                let id = self
                    .tracks
                    .subtitle_to_enable(&self.lib.settings)
                    .context("No subtitles found")?
                    .to_owned();
                self.select_track(Kind::Subtitle, &id, true).await
            }
            Some(kind) => {
                self.select_track(kind, id, command["enable"] != false)
                    .await
            }
            None => {
                ensure!(
                    !matches!(
                        self.tracks.job,
                        Some(Work::Caption {
                            automatic: false,
                            ..
                        })
                    ),
                    "A track change is in progress"
                );
                self.discover_tracks(index, None, false)
            }
        }
    }

    fn track_job(&mut self, work: impl Future<Output = TrackResult> + Send + 'static) -> Job {
        self.tracks.cancel_work();
        let request = self.tracks.request;
        let generation = self.generation;
        let updates = self.updates.clone();
        Job(tokio::spawn(async move {
            let result = work.await;
            let _ = updates
                .send(Update::Tracks(generation, Response { request, result }))
                .await;
        }))
    }

    fn discover_tracks(
        &mut self,
        index: usize,
        action: Option<Discovery>,
        automatic: bool,
    ) -> Result<()> {
        if !automatic && self.tracks.join_discovery(action) {
            return Ok(());
        }
        let tool = self.tool.clone().context("YouTube tools are not ready")?;
        let video = text(&self.lib.queue[index], "id").to_owned();
        let resolver = self.resolver.clone();
        if automatic {
            // Spend at most one quick lookup per clip, even on a miss,
            // cancellation or an error. Manual discovery remains available.
            self.tracks.quick_attempted = true;
            self.tracks.job = Some(Work::QuickCatalog {
                _job: self.track_job(async move {
                    TrackResult::Catalog(resolver.quick_tracks(&tool, &video).await)
                }),
            });
        } else {
            self.tracks.error.clear();
            // Cancel any quick lookup rather than treating it as a full list.
            self.tracks.job = Some(Work::Catalog {
                _job: self.track_job(async move {
                    TrackResult::Catalog(resolver.tracks(&tool, &video).await)
                }),
                action,
            });
        }
        Ok(())
    }

    fn download_caption(&mut self, track: Value, automatic: bool) {
        let id = text(&track, "id").to_owned();
        let label = text(&track, "label").to_owned();
        let dir = self.options.runtime.clone();
        self.tracks.job = Some(Work::Caption {
            _job: self.track_job(async move { TrackResult::Caption(download(&track, dir).await) }),
            id,
            label,
            automatic,
        });
    }

    pub(super) fn track_playback_started(&mut self) {
        if !self.tracks.started {
            self.tracks.started = true;
            self.auto_subtitles();
        }
    }

    pub(super) fn auto_subtitles(&mut self) {
        // Already downloaded captions are attached by tracks_loaded, even
        // offline. Looking up tracks or downloading a new caption is online.
        if self.phase != Phase::Loaded
            || !self.tracks.ready
            || !self.tracks.video
            || self.tracks.job.is_some()
            || self.player.cached()
            || !self.resolver.can_speculate()
            || self.lib.settings["subtitles_enabled"] != true
            || self.lib.settings["subtitle_preferences"]
                .as_array()
                .is_none_or(Vec::is_empty)
            || !self.current().is_some_and(youtube)
        {
            return;
        }
        // Use the best available language match immediately, including a
        // fallback. Discover in the background only if none is usable.
        if let Some((_, track)) = self.tracks.preferred_subtitle(&self.lib.settings) {
            if track["id"] != caption_id(&self.tracks.caption) {
                self.download_caption(track.clone(), true);
            }
            return;
        }
        if self.tracks.started
            && !self.tracks.discovered
            && !self.tracks.quick_attempted
            && self.tool.is_some()
            && let Some(index) = self.lib.index()
        {
            if let Err(error) = self.discover_tracks(index, None, true) {
                self.tracks.error = media::diagnostic(&error);
            }
        }
    }

    pub(super) async fn subtitle_settings_changed(&mut self) -> Result<()> {
        self.tracks
            .stop_caption_work(self.lib.settings["subtitles_enabled"] == true);
        self.tracks.failed_captions.clear();
        if let Some(caption) = &self.tracks.caption
            && self
                .tracks
                .preferred_subtitle(&self.lib.settings)
                .is_none_or(|(_, track)| track["id"] != caption.id)
        {
            self.tracks.caption = None;
            if self.tracks.ready && self.tracks.video {
                self.send_caption().await?;
            }
        }
        self.auto_subtitles();
        Ok(())
    }

    async fn select_track(&mut self, kind: Kind, id: &str, enable: bool) -> Result<()> {
        match kind {
            Kind::Audio => {
                if !id.is_empty() && id != self.tracks.audio {
                    self.tracks.find("audio", id)?;
                }
                if remember(&mut self.lib.settings, kind, id, true) {
                    self.dirty_lib = true;
                    self.cancel_prefetch();
                    self.refresh_cache().await;
                }
                if !self.tracks.choose_audio(id) {
                    return Ok(());
                }
                self.refreshed = false;
                self.message.clear();
                self.begin(self.position(), false, None).await?;
            }
            Kind::Subtitle => {
                if id.is_empty() {
                    self.dirty_lib |= remember(&mut self.lib.settings, kind, id, true);
                    self.tracks.stop_caption_work(false);
                    self.tracks.caption = None;
                    if self.phase == Phase::Loaded && self.tracks.ready && self.tracks.video {
                        self.send_caption().await?;
                    }
                    return Ok(());
                }
                ensure!(self.tracks.video, "Subtitles require video playback");
                let track = catalog_entry(&self.tracks.catalog, "subtitles", id)
                    .context("That track is unavailable. Refresh the track list.")?;
                self.dirty_lib |= remember(&mut self.lib.settings, kind, id, enable);
                if !enable {
                    return Ok(());
                }
                if let Some(Work::Caption {
                    id: downloading,
                    automatic,
                    ..
                }) = &mut self.tracks.job
                    && downloading.as_str() == id
                {
                    *automatic = false;
                    return Ok(());
                }
                if caption_id(&self.tracks.caption) == id {
                    self.tracks.stop_caption_work(true);
                    return Ok(());
                }
                let track = track.clone();
                self.tracks.failed_captions.retain(|failed| failed != id);
                self.download_caption(track, false);
                self.tracks.error.clear();
            }
        }
        Ok(())
    }

    pub(super) async fn track_result(&mut self, response: Response) -> Result<()> {
        if response.request != self.tracks.request {
            return Ok(());
        }
        match response.result {
            TrackResult::Catalog(Ok(catalog)) => {
                if let Some((kind, id, enable)) =
                    self.tracks.finish_catalog(catalog, &self.lib.settings)
                {
                    self.select_track(kind, &id, enable).await?;
                }
                self.auto_subtitles();
            }
            TrackResult::Caption(Ok(path)) => {
                if let Some(Work::Caption {
                    id,
                    label,
                    automatic,
                    ..
                }) = self.tracks.job.take()
                {
                    self.tracks.caption = Some(Arc::new(Caption {
                        id,
                        label,
                        path,
                        automatic,
                    }));
                    self.send_caption().await?;
                    self.auto_subtitles();
                }
            }
            TrackResult::Catalog(Err(error)) | TrackResult::Caption(Err(error)) => {
                self.tracks.error = media::diagnostic(&error);
                match self.tracks.job.take() {
                    Some(Work::Catalog { action, .. }) => {
                        // Full discovery did not finish, but don't schedule an
                        // automatic lookup right after a manual failure.
                        self.tracks.quick_attempted = true;
                        if matches!(action, Some(Discovery::EnableSubtitle))
                            && let Some(id) = self
                                .tracks
                                .subtitle_to_enable(&self.lib.settings)
                                .map(str::to_owned)
                        {
                            self.select_track(Kind::Subtitle, &id, true).await?;
                        }
                        self.auto_subtitles();
                    }
                    Some(Work::Caption {
                        id,
                        automatic: true,
                        ..
                    }) => {
                        self.tracks.failed_captions.push(id);
                        self.auto_subtitles();
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub(super) async fn tracks_loaded(&mut self) -> Result<()> {
        self.tracks.ready = true;
        let tracks = self.track_controls();
        self.focus.clamp_tracks(tracks);
        // Every mpv file-loaded resets external tracks, including after an
        // internal player restart while an Off command was in flight.
        self.tracks.pending = None;
        if self.tracks.video && self.tracks.caption.is_some() {
            self.send_caption().await?;
        }
        self.auto_subtitles();
        Ok(())
    }

    pub(super) async fn caption_acknowledged(&mut self, event: &Value) -> Result<()> {
        match self.tracks.acknowledged(event) {
            CaptionAck::Idle => {}
            CaptionAck::SendNext => self.send_caption().await?,
            CaptionAck::FindFallback => self.auto_subtitles(),
        }
        Ok(())
    }

    async fn send_caption(&mut self) -> Result<()> {
        if self.tracks.pending.is_some() {
            return Ok(());
        }
        let caption = self.tracks.caption.clone();
        let (id, label, path) = match &caption {
            Some(caption) => (
                caption.id.as_str(),
                caption.label.as_str(),
                caption
                    .path
                    .to_str()
                    .context("Invalid subtitle directory")?,
            ),
            None => ("", "", ""),
        };
        let command = json!({
            "op":"subtitle", "generation":self.generation, "id":id, "label":label, "path":path
        });
        self.send(command).await?;
        self.tracks.pending = Some(Submission(caption));
        self.tracks.error.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn first_caption_press_selects_a_discovered_track_and_cycles_back_to_off() {
        let mut tracks = Tracks {
            ready: true,
            video: true,
            ..Tracks::default()
        };
        assert!(matches!(
            tracks.request_cycle(Kind::Subtitle, false, true),
            Cycle::Discover
        ));
        tracks.job = Some(Work::Catalog {
            _job: Job(tokio::spawn(std::future::pending())),
            action: None,
        });
        assert!(matches!(
            tracks.request_cycle(Kind::Subtitle, false, true),
            Cycle::Unchanged
        ));
        assert_eq!(
            tracks.finish_catalog(
                json!({"subtitles":[{"id":"en","label":"English"}]}),
                &Value::Null,
            ),
            Some((Kind::Subtitle, "en".into(), true))
        );
        tracks.caption = Some(Arc::new(Caption {
            id: "en".into(),
            label: "English".into(),
            path: tempfile::NamedTempFile::new().unwrap().into_temp_path(),
            automatic: false,
        }));
        assert!(
            matches!(tracks.request_cycle(Kind::Subtitle, false, true), Cycle::Select(id) if id.is_empty())
        );
    }

    #[tokio::test]
    async fn quick_catalog_does_not_close_or_absorb_manual_discovery() {
        let mut tracks = Tracks {
            ready: true,
            video: true,
            job: Some(Work::QuickCatalog {
                _job: Job(tokio::spawn(std::future::pending())),
            }),
            ..Tracks::default()
        };
        assert!(matches!(
            tracks.request_cycle(Kind::Subtitle, false, true),
            Cycle::Discover
        ));
        let settings = json!({"subtitles_enabled":true,"subtitle_preferences":["sub_manual_fr"]});
        assert_eq!(
            tracks.finish_catalog(
                json!({"subtitles":[{"id":"sub_auto_fr","label":"French (automatic)"}]}),
                &settings,
            ),
            None
        );
        assert_eq!(
            tracks.preferred_subtitle(&settings).unwrap().1["id"],
            "sub_auto_fr"
        );
        assert!(matches!(
            tracks.request_cycle(Kind::Audio, false, true),
            Cycle::Discover
        ));
    }

    #[test]
    fn explicit_choices_promote_history_without_losing_it_when_off() {
        let mut settings = json!({
            "audio_preferences":["audio_fr_dub", "audio_en_auto"],
            "subtitle_preferences":["sub_manual_es", "sub_auto_fr"],
            "subtitles_enabled":false
        });
        assert!(remember(&mut settings, Kind::Audio, "audio_en_auto", true));
        assert!(!remember(&mut settings, Kind::Audio, "audio_en_auto", true));
        assert!(remember(
            &mut settings,
            Kind::Audio,
            "audio_en-us_original",
            true
        ));
        assert_eq!(
            settings["audio_preferences"],
            json!(["original", "audio_en_auto", "audio_fr_dub"])
        );
        assert!(remember(&mut settings, Kind::Audio, "audio_fr_dub", true));
        assert!(remember(&mut settings, Kind::Audio, "", true));
        assert_eq!(settings["audio_preferences"][0], "original");
        assert!(remember(
            &mut settings,
            Kind::Subtitle,
            "sub_auto_fr",
            false
        ));
        assert_eq!(settings["subtitle_preferences"][0], "sub_auto_fr");
        assert_eq!(settings["subtitles_enabled"], false);
        assert!(remember(&mut settings, Kind::Subtitle, "sub_auto_fr", true));
        assert_eq!(settings["subtitles_enabled"], true);
        assert!(remember(&mut settings, Kind::Subtitle, "", true));
        assert_eq!(settings["subtitles_enabled"], false);
        assert!(!remember(
            &mut settings,
            Kind::Subtitle,
            "sub_auto_fr?private",
            true
        ));
        assert_eq!(
            settings["subtitle_preferences"],
            json!(["sub_auto_fr", "sub_manual_es"])
        );
    }

    #[test]
    fn cached_automatic_audio_does_not_become_a_strict_override_on_retry() {
        let mut tracks = Tracks::default();
        tracks.prepare(&mut json!({"audio":{"audio_track":"audio_fr_auto"}}));
        assert_eq!(tracks.snapshot()["audio_id"], "audio_fr_auto");
        let mut settings = json!({"audio_preferences":["audio_fr_dub"]});
        tracks.apply_audio(&mut settings);
        assert_eq!(settings, json!({"audio_preferences":["audio_fr_dub"]}));
        tracks.restore_default_audio();
        tracks.apply_audio(&mut settings);
        assert_eq!(settings["audio_preferences"], json!([]));
    }

    #[tokio::test]
    async fn manual_cycle_can_cancel_an_automatic_download_before_acknowledgment() {
        let mut tracks = Tracks {
            ready: true,
            video: true,
            ..Tracks::default()
        };
        tracks.set_catalog(json!({"subtitles":[{"id":"sub_auto_fr","label":"French"}]}));
        tracks.job = Some(Work::Caption {
            _job: Job(tokio::spawn(std::future::pending())),
            id: "sub_auto_fr".into(),
            label: "French".into(),
            automatic: true,
        });
        assert_eq!(tracks.snapshot()["subtitle_id"], "sub_auto_fr");
        assert!(
            matches!(tracks.request_cycle(Kind::Subtitle, false, true), Cycle::Select(id) if id.is_empty())
        );
        let stale = tracks.request;
        tracks.cancel_work();
        assert_ne!(tracks.request, stale);
        assert_eq!(tracks.snapshot()["subtitle_id"], "");
    }

    #[test]
    fn default_audio_is_not_reloaded_as_a_duplicate_choice() {
        let mut tracks = Tracks {
            ready: true,
            ..Tracks::default()
        };
        tracks.prepare(&mut json!({
            "audio":{"audio_label":"English (original)"},
            "tracks":{"audio":[{"id":"en","label":"English (original)"}]}
        }));
        assert!(!tracks.choose_audio("en"));
        assert_eq!(tracks.snapshot()["audio_id"], "en");
        assert!(!tracks.choose_audio(""));
        assert_eq!(tracks.snapshot()["audio_id"], "");
        assert!(matches!(
            tracks.request_cycle(Kind::Audio, false, true),
            Cycle::Discover
        ));
        tracks.set_catalog(json!({"audio":[
            {"id":"en","label":"English (original)"}, {"id":"fr","label":"French"}
        ]}));
        assert!(
            matches!(tracks.request_cycle(Kind::Audio, false, true), Cycle::Select(id) if id == "fr")
        );
        tracks.audio = "fr".into();
        assert!(
            matches!(tracks.request_cycle(Kind::Audio, false, true), Cycle::Select(id) if id.is_empty())
        );
    }

    #[test]
    fn recovering_playback_does_not_hide_previously_available_languages() {
        let mut tracks = Tracks::default();
        tracks.set_catalog(json!({
            "audio":[{"id":"en","label":"Original"},{"id":"fr","label":"French"}],
            "subtitles":[{"id":"fr","label":"French","url":"https://example.org/caption"}]
        }));
        tracks.invalidate();
        tracks.prepare(&mut json!({"video":{},"tracks":{"audio":[{"id":"en","label":"Original"}],"subtitles":[]}}));
        assert_eq!(tracks.find("audio", "fr").unwrap()["label"], "French");
        assert_eq!(
            tracks.find("subtitles", "fr").unwrap()["url"],
            "https://example.org/caption"
        );
        assert_eq!(
            tracks.snapshot()["subtitles"],
            json!([{"id":"fr","label":"French"}])
        );
    }

    #[test]
    fn signed_caption_urls_stay_private_and_failed_requests_do_not_select_a_language() {
        let mut tracks = Tracks::default();
        tracks.set_catalog(json!({"subtitles":[{"id":"en", "label":"English", "url":"https://example.org/private"}]}));
        assert_eq!(
            tracks.snapshot()["subtitles"],
            json!([{"id":"en","label":"English"}])
        );
        assert!(
            tracks
                .find("subtitles", "https://example.org/private")
                .is_err()
        );
        tracks.ready = true;
        tracks.caption = Some(Arc::new(Caption {
            id: "en".into(),
            label: "English".into(),
            path: tempfile::NamedTempFile::new().unwrap().into_temp_path(),
            automatic: false,
        }));
        tracks.pending = Some(Submission(tracks.caption.clone()));
        tracks.acknowledged(&json!({"id":"de","error":"stale"}));
        assert_eq!(tracks.snapshot()["loading"], true);
        tracks.acknowledged(&json!({"id":"en","error":"Could not load subtitles"}));
        let state = tracks.snapshot();
        assert_eq!(state["loading"], false);
        assert_eq!(state["subtitle_id"], "");
        assert_eq!(state["error"], "Could not load subtitles");
    }

    #[test]
    fn late_caption_ack_keeps_the_new_choice_and_releases_the_old_file() {
        let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let submitted_path = path.to_path_buf();
        let mut tracks = Tracks {
            pending: Some(Submission(Some(Arc::new(Caption {
                id: "sub_manual_en".into(),
                label: "Old English".into(),
                path,
                automatic: true,
            })))),
            caption: Some(Arc::new(Caption {
                id: "sub_manual_en".into(),
                label: "New English".into(),
                path: tempfile::NamedTempFile::new().unwrap().into_temp_path(),
                automatic: false,
            })),
            ..Tracks::default()
        };
        assert!(submitted_path.exists());
        assert!(matches!(
            tracks.acknowledged(&json!({"id":"sub_manual_en","error":"late failure"})),
            CaptionAck::SendNext
        ));
        assert!(!submitted_path.exists());
        assert_eq!(tracks.subtitle_id(), "sub_manual_en");
        assert!(tracks.error.is_empty());
    }

    #[test]
    fn failed_caption_falls_back_until_its_url_is_refreshed() {
        let mut tracks = Tracks::default();
        tracks.set_catalog(json!({"subtitles":[
            {"id":"sub_manual_fr-ca","url":"https://example.org/first"},
            {"id":"sub_auto_fr"}
        ]}));
        let settings =
            json!({"subtitles_enabled":true,"subtitle_preferences":["sub_manual_fr-ca"]});
        tracks.failed_captions.push("sub_manual_fr-ca".into());
        assert_eq!(
            tracks.preferred_subtitle(&settings).unwrap().1["id"],
            "sub_auto_fr"
        );
        tracks.merge_catalog(json!({"subtitles":[
            {"id":"sub_manual_fr-ca","url":"https://example.org/updated"}
        ]}));
        let (score, selected) = tracks.preferred_subtitle(&settings).unwrap();
        assert_eq!(score, u8::MAX);
        assert_eq!(selected["id"], "sub_manual_fr-ca");
    }
}

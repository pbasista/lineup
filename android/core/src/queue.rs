use std::{
    cell::Cell,
    fs::{self, File},
    io::{BufReader, BufWriter, ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::{
    library_model::{
        Library, available, key, live, live_playback, number,
        operations::{find_item, shuffle_items},
        order::{Advance, RepeatOne, next_step},
        resume, set_resume, text, youtube_thumbnail,
    },
    youtube::{parse_link, video_id},
};

mod commands;
mod history;
mod portability;
mod settings;

use commands::{Import, selector};
use history::{Capture, History};

const LIBRARY_FILE: &str = "queue.json";
const POSITION_FILE: &str = "position.json";
const TRACK_LIMIT: usize = 160;

pub struct Queue {
    dir: PathBuf,
    library: Library,
    revision: u64,
    // The cursor survives a stop and process restart. Only an armed cursor is
    // in the actual player. Play intent survives buffering and suppression.
    armed: bool,
    play: bool,
    position: f64,
    duration: f64,
    youtube_live: bool,
    player: PlayerStatus,
    error: String,
    counted_play: bool,
    last_volume: u64,
    tracks: Value,
    audio_choice: Option<String>,
    subtitle_choice: String,
    subtitle_restore: SubtitleRestore,
    segments: Value,
    undo_skip: bool,
    import: Option<Import>,
    history: History,
    extras: Map<String, Value>,
    saved_library: Cell<Option<u64>>,
    saved_position: Cell<Option<(u64, f64)>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SubtitleRestore {
    #[default]
    Waiting,
    Discovering,
    Done,
}

#[derive(Default, Serialize)]
struct PlayerStatus {
    playing: bool,
    loading: bool,
    #[serde(skip)]
    standby: bool,
    quality: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    quality_notice: Option<&'static str>,
    video: String,
    audio: String,
    hdr: bool,
    tunnel: bool,
    cached: bool,
    subtitle: String,
    subtitles: Vec<Subtitle>,
    #[serde(flatten)]
    metrics: PlaybackMetrics,
    #[serde(flatten)]
    video_geometry: VideoGeometry,
    #[serde(flatten)]
    osd: OsdDisplay,
}

#[derive(Default, Serialize)]
struct VideoGeometry {
    #[serde(skip_serializing_if = "Option::is_none")]
    video_width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    video_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    video_fps: Option<f64>,
}

#[derive(Clone, Copy, Default, Serialize)]
struct OsdDisplay {
    #[serde(skip_serializing_if = "Option::is_none")]
    osd_width: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    osd_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    osd_refresh_hz: Option<f64>,
}

#[derive(Clone, Copy, Default, Serialize)]
struct PlaybackMetrics {
    dropped: u64,
    skipped: u64,
    underruns: u64,
    #[serde(rename = "nativeUnderruns", skip_serializing_if = "Option::is_none")]
    native_underruns: Option<u64>,
    rendered: u64,
    stalls: u64,
    transitions: u64,
}

#[derive(Serialize)]
struct Subtitle {
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
    language: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    label: String,
}

#[derive(Default)]
struct Effects {
    list_change: bool,
    plan: bool,
    restart: bool,
    dirty: bool,
    save: bool,
    transport: Option<Value>,
    import: Option<Value>,
    cancel_import: Option<String>,
    playback_activity: bool,
    receipt: Option<Value>,
}

#[derive(Serialize, Deserialize)]
struct Position {
    revision: u64,
    seconds: f64,
}

impl Queue {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let saved: Option<Library> = read_saved(dir, LIBRARY_FILE)?;
        let mut saved_library = saved.as_ref().map(|library| library.revision);
        let mut library = saved.unwrap_or_else(|| Library::new(settings::defaults()));
        if settings::migrate(&mut library.settings) {
            saved_library = None;
        }
        ensure!(
            library
                .playlists
                .iter()
                .any(|p| p.key == library.active_playlist),
            "Active playlist not found"
        );
        let saved = read_saved::<Position>(dir, POSITION_FILE)?.filter(|pos| {
            pos.revision == library.revision && pos.seconds.is_finite() && pos.seconds >= 0.
        });
        let (position, duration, youtube_live) = if let Some(index) = library.index() {
            let item = &mut library.queue[index];
            if let Some(pos) = &saved {
                set_resume(item, pos.seconds);
            }
            (
                resume(item),
                playback_duration(item),
                item["youtube_live"] == true,
            )
        } else {
            library.current = None;
            (0., 0., false)
        };
        let last_volume = library.settings["volume"]
            .as_u64()
            .filter(|&v| v > 0)
            .unwrap_or(55);
        Ok(Self {
            dir: dir.to_owned(),
            revision: library.revision,
            library,
            armed: false,
            play: false,
            position,
            duration,
            youtube_live,
            player: PlayerStatus::default(),
            error: String::new(),
            counted_play: false,
            last_volume,
            tracks: Value::Null,
            audio_choice: None,
            subtitle_choice: String::new(),
            subtitle_restore: SubtitleRestore::default(),
            segments: Value::Array(Vec::new()),
            undo_skip: false,
            import: None,
            history: History::default(),
            extras: Map::new(),
            saved_library: Cell::new(saved_library),
            saved_position: Cell::new(saved.map(|pos| (pos.revision, pos.seconds))),
        })
    }

    pub fn checkpoint(&self) -> Result<()> {
        // Hot progress checkpoints only touch the small sidecar. Its revision
        // must match the saved cursor, including after a crash between renames.
        let revision = self.library.revision;
        if self.saved_library.get() != Some(revision) {
            write_saved(&self.dir, LIBRARY_FILE, &self.library)?;
            self.saved_library.set(Some(revision));
        }
        if self.saved_position.get() != Some((revision, self.position)) {
            write_saved(
                &self.dir,
                POSITION_FILE,
                &Position {
                    revision,
                    seconds: self.position,
                },
            )?;
            self.saved_position.set(Some((revision, self.position)));
        }
        Ok(())
    }

    pub(crate) fn settings(&self) -> &Value {
        &self.library.settings
    }

    pub(crate) fn extras_mut(&mut self) -> &mut Map<String, Value> {
        &mut self.extras
    }

    pub(crate) fn current_item(&self) -> Option<&Value> {
        self.library.index().map(|index| &self.library.queue[index])
    }

    pub(crate) fn telemetry(&self) -> Value {
        let mut state = self.telemetry_without_cache_maps();
        for field in ["cache_coverage", "cache_downloads"] {
            if let Some(value) = self.extras.get(field) {
                state[field] = value.clone();
            }
        }
        state
    }

    pub(crate) fn cache_downloads(&self) -> Option<&Value> {
        self.extras.get("cache_downloads")
    }

    pub(crate) fn telemetry_without_cache_maps(&self) -> Value {
        let mut state = json!(&self.player);
        state["active_playlist"] = json!(self.library.active_playlist);
        state["current"] = json!(self.library.current);
        state["repeat"] = json!(self.repeat());
        state["volume"] = json!(self.volume());
        state["mode"] = json!(self.mode());
        state["prefer_sdr"] = json!(self.prefer_sdr());
        state["position"] = json!(self.position);
        state["duration"] = json!(self.duration);
        state["error"] = json!(self.error);
        let mut player = state
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "active_playlist" | "current" | "mode" | "repeat" | "prefer_sdr"
                )
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Map<_, _>>();
        player.insert("status".into(), json!(self.player_state()));
        player.insert(
            "video_active".into(),
            json!(self.armed && self.mode() != "audio"),
        );
        for (alias, native) in [
            ("width", "video_width"),
            ("height", "video_height"),
            ("fps", "video_fps"),
        ] {
            if let Some(value) = player.get(native).cloned() {
                player.insert(alias.into(), value);
            }
        }
        if let Some(still) = self.extras.get("still")
            && still["key"].as_str().is_some()
            && still["key"].as_str() == self.library.current.as_deref()
            && self.current_item().is_some_and(live)
        {
            player.insert(
                "status".into(),
                json!(if self.play && !self.player.standby {
                    "playing"
                } else {
                    "paused"
                }),
            );
            player.insert("live_still".into(), json!(true));
            player.insert("still_at".into(), still["at"].clone());
            player.insert("still_interval".into(), still["interval"].clone());
            player.insert("still_source".into(), json!("ONVIF"));
            player.insert("still_failed".into(), json!(still["failed"] == true));
        } else if self.player.cached {
            player.insert("cache_status".into(), json!("full"));
        } else if let Some(map) = self.extras.get("cache_coverage")
            && let Some(item) = self.current_item().filter(|item| !live_playback(item))
            && let Some(coverage) = map.get(text(item, "id"))
        {
            player.insert("cache_status".into(), coverage.clone());
        }
        state["player"] = Value::Object(player);
        state["revision"] = json!(self.revision);
        state["settings"] = self.library.settings.clone();
        let mut playback = json!(self.library.playback);
        playback[&self.library.active_playlist]["current"] = state["current"].clone();
        state["playback"] = playback;
        state["playback_active"] = json!(self.armed);
        state["message"] = state["error"].clone();
        state["history"] = self.history.snapshot();
        state["tracks"] = self.tracks_view();
        state["segments"] = self.segments.clone();
        state["undo_skip"] = json!(self.undo_skip);
        state["imports"] = self
            .import
            .iter()
            .filter(|import| import.web)
            .map(Import::snapshot)
            .collect();
        state.as_object_mut().unwrap().extend(
            self.extras
                .iter()
                .filter(|(field, _)| {
                    !matches!(field.as_str(), "cache_coverage" | "cache_downloads")
                })
                .map(|(field, value)| (field.clone(), value.clone())),
        );
        state
    }

    fn player_state(&self) -> &'static str {
        if !self.error.is_empty() && self.library.current.is_some() && !self.armed {
            "error"
        } else if !self.armed {
            if self.library.current.is_some() {
                "paused"
            } else {
                "idle"
            }
        } else if !self.play || self.player.standby {
            "paused"
        } else if self.player.loading {
            if self.player.quality.is_empty() {
                "loading"
            } else {
                "buffering"
            }
        } else if self.player.playing {
            "playing"
        } else {
            "buffering"
        }
    }

    pub(crate) fn status(&self) -> Value {
        let mut state = self.telemetry();
        state["queue"] = self.public_items(&self.library.queue);
        state
    }

    pub(crate) fn playlists(&self) -> Value {
        self.library
            .playlists
            .iter()
            .map(|list| {
                let items = self.library.saved_items(list);
                let mut view = json!({"key":list.key, "name":list.name,"count":items.len()});
                view["items"] = self.public_items(items);
                view
            })
            .collect()
    }

    pub fn state(&self) -> Value {
        let mut state = self.status();
        state["playlists"] = self.playlists();
        state
    }

    pub(crate) fn tv_model(&self) -> Value {
        let playlists: Vec<_> = self.library.playlists.iter().map(|list| {
            json!({"key":list.key,"name":list.name,"count":self.library.saved_items(list).len()})
        }).collect();
        json!({"current":self.library.current,"active_playlist":self.library.active_playlist,
            "queue":self.public_items(&self.library.queue),"playlists":playlists})
    }

    fn public_items(&self, items: &[Value]) -> Value {
        items.iter().map(public_item).collect()
    }

    pub fn apply(&mut self, command: Value) -> Result<Value> {
        let op = required(&command, "op")?;
        if matches!(op, "next" | "previous")
            && self.armed
            && !self.youtube_live
            && let Some(checkpoint) = command.get("_step_checkpoint")
            && checkpoint["key"].as_str() == self.library.current.as_deref()
            && let Some(position) = seconds(&checkpoint["position"])
        {
            self.position = position;
        }
        let mut effects = Effects::default();
        let capture = Capture::new(self, &command);
        match op {
            "init" => {
                if self.settings()["autoplay"] == true {
                    self.play_command(&command, &mut effects)?;
                    effects.playback_activity = false;
                } else {
                    effects.plan = true;
                }
            }
            "tick" => self.tick(&command, &mut effects),
            "transition" => self.transition(required(&command, "key")?, &mut effects),
            "ended" => self.ended(required(&command, "key")?, &mut effects),
            "failure" => self.failure(&command, &mut effects)?,
            "metadata" => self.metadata(&command, &mut effects)?,
            "play" | "playlist_play" => self.play_command(&command, &mut effects)?,
            "pause" | "resume" | "toggle" => {
                if op != "pause" && !self.armed {
                    let index = self.resume_index().context("Queue is empty")?;
                    self.select(Some(index), true, true, false, &mut effects);
                } else {
                    self.play = op == "resume" || op == "toggle" && !self.play;
                    if !self.play {
                        effects.dirty |= self.remember();
                    }
                    effects.transport = Some(json!({"op":op}));
                }
                effects.playback_activity = self.play;
            }
            "stop" => {
                if let Some(job) = &mut self.import {
                    job.disarm();
                }
                effects.dirty = self.remember();
                self.armed = false;
                self.play = false;
                self.reset_player(false);
                self.error.clear();
                effects.transport = Some(json!({"op":op}));
            }
            "next" | "previous" => self.step(&command, &mut effects)?,
            "seek" => self.seek(&command, &mut effects)?,
            "settings" | "volume" | "mode" | "prefer_sdr" | "set_mute" => {
                self.configure(&command, &mut effects)?;
            }
            "tracks" | "audio_track" | "subtitle" | "subtitle_track" | "track_catalog" => {
                self.track_command(&command, &mut effects)?;
            }
            "undo_skip" => {
                self.check_current(&command)?;
                ensure!(self.undo_skip, "There is no SponsorBlock skip to undo");
                self.undo_skip = false;
                effects.transport = Some(json!({"op":op,"key": self.library.current}));
            }
            "undo" | "redo" => self.replay(&command, &mut effects)?,
            "subtitles" => {
                let language = command["language"]
                    .as_str()
                    .context("Invalid subtitle language")?;
                ensure!(
                    language.len() <= 128 && !language.chars().any(char::is_control),
                    "Invalid subtitle language"
                );
                self.subtitle_restore = SubtitleRestore::Done;
                effects.transport = Some(json!({"op":op,"language":language}));
            }
            _ => self.edit(&command, &mut effects)?,
        }
        Ok(self.finish(effects, capture, text(&command, "_client")))
    }

    fn finish(&mut self, mut effects: Effects, capture: Option<Capture>, client: &str) -> Value {
        if effects.list_change {
            self.revision = self.revision.wrapping_add(1);
        }
        if let Some(capture) = capture
            && let Some(token) = capture.finish(self, client)
        {
            let receipt = effects.receipt.get_or_insert_with(|| json!({}));
            if receipt.is_object() {
                receipt["undo_token"] = json!(token);
            }
        }
        if effects.dirty || effects.save {
            self.library.revision = self.library.revision.wrapping_add(1);
        }
        let mut result = Map::new();
        if effects.playback_activity {
            result.insert("playbackActivity".into(), Value::Bool(true));
        }
        if let Some(receipt) = effects.receipt {
            result.insert("receipt".into(), receipt);
        }
        if effects.plan {
            result.insert("plan".into(), self.plan(effects.restart));
        }
        if let Some(transport) = effects.transport {
            result.insert("transport".into(), transport);
        }
        if let Some(import) = effects.import {
            result.insert("import".into(), import);
        }
        if let Some(key) = effects.cancel_import {
            result.insert("cancelImport".into(), json!(key));
        }
        if effects.dirty {
            result.insert("dirty".into(), Value::Bool(true));
        } else if effects.save {
            result.insert("save".into(), Value::Bool(true));
        }
        Value::Object(result)
    }

    fn repeat(&self) -> &str {
        self.library.active_playback().map_or("off", |p| &p.repeat)
    }

    fn volume(&self) -> u64 {
        self.library.settings["volume"].as_u64().unwrap_or(55)
    }

    fn mode(&self) -> &str {
        if self.settings()["mode"] == "audio" {
            "audio"
        } else {
            "video"
        }
    }

    fn prefer_sdr(&self) -> bool {
        self.library.settings["prefer_sdr"] == true
    }

    fn resume_index(&self) -> Option<usize> {
        crate::library_model::operations::preferred_index(
            &self.library.queue,
            self.library.current.as_deref(),
        )
    }

    pub(crate) fn plan(&self, restart: bool) -> Value {
        let index = self.armed.then(|| self.library.index()).flatten();
        let current = index.map(|i| self.plan_item(&self.library.queue[i], self.position, true));
        let next = index.and_then(|i| {
            let (next, advance) = self.prepared_next(i)?;
            let clip = &self.library.queue[next];
            let position = advance
                .restart_position(&self.library, clip, true)
                .unwrap_or_else(|| resume(clip));
            Some(self.plan_item(clip, position, false))
        });
        let mut plan = json!({
            "current":current,"next":next,"play":self.play,"restart":restart,
            "mode":self.mode(),"prefer_sdr":self.prefer_sdr(),"volume":self.volume(),
            "repeat":if self.youtube_live { "off" } else { self.repeat() },
            "correct_white_point":self.settings()["correct_white_point"],
            "language":self.settings()["tv_language"],"theme":self.settings()["tv_theme"],
            "categories":self.settings()["categories"],"settings":self.settings()
        });
        // Share Resume's decision without arming the player or exposing a speculative URL.
        if !self.armed
            && let Some(i) = self.resume_index()
        {
            let item = &self.library.queue[i];
            plan["warm_youtube"] =
                (commands::youtube_item(item) && item["youtube_live"] != true).into();
        }
        plan
    }

    pub(crate) fn apply_source_preferences(&self, item: &mut Value) {
        let settings = self.settings();
        let prefer_fps = settings["prefer_fps"] == true
            && self.mode() == "video"
            && commands::youtube_item(item);
        item["audio_preferences"] = settings["audio_preferences"].clone();
        item["max_height"] = settings["max_height"].clone();
        item["prefer_fps"] = json!(prefer_fps);
    }

    fn plan_item(&self, clip: &Value, position: f64, current: bool) -> Value {
        let mut item = clip.clone();
        item["resume"] = json!(position);
        if clip["youtube_live"] == true {
            item["duration"] = json!(0.);
        }
        self.apply_source_preferences(&mut item);
        item["subtitle_preferences"] = self.settings()["subtitle_preferences"].clone();
        item["subtitles_enabled"] = self.settings()["subtitles_enabled"].clone();
        if current && let Some(audio) = &self.audio_choice {
            item["audio_track"] = json!(audio);
        }
        item
    }

    fn prepared_next(&self, current: usize) -> Option<(usize, Advance)> {
        if self.youtube_live {
            return None;
        }
        let (next, advance) = self.next_index(Some(current), true, false)?;
        (next != current
            && !advance.reshuffles()
            && self.library.queue[next]["youtube_live"] != true)
            .then_some((next, advance))
    }

    fn next_index(&self, from: Option<usize>, ended: bool, osd: bool) -> Option<(usize, Advance)> {
        next_step(
            &self.library,
            from,
            ended,
            osd,
            RepeatOne::SelectedFallThrough,
            |items, _, _| items.iter().position(available),
        )
    }

    fn advance_index(
        &mut self,
        next: usize,
        advance: Advance,
        ended: bool,
        effects: &mut Effects,
    ) -> usize {
        // An OSD-only wrap doesn't consume another repeat pass.
        let record = if advance == Advance::OsdWrap {
            Advance::Next
        } else {
            advance
        };
        effects.save |= record.record(&mut self.library);
        if advance.reshuffles() && self.library.queue.len() > 1 {
            shuffle_items(&mut self.library.queue, None);
            effects.dirty = true;
            effects.list_change = true;
            let leaving = if ended {
                None
            } else {
                self.library.current.as_deref()
            };
            self.library
                .queue
                .iter()
                .position(|item| available(item) && Some(text(item, "key")) != leaving)
                .expect("playable member")
        } else {
            next
        }
    }

    fn remember(&mut self) -> bool {
        self.library
            .index()
            .is_some_and(|index| set_resume(&mut self.library.queue[index], self.position))
    }

    fn select_in(
        &mut self,
        playlist: &str,
        index: Option<usize>,
        restart: bool,
        effects: &mut Effects,
    ) -> Result<()> {
        if !self.library.is_active(playlist) {
            effects.dirty |= self.remember();
            self.library.switch_playlist(playlist)?;
            self.armed = false;
            self.reset_status(None, false);
            effects.dirty = true;
            effects.list_change = true;
        } else if self.library.index() != index {
            effects.dirty |= self.remember();
        }
        if restart || self.library.index() != index {
            effects.save |= self.library.reset_repeat_one();
        }
        self.select(index, index.is_some(), true, restart, effects);
        Ok(())
    }

    fn select(
        &mut self,
        index: Option<usize>,
        armed: bool,
        play: bool,
        restart: bool,
        effects: &mut Effects,
    ) {
        if let Some(job) = &mut self.import {
            job.disarm();
        }
        let key = index.map(|i| text(&self.library.queue[i], "key"));
        let changed = self.library.current.as_deref() != key;
        if changed {
            self.library.current = key.map(str::to_owned);
            effects.save = true;
        }
        if let Some(index) = index.filter(|_| restart) {
            effects.dirty |= self.complete(index);
        }
        let restart = restart && index.is_some();
        let armed = armed && index.is_some();
        if changed || restart || self.armed != armed {
            if changed || !armed || !self.armed {
                self.audio_choice = None;
                self.subtitle_choice.clear();
                self.subtitle_restore = SubtitleRestore::Waiting;
            }
            self.reset_status(index, armed);
        }
        self.armed = armed;
        self.play = play && armed;
        self.error.clear();
        effects.plan = true;
        effects.restart = restart;
    }

    fn reset_status(&mut self, index: Option<usize>, loading: bool) {
        let clip = index.map(|i| &self.library.queue[i]);
        self.position = clip.map_or(0., resume);
        self.duration = clip.map_or(0., playback_duration);
        self.youtube_live = clip.is_some_and(|item| item["youtube_live"] == true);
        self.reset_player(loading);
    }

    fn reset_player(&mut self, loading: bool) {
        self.counted_play = false;
        self.tracks = Value::Null;
        self.segments = Value::Array(Vec::new());
        self.undo_skip = false;
        // ExoPlayer's counters and Android's UI mode aren't tied to the current clip.
        self.player = PlayerStatus {
            loading,
            metrics: self.player.metrics,
            osd: self.player.osd,
            ..PlayerStatus::default()
        };
    }

    fn complete(&mut self, index: usize) -> bool {
        let clip = &mut self.library.queue[index];
        let start = number(clip, "start");
        set_resume(clip, start)
    }

    fn transition(&mut self, key: &str, effects: &mut Effects) {
        if !self.armed || self.youtube_live || self.library.current.as_deref() == Some(key) {
            return;
        }
        let Some(current) = self.library.index() else {
            return;
        };
        let next = self.next_index(Some(current), true, false);
        if let Some((next, advance)) = next.filter(|&(i, _)| self.library.queue[i]["key"] == key) {
            effects.dirty = self.complete(current);
            let restart = advance.restart(&self.library, true);
            effects.save |= advance.record(&mut self.library);
            if restart {
                effects.dirty |= self.complete(next);
            }
            // ExoPlayer is already on this clip; only synchronize its upcoming item.
            self.select(Some(next), true, self.play, false, effects);
        } else {
            // An edit may have overtaken the transition callback. Reassert the
            // authoritative window without restarting the current clip if it is loaded.
            effects.plan = true;
        }
    }

    fn ended(&mut self, key: &str, effects: &mut Effects) {
        if !self.armed || self.library.current.as_deref() != Some(key) {
            return;
        }
        let Some(current) = self.library.index() else {
            return;
        };
        // A keyed native end is authoritative, even for an HLS broadcast. Live
        // playback never derives an end from duration or installs a successor.
        effects.dirty = self.complete(current);
        if let Some((next, advance)) = self.next_index(Some(current), true, false) {
            let restart = advance.restart(&self.library, true);
            let next = self.advance_index(next, advance, true, effects);
            self.select(Some(next), true, self.play, restart, effects);
        } else {
            if self
                .library
                .active_playback()
                .is_some_and(|p| p.repeats != 0)
            {
                self.library.active_playback_mut().repeats = 0;
            }
            self.select(None, false, false, false, effects);
        }
    }

    fn tick(&mut self, command: &Value, effects: &mut Effects) {
        if let Some(off) = command["screen_off"].as_bool() {
            self.extras.insert(
                "tv".into(),
                json!({"power": if off { "standby" } else { "on" }}),
            );
        }
        if command.get("osd_refresh_hz").is_some() {
            self.player.osd = OsdDisplay {
                osd_width: positive_dimension(&command["osd_width"]),
                osd_height: positive_dimension(&command["osd_height"]),
                osd_refresh_hz: positive_rate(&command["osd_refresh_hz"]),
            };
        }
        if !self.armed || command["key"].as_str() != self.library.current.as_deref() {
            return;
        }
        self.update_youtube_live(command, effects);
        self.update_tracks(command);
        if !self.youtube_live {
            self.update_segments(command);
            if let Some(position) = seconds(&command["position"]) {
                self.position = position;
            }
            if let Some(duration) = seconds(&command["duration"])
                && duration > 0.
            {
                self.duration = duration;
            }
        }
        let video = self.mode() == "video";
        let notice = text(command, "quality_notice");
        let quality_notice = ["timeout", "unavailable", "limited", "rejected"]
            .into_iter()
            .find(|&code| code == notice)
            .filter(|_| {
                video
                    && !self.youtube_live
                    && self.current_item().is_some_and(commands::youtube_item)
            });
        let player = &mut self.player;
        player.quality_notice = quality_notice;
        if video {
            player.video_geometry = VideoGeometry {
                video_width: positive_dimension(&command["video_width"]),
                video_height: positive_dimension(&command["video_height"]),
                video_fps: positive_rate(&command["video_fps"]),
            };
        }
        player.playing = command["playing"] == true;
        player.loading = command["loading"] == true;
        player.standby = command["standby"] == true;
        player.hdr = command["hdr"] == true;
        player.tunnel = command["tunnel"] == true;
        player.cached = !self.youtube_live && command["cached"] == true;
        let metrics = &mut player.metrics;
        metrics.dropped = command["dropped"].as_u64().unwrap_or(metrics.dropped);
        metrics.skipped = command["skipped"].as_u64().unwrap_or(metrics.skipped);
        metrics.underruns = command["underruns"].as_u64().unwrap_or(metrics.underruns);
        metrics.native_underruns = command["nativeUnderruns"]
            .as_u64()
            .or(metrics.native_underruns);
        metrics.rendered = command["rendered"].as_u64().unwrap_or(metrics.rendered);
        metrics.stalls = command["stalls"].as_u64().unwrap_or(metrics.stalls);
        metrics.transitions = command["transitions"]
            .as_u64()
            .unwrap_or(metrics.transitions);
        update_text(&mut player.quality, text(command, "quality"), 128);
        update_text(&mut player.video, text(command, "video"), 128);
        update_text(&mut player.audio, text(command, "audio"), 128);
        update_text(&mut player.subtitle, text(command, "subtitle"), 128);
        let rows = command["subtitles"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut count = 0;
        for row in rows.iter().take(TRACK_LIMIT) {
            let language = text(row, "language");
            if language.is_empty() || !public_text(language) {
                continue;
            }
            if count == player.subtitles.len() {
                player.subtitles.push(Subtitle {
                    id: String::new(),
                    language: String::new(),
                    label: String::new(),
                });
            }
            update_text(&mut player.subtitles[count].id, text(row, "id"), 128);
            update_text(&mut player.subtitles[count].language, language, 128);
            update_text(&mut player.subtitles[count].label, text(row, "label"), 128);
            count += 1;
        }
        player.subtitles.truncate(count);
        if self.play
            && player.playing
            && !self.counted_play
            && let Some(index) = self.library.index()
        {
            self.counted_play = true;
            let clip = &mut self.library.queue[index];
            clip["plays"] = json!(clip["plays"].as_u64().unwrap_or(0).saturating_add(1));
            effects.dirty = true;
        }
        self.restore_subtitle(effects);
    }

    fn update_youtube_live(&mut self, command: &Value, effects: &mut Effects) {
        let Some(is_live) = command["youtube_live"].as_bool() else {
            return;
        };
        if is_live == self.youtube_live {
            return;
        }
        let Some(id) = self
            .current_item()
            .filter(|item| commands::youtube_item(item))
            .map(|item| text(item, "id").to_owned())
        else {
            return;
        };
        let archived_duration =
            seconds(&command["duration"]).filter(|&value| !is_live && value > 0.);
        for item in self
            .library
            .matching_items_mut(|item| item["id"] == id && commands::youtube_item(item))
        {
            if is_live {
                item["youtube_live"] = json!(true);
                item["duration"] = json!(0.);
                set_resume(item, 0.);
            } else {
                item.as_object_mut().unwrap().remove("youtube_live");
                if let Some(duration) = archived_duration {
                    item["duration"] = json!(duration);
                }
            }
        }
        self.youtube_live = is_live;
        if is_live {
            self.position = 0.;
            self.duration = 0.;
            self.segments = Value::Array(Vec::new());
            self.undo_skip = false;
        }
        // Withdraw or restore the prepared successor, and refresh the published item now
        // rather than waiting for play counts or another library change.
        effects.plan = true;
        effects.dirty = true;
    }

    fn failure(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        if let Some(key) = optional(command, "key")? {
            if !self.armed || self.library.current.as_deref() != Some(key) {
                return Ok(());
            }
            if command["code"] == "audio_track_unavailable"
                && self
                    .audio_choice
                    .as_deref()
                    .is_some_and(|id| !id.is_empty())
            {
                self.audio_choice = Some(String::new());
                effects.plan = true;
                return Ok(());
            }
            if command["_live_fallback"] == true && self.current_item().is_some_and(live) {
                self.player.playing = false;
                self.player.loading = true;
            } else {
                self.play = false;
                self.armed = false;
                self.reset_player(false);
            }
            // Keep the last confirmed position available for a deliberate retry.
            effects.dirty = self.remember();
        }
        update_text(&mut self.error, text(command, "error"), 400);
        if self.error.is_empty() {
            self.error.push_str("Playback request failed");
        }
        Ok(())
    }

    fn metadata(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let id = required(command, "id")?;
        ensure!(video_id(id) || fixture_id(id), "Invalid video ID");
        let title = title(text(command, "title"), "", 400);
        let duration = seconds(&command["duration"]).filter(|&value| value > 0.);
        let mut fields = Map::new();
        if !title.is_empty() {
            fields.insert("title".into(), json!(title));
        }
        if let Some(duration) = duration {
            fields.insert("duration".into(), json!(duration));
        }
        for field in ["channel", "upload_date"] {
            let value = text(command, field);
            if !value.is_empty() && value.len() <= 400 && public_text(value) {
                fields.insert(field.into(), json!(value));
            }
        }
        for field in ["view_count", "like_count", "dislike_count"] {
            if let Some(value) = command[field].as_u64() {
                fields.insert(field.into(), json!(value));
            }
        }
        let thumbnail = text(command, "thumbnail");
        if thumbnail.len() <= 512
            && url::Url::parse(thumbnail).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url
                        .host_str()
                        .is_some_and(|host| host == "i.ytimg.com" || host == "img.youtube.com")
            })
        {
            fields.insert("thumbnail".into(), json!(thumbnail));
        }
        let stale = |clip: &Value| {
            clip["id"] == id
                && !live(clip)
                && clip["provider"] != "immich"
                && fields.iter().any(|(field, value)| clip[field] != *value)
        };
        let current = self.library.index();
        effects.plan = self.armed
            && current.is_some_and(|i| {
                stale(&self.library.queue[i])
                    || self
                        .prepared_next(i)
                        .is_some_and(|(j, _)| stale(&self.library.queue[j]))
            });
        for clip in self.library.matching_items_mut(stale) {
            clip.as_object_mut().unwrap().extend(fields.clone());
            effects.dirty = true;
        }
        if !self.youtube_live
            && self.duration == 0.
            && let Some(i) = current.filter(|&i| self.library.queue[i]["id"] == id)
        {
            self.duration = number(&self.library.queue[i], "duration");
        }
        Ok(())
    }
}

fn find(items: &[Value], key: &str) -> Result<usize> {
    find_item(items, key).context("Entry missing")
}

fn required<'a>(command: &'a Value, field: &str) -> Result<&'a str> {
    optional(command, field)?.with_context(|| format!("Missing {field}"))
}

fn optional<'a>(command: &'a Value, field: &str) -> Result<Option<&'a str>> {
    match &command[field] {
        Value::Null => Ok(None),
        Value::String(value) if !value.is_empty() => Ok(Some(value)),
        _ => bail!("Invalid {field}"),
    }
}

fn flag(command: &Value, field: &str) -> Result<bool> {
    command
        .get(field)
        .map(|v| v.as_bool().with_context(|| format!("Invalid {field}")))
        .transpose()
        .map(Option::unwrap_or_default)
}

fn nonnegative(command: &Value, field: &str) -> Result<f64> {
    seconds(&command[field]).with_context(|| format!("Invalid {field}"))
}

fn seconds(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.)
}

fn positive_dimension(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&v| v > 0)
}

fn positive_rate(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v > 0.)
}

fn playback_duration(clip: &Value) -> f64 {
    if clip["youtube_live"] == true {
        0.
    } else {
        number(clip, "duration")
    }
}

fn public_item(clip: &Value) -> Value {
    let mut item = Map::new();
    for field in [
        "key",
        "id",
        "title",
        "channel",
        "thumbnail",
        "start",
        "end",
        "status",
        "provider",
        "album",
        "plays",
        "local",
        "still_seconds",
        "upload_date",
        "view_count",
        "like_count",
        "dislike_count",
        "presentation_music",
    ] {
        if let Some(value) = clip.get(field) {
            item.insert(field.into(), value.clone());
        }
    }
    let is_live = clip["youtube_live"] == true;
    if commands::youtube_item(clip) {
        item.insert("youtube_live".into(), json!(is_live));
    }
    if is_live {
        item.insert("duration".into(), json!(0.));
    } else if let Some(duration) = clip.get("duration") {
        item.insert("duration".into(), duration.clone());
    }
    item.insert("resume".into(), json!(resume(clip)));
    Value::Object(item)
}

fn new_clip(id: &str, title: &str, duration: f64, start: f64) -> Value {
    let thumbnail = if video_id(id) {
        youtube_thumbnail(id)
    } else {
        String::new()
    };
    json!({"key":key(),"id":id,"title":title,"duration":duration,"start":start,
           "thumbnail":thumbnail,"channel":"","status":"queued","local":fixture_id(id)})
}

fn fixture_id(id: &str) -> bool {
    id.strip_prefix("local:").is_some_and(|name| {
        !matches!(name, "" | "." | "..")
            && name.len() <= 255
            && !name.contains(['/', '\\', ':'])
            && !name.chars().any(char::is_control)
    })
}

fn title(raw: &str, fallback: &str, limit: usize) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .take(limit)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if cleaned.trim().is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

fn public_text(value: &str) -> bool {
    !value.contains(['\\', '@', '?', '='])
        && !value.contains("://")
        && !value
            .split(|c: char| c.is_whitespace() || c.is_ascii_punctuation() && c != '/')
            .any(|token| token.len() > 1 && token.starts_with('/'))
        && !value.chars().any(char::is_control)
}

fn update_text(target: &mut String, value: &str, limit: usize) {
    target.clear();
    if public_text(value) {
        target.extend(value.chars().take(limit));
    }
}

fn read_saved<T: DeserializeOwned>(dir: &Path, file: &str) -> Result<Option<T>> {
    match File::open(dir.join(file)) {
        Ok(input) => serde_json::from_reader(BufReader::new(input))
            .with_context(|| format!("Read {file}"))
            .map(Some),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("Open {file}")),
    }
}

fn write_saved(dir: &Path, file: &str, value: &impl Serialize) -> Result<()> {
    let temp = dir.join(format!("{file}.tmp"));
    let mut output = BufWriter::new(File::create(&temp)?);
    serde_json::to_writer(&mut output, value)?;
    output.flush()?;
    output.get_ref().sync_all()?;
    fs::rename(&temp, dir.join(file))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "https://youtu.be/ABCDEFGHIJK?t=12";
    const SECOND: &str = "https://www.youtube.com/watch?v=LMNOPQRSTUV";
    const THIRD: &str = "https://www.youtube.com/shorts/0123456789A";

    struct TestDir(PathBuf);

    impl TestDir {
        fn open() -> (Self, Queue) {
            let dir = Self(std::env::temp_dir().join(format!("lineup-tv-queue-{}", key())));
            let queue = Queue::open(&dir.0).unwrap();
            (dir, queue)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn apply(queue: &mut Queue, command: Value) -> Value {
        queue.apply(command).unwrap()
    }

    fn add(queue: &mut Queue, url: &str, play: bool) -> Value {
        apply(queue, json!({"op":"add","url":url,"play":play}))
    }

    #[test]
    fn mixed_link_import_receipt_identifies_the_actual_destination_without_autoplay() {
        let (_dir, mut queue) = TestDir::open();
        let link =
            "https://www.youtube.com/watch?v=N1-Jmq7BLFE&list=PLXLKdWNhIakQHq8rPMCRnpNoR3nvlP0sz";
        let playing = add(&mut queue, link, true);
        let start = apply(&mut queue, json!({"op":"import","url":link}));
        assert_eq!(start["import"]["id"], "PLXLKdWNhIakQHq8rPMCRnpNoR3nvlP0sz");
        let mut result = json!({"op":"imported","owner":"Creator","title":"HDR",
                                "items":[{"id":"N1-Jmq7BLFE"},{"id":"mHUOCxVT5ro"}]});
        let created = apply(&mut queue, result.clone());
        assert_eq!(created["plan"]["current"], playing["plan"]["current"]);
        assert!(created.get("playbackActivity").is_none());
        let id = &created["receipt"]["playlist"];
        assert_eq!(queue.state()["playlists"][1]["key"], *id);
        assert_eq!(created["receipt"]["name"], "Creator - HDR");
        let duplicate = apply(&mut queue, result.clone());
        assert_ne!(duplicate["receipt"]["playlist"], *id);
        assert_ne!(duplicate["receipt"]["name"], created["receipt"]["name"]);
        result["playlist"] = id.clone();
        let appended = apply(&mut queue, result);
        assert_eq!(appended["receipt"], created["receipt"]);
        assert_eq!(appended["receipt"]["count"], 2);
        assert_eq!(
            queue.state()["playlists"][1]["items"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn insert_next_uses_saved_cursor_and_only_explicit_play_requests_wake() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true);
        assert_eq!(first["playbackActivity"], true);
        assert!(
            add(&mut queue, SECOND, false)
                .get("playbackActivity")
                .is_none()
        );
        let queue_id = queue.status()["active_playlist"].clone();
        let other = apply(&mut queue, json!({"op":"create","name":"Other"}));
        let other_id = &other["receipt"]["playlist"];
        apply(
            &mut queue,
            json!({"op":"add","playlist":other_id,"url":FIRST,"play":true}),
        );
        let inserted = apply(
            &mut queue,
            json!({"op":"add","playlist":queue_id,"url":THIRD,"next":true}),
        );
        assert!(inserted.get("playbackActivity").is_none());
        assert_eq!(queue.status()["active_playlist"], *other_id);
        assert_eq!(
            queue.state()["playlists"][0]["items"][1]["id"],
            "0123456789A"
        );
        let now = apply(
            &mut queue,
            json!({"op":"add","playlist":queue_id,"url":SECOND,"next":true,"play":true}),
        );
        assert_eq!(now["plan"]["current"]["id"], "LMNOPQRSTUV");
        assert_eq!(now["plan"]["next"]["id"], "0123456789A");
        assert!(
            apply(&mut queue, json!({"op":"toggle"}))
                .get("playbackActivity")
                .is_none()
        );
        assert_eq!(
            apply(&mut queue, json!({"op":"resume"}))["playbackActivity"],
            true
        );
        let end = apply(
            &mut queue,
            json!({"op":"ended","key":now["plan"]["current"]["key"]}),
        );
        assert!(end.get("playbackActivity").is_none());
    }

    #[test]
    fn checkpoints_restore_cursor_repeat_and_confirmed_position_without_playing() {
        let (dir, mut queue) = TestDir::open();
        let start = add(&mut queue, FIRST, true);
        let key = start["plan"]["current"]["key"].clone();
        assert_eq!(start["plan"]["current"]["resume"], 12.);
        assert_eq!(
            apply(&mut queue, json!({"op":"repeat","repeat":"one"}))["save"],
            true
        );
        queue.checkpoint().unwrap();

        // Position-only checkpoint leaves the bookmarked selection intact.
        apply(
            &mut queue,
            json!({"op":"tick","key":key,"position":40.25,"duration":87,"playing":true}),
        );
        queue.checkpoint().unwrap();
        drop(queue);

        let mut queue = Queue::open(&dir.0).unwrap();
        let init = apply(&mut queue, json!({"op":"init"}));
        assert!(init["plan"]["current"].is_null());
        assert_eq!(init["plan"]["play"], false);
        assert_eq!(init["plan"]["repeat"], "one");
        assert_eq!(init["plan"]["warm_youtube"], true);
        assert_eq!(queue.status()["current"], key);
        assert_eq!(queue.status()["position"], 40.25);
        let resumed = apply(&mut queue, json!({"op":"play","key":key}));
        assert_eq!(resumed["plan"]["current"]["resume"], 40.25);
        assert_eq!(resumed["plan"]["play"], true);
    }

    #[test]
    fn unarmed_warmup_follows_resume_in_a_mixed_queue_without_starting_playback() {
        let (_dir, mut queue) = TestDir::open();
        assert!(queue.plan(false).get("warm_youtube").is_none());
        apply(
            &mut queue,
            json!({"op":"fixture","id":"local:sample.webm","title":"Local"}),
        );
        add(&mut queue, FIRST, false);
        assert_eq!(queue.plan(false)["warm_youtube"], false);
        let remote = queue.library.queue[1]["key"].clone();
        apply(&mut queue, json!({"op":"play","key":remote}));
        assert!(queue.plan(false).get("warm_youtube").is_none());
        apply(&mut queue, json!({"op":"stop"}));
        let idle = queue.plan(false);
        assert_eq!(idle["warm_youtube"], true);
        assert!(idle["current"].is_null() && idle["play"] == false);
        assert_eq!(
            apply(&mut queue, json!({"op":"resume"}))["plan"]["current"]["key"],
            remote
        );
    }

    #[test]
    fn screen_power_is_independent_of_the_playback_cursor() {
        let (_dir, mut queue) = TestDir::open();
        apply(&mut queue, json!({"op":"tick","screen_off":false}));
        assert_eq!(queue.status()["tv"]["power"], "on");
        let key = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        apply(&mut queue, json!({"op":"tick","key":key,"playing":true}));
        apply(&mut queue, json!({"op":"pause"}));
        assert_eq!(queue.status()["tv"]["power"], "on");
        apply(&mut queue, json!({"op":"tick","screen_off":true}));
        apply(&mut queue, json!({"op":"stop"}));
        assert_eq!(queue.status()["tv"]["power"], "standby");
        apply(&mut queue, json!({"op":"tick","screen_off":false}));
        assert_eq!(queue.status()["tv"]["power"], "on");
        assert_eq!(queue.status()["playback_active"], false);
    }

    #[test]
    fn playback_quality_notices_are_keyed_and_clear_with_the_source() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        for code in ["timeout", "unavailable", "limited", "rejected"] {
            apply(
                &mut queue,
                json!({"op":"tick","key":first,"playing":true,"quality":"1080p60","quality_notice":code}),
            );
            let player = &queue.status()["player"];
            assert_eq!(player["quality"], "1080p60");
            assert_eq!(player["quality_notice"], code);
        }
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"quality_notice":"internal-detail","qualityDowngrade":"full-timeout"}),
        );
        assert!(queue.status()["player"].get("quality_notice").is_none());
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"quality_notice":"rejected"}),
        );
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"quality":"2160p60"}),
        );
        assert!(queue.status()["player"].get("quality_notice").is_none());

        apply(
            &mut queue,
            json!({"op":"tick","key":first,"quality_notice":"limited"}),
        );
        let second = add(&mut queue, SECOND, true)["plan"]["current"]["key"].clone();
        assert_ne!(first, second);
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"quality_notice":"limited"}),
        );
        assert!(queue.status()["player"].get("quality_notice").is_none());
        apply(
            &mut queue,
            json!({"op":"tick","key":second,"quality_notice":"limited"}),
        );
        apply(
            &mut queue,
            json!({"op":"settings","patch":{"max_height":1080}}),
        );
        assert!(queue.status()["player"].get("quality_notice").is_none());
    }

    #[test]
    fn playback_quality_notices_exclude_audio_and_live() {
        let (_dir, mut queue) = TestDir::open();
        let key = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        apply(&mut queue, json!({"op":"mode","mode":"audio"}));
        apply(
            &mut queue,
            json!({"op":"tick","key":key,"quality_notice":"timeout"}),
        );
        assert!(queue.status()["player"].get("quality_notice").is_none());

        apply(&mut queue, json!({"op":"mode","mode":"video"}));
        apply(
            &mut queue,
            json!({"op":"tick","key":key,"quality_notice":"timeout","youtube_live":true}),
        );
        assert_eq!(queue.status()["queue"][0]["youtube_live"], true);
        assert!(queue.status()["player"].get("quality_notice").is_none());
    }

    #[test]
    fn standby_telemetry_reports_pause_without_changing_play_intent() {
        let (_dir, mut queue) = TestDir::open();
        let key = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":key,"position":40.25,"standby":true}),
        );
        assert_eq!(queue.status()["player"]["status"], "paused");
        let plan = apply(&mut queue, json!({"op":"prefer_sdr","enabled":true}));
        assert_eq!(plan["plan"]["current"]["resume"], 40.25);
        assert_eq!(plan["plan"]["play"], true);

        apply(
            &mut queue,
            json!({"op":"tick","key":key,"position":40.25,"playing":true}),
        );
        assert_eq!(queue.status()["player"]["status"], "playing");

        apply(
            &mut queue,
            json!({"op":"tick","key":key,"position":41.25,"standby":true}),
        );
        apply(&mut queue, json!({"op":"pause"}));
        let plan = apply(&mut queue, json!({"op":"prefer_sdr","enabled":false}));
        assert_eq!(plan["plan"]["current"]["resume"], 41.25);
        assert_eq!(plan["plan"]["play"], false);
    }

    #[test]
    fn range_preference_preserves_pause_and_position_and_survives_restart() {
        let (dir, mut queue) = TestDir::open();
        assert_eq!(queue.status()["prefer_sdr"], false);
        let start = add(&mut queue, FIRST, true);
        let key = start["plan"]["current"]["key"].clone();
        add(&mut queue, SECOND, false);
        apply(
            &mut queue,
            json!({"op":"tick","key":key,"position":40.25,"duration":87,"playing":true,"hdr":true}),
        );
        apply(&mut queue, json!({"op":"pause"}));

        let sdr = apply(&mut queue, json!({"op":"prefer_sdr","enabled":true}));
        assert_eq!(sdr["plan"]["prefer_sdr"], true);
        assert_eq!(sdr["save"], true);
        assert_eq!(sdr["plan"]["current"]["key"], key);
        assert_eq!(sdr["plan"]["current"]["resume"], 40.25);
        assert_eq!(sdr["plan"]["next"]["id"], "LMNOPQRSTUV");
        assert_eq!(sdr["plan"]["play"], false);
        assert_eq!(sdr["plan"]["restart"], false);
        assert_eq!(queue.status()["hdr"], true);
        assert!(sdr.get("playbackActivity").is_none());
        queue.checkpoint().unwrap();
        drop(queue);

        let mut queue = Queue::open(&dir.0).unwrap();
        assert_eq!(queue.status()["prefer_sdr"], true);
        let init = apply(&mut queue, json!({"op":"init"}));
        assert_eq!(init["plan"]["prefer_sdr"], true);
        assert!(init["plan"]["current"].is_null());
        assert_eq!(init["plan"]["play"], false);

        let unchanged = apply(&mut queue, json!({"op":"prefer_sdr","enabled":true}));
        assert!(unchanged.get("plan").is_none());
        assert!(queue.apply(json!({"op":"prefer_sdr"})).is_err());
        assert!(
            queue
                .apply(json!({"op":"prefer_sdr","enabled":"false"}))
                .is_err()
        );
        let auto = apply(&mut queue, json!({"op":"prefer_sdr","enabled":false}));
        assert_eq!(queue.status()["prefer_sdr"], false);
        assert!(auto["plan"]["current"].is_null());
        let resumed = apply(&mut queue, json!({"op":"play","key":key}));
        assert_eq!(resumed["plan"]["current"]["resume"], 40.25);
        assert_eq!(resumed["plan"]["prefer_sdr"], false);
    }

    #[test]
    fn fps_preference_persists_and_follows_video_plans_and_preloads() {
        let (dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true);
        let key = &first["plan"]["current"]["key"];
        assert_eq!(first["plan"]["current"]["prefer_fps"], false);
        let second = add(&mut queue, SECOND, false);
        let next = second["plan"]["next"]["key"].as_str().unwrap();
        apply(
            &mut queue,
            json!({"op":"tick","key":key,"position":40.25,"duration":87,"playing":true}),
        );
        apply(&mut queue, json!({"op":"pause"}));

        let changed = apply(
            &mut queue,
            json!({"op":"settings","patch":{"prefer_fps":true,"prefer_sdr":true,"max_height":1080}}),
        );
        let plan = &changed["plan"];
        assert_eq!(plan["current"]["key"], *key);
        assert_eq!(plan["current"]["resume"], 40.25);
        assert_eq!(plan["current"]["prefer_fps"], true);
        assert_eq!(plan["next"]["prefer_fps"], true);
        assert_eq!(plan["current"]["max_height"], 1080);
        assert_eq!(plan["prefer_sdr"], true);
        assert_eq!(plan["play"], false);
        assert_eq!(plan["restart"], false);
        assert_eq!(queue.preload_item(next, "").unwrap()["prefer_fps"], true);

        let audio = apply(&mut queue, json!({"op":"mode","mode":"audio"}));
        assert_eq!(audio["plan"]["settings"]["prefer_fps"], true);
        assert_eq!(audio["plan"]["current"]["prefer_fps"], false);
        assert_eq!(audio["plan"]["next"]["prefer_fps"], false);
        assert_eq!(queue.preload_item(next, "").unwrap()["prefer_fps"], false);

        queue.checkpoint().unwrap();
        drop(queue);
        let mut queue = Queue::open(&dir.0).unwrap();
        apply(&mut queue, json!({"op":"mode","mode":"video"}));
        let resumed = apply(&mut queue, json!({"op":"play","key":key}));
        assert_eq!(resumed["plan"]["current"]["resume"], 40.25);
        assert_eq!(resumed["plan"]["current"]["prefer_fps"], true);
    }

    #[test]
    fn fps_preference_does_not_change_direct_video_source_policy() {
        let (_dir, mut queue) = TestDir::open();
        apply(
            &mut queue,
            json!({"op":"settings","patch":{"prefer_fps":true}}),
        );
        for mut item in [
            json!({"id":"local:sample.webm","local":true}),
            json!({"provider":"immich","id":"ABCDEFGHIJK"}),
            json!({"provider":"live","id":"LMNOPQRSTUV"}),
        ] {
            queue.apply_source_preferences(&mut item);
            assert_eq!(item["prefer_fps"], false);
        }
    }

    #[test]
    fn active_edits_keep_player_current_and_stale_callbacks_cannot_advance_it() {
        let (_dir, mut queue) = TestDir::open();
        add(&mut queue, FIRST, true);
        add(&mut queue, SECOND, false);
        add(&mut queue, THIRD, false);
        let before = queue.state();
        let playlist = &before["active_playlist"];
        let items = &before["playlists"][0]["items"];
        let (a, b, c) = (&items[0]["key"], &items[1]["key"], &items[2]["key"]);

        assert!(
            queue
                .apply(json!({"op":"move","playlist":playlist,"key":c,"before":"gone"}))
                .is_err()
        );
        assert_eq!(queue.state(), before);
        let moved = apply(
            &mut queue,
            json!({"op":"move","playlist":playlist,"key":c,"before":b}),
        );
        assert_eq!(moved["plan"]["current"]["key"], *a);
        assert_eq!(moved["plan"]["next"]["key"], *c);
        assert_eq!(moved["plan"]["restart"], false);

        let stale = apply(&mut queue, json!({"op":"transition","key":b}));
        assert_eq!(stale["plan"]["current"]["key"], *a);
        assert_eq!(stale["plan"]["restart"], false);
        let advanced = apply(&mut queue, json!({"op":"transition","key":c}));
        assert_eq!(advanced["plan"]["current"]["key"], *c);
        assert_eq!(advanced["plan"]["next"]["key"], *b);
        assert_eq!(advanced["plan"]["restart"], false);
        apply(
            &mut queue,
            json!({"op":"tick","key":a,"position":75,"playing":true}),
        );
        apply(&mut queue, json!({"op":"ended","key":a}));
        assert_eq!(queue.status()["current"], *c);
        assert_eq!(queue.status()["position"], 0.);
    }

    #[test]
    fn selecting_empty_and_deleting_active_never_starts_an_unrelated_playlist() {
        let (_dir, mut queue) = TestDir::open();
        add(&mut queue, FIRST, true);
        let before = queue.state();
        let main = &before["active_playlist"];
        let first = &before["current"];
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":29,"playing":true,
                "video_width":3840,"video_height":2160,"video_fps":59.94,
                "osd_width":1920,"osd_height":1080,"osd_refresh_hz":50.}),
        );
        let status = queue.status();
        assert_eq!(status["video_width"], 3840);
        assert_eq!(status["video_height"], 2160);
        assert_eq!(status["video_fps"], 59.94);
        assert_eq!(status["osd_width"], 1920);
        assert_eq!(status["osd_height"], 1080);
        assert_eq!(status["osd_refresh_hz"], 50.);
        apply(&mut queue, json!({"op":"create","name":"Empty"}));
        let state = queue.state();
        let empty = &state["playlists"][1]["key"];

        let switched = apply(&mut queue, json!({"op":"play","playlist":empty}));
        let status = queue.status();
        assert_eq!(status["active_playlist"], *empty);
        assert!(switched["plan"]["current"].is_null());
        for field in ["video_width", "video_height", "video_fps"] {
            assert!(status.get(field).is_none());
        }
        assert_eq!(status["osd_refresh_hz"], 50.);
        apply(
            &mut queue,
            json!({"op":"tick","osd_width":1920,"osd_height":1080,"osd_refresh_hz":59.94}),
        );
        assert_eq!(queue.status()["osd_refresh_hz"], 59.94);
        let deleted = apply(&mut queue, json!({"op":"delete","playlist":empty}));
        assert_eq!(queue.status()["active_playlist"], *main);
        assert_eq!(queue.status()["current"], *first);
        assert!(deleted["plan"]["current"].is_null());
        let back = apply(&mut queue, json!({"op":"resume"}));
        assert_eq!(back["plan"]["current"]["resume"], 29.);
    }

    #[test]
    fn finishing_clears_bookmark_and_stop_ignores_late_ticks() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":30,"playing":true,
                "video_width":3840,"video_height":2160,"video_fps":59.94}),
        );
        apply(&mut queue, json!({"op":"stop"}));
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":0,
                "video_width":3840,"video_height":2160,"video_fps":59.94}),
        );
        let stopped = queue.status();
        assert_eq!(stopped["position"], 30.);
        for field in ["video_width", "video_height", "video_fps"] {
            assert!(stopped.get(field).is_none());
        }
        assert_eq!(
            apply(&mut queue, json!({"op":"resume"}))["plan"]["current"]["resume"],
            30.
        );

        apply(&mut queue, json!({"op":"pause"}));
        let moved = apply(&mut queue, json!({"op":"transition","key":second}));
        assert_eq!(moved["plan"]["play"], false);
        assert_eq!(moved["plan"]["restart"], false);
        assert_eq!(queue.state()["playlists"][0]["items"][0]["resume"], 12.);
        apply(
            &mut queue,
            json!({"op":"tick","key":second,"position":65,"rendered":1800,
            "skipped":7,"stalls":1,"transitions":1,"nativeUnderruns":2,"underruns":0}),
        );
        let finished = apply(&mut queue, json!({"op":"ended","key":second}));
        assert!(finished["plan"]["current"].is_null());
        let state = queue.state();
        assert!(state["current"].is_null());
        assert_eq!(state["rendered"], 1800);
        assert_eq!(state["skipped"], 7);
        assert_eq!(state["nativeUnderruns"], 2);
        assert_eq!(state["underruns"], 0);
        assert_eq!(state["stalls"], 1);
        assert_eq!(state["transitions"], 1);
    }

    #[test]
    fn repeat_off_plays_distinct_copies_once_and_allows_explicit_replay() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let added = add(&mut queue, "https://youtu.be/ABCDEFGHIJK?t=24", false);
        let second = added["plan"]["next"]["key"].clone();
        assert_ne!(first, second);
        assert_eq!(added["plan"]["current"]["id"], added["plan"]["next"]["id"]);

        let selected = apply(&mut queue, json!({"op":"playlist_play","key":first}));
        assert_eq!(selected["plan"]["repeat"], "off");
        assert_eq!(selected["plan"]["next"]["key"], second);
        assert_eq!(queue.state()["queue"].as_array().unwrap().len(), 2);

        let advanced = apply(&mut queue, json!({"op":"transition","key":second}));
        assert_eq!(advanced["plan"]["current"]["key"], second);
        assert_eq!(advanced["plan"]["current"]["resume"], 24.);
        assert!(advanced["plan"]["next"].is_null());

        apply(
            &mut queue,
            json!({"op":"tick","key":second,"position":65,"playing":true}),
        );
        let stopped = apply(&mut queue, json!({"op":"ended","key":second}));
        assert!(stopped["plan"]["current"].is_null());
        assert!(stopped["plan"]["next"].is_null());
        assert_eq!(stopped["plan"]["play"], false);
        for event in ["ended", "transition"] {
            let late = apply(&mut queue, json!({"op":event,"key":second}));
            assert!(late.get("plan").is_none());
        }

        let replay = apply(
            &mut queue,
            json!({"op":"playlist_play","key":second,"restart":true}),
        );
        assert_eq!(replay["plan"]["current"]["key"], second);
        assert_eq!(replay["plan"]["current"]["resume"], 24.);
        assert_eq!(replay["plan"]["play"], true);
        assert!(replay["plan"]["next"].is_null());
        assert_eq!(queue.state()["queue"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn removing_a_paused_current_clip_promotes_its_neighbor_without_playing() {
        let (_dir, mut queue) = TestDir::open();
        add(&mut queue, FIRST, true);
        let queued = add(&mut queue, SECOND, false);
        let first = &queued["plan"]["current"]["key"];
        let second = &queued["plan"]["next"]["key"];
        let playlist = queue.status()["active_playlist"].clone();
        apply(&mut queue, json!({"op":"pause"}));
        let removed = apply(
            &mut queue,
            json!({"op":"remove","playlist":playlist,"key":first}),
        );
        assert_eq!(removed["plan"]["current"]["key"], *second);
        assert_eq!(removed["plan"]["play"], false);
        assert_eq!(removed["plan"]["restart"], false);
        assert_eq!(queue.state()["playlists"][0]["items"][0]["key"], *second);
    }

    #[test]
    fn remembered_subtitle_restores_after_restart_using_the_available_id() {
        let (dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let before = json!({"op":"tick","key":first,"video":"video/hevc","position":27,
            "subtitles":[{"id":"sub_manual_en-gb"},{"id":"sub_manual_fr"}],"subtitle_id":"sub_manual_fr"});
        apply(&mut queue, before.clone());
        let chosen = apply(
            &mut queue,
            json!({"op":"subtitle","key":first,"id":"sub_manual_en-gb"}),
        );
        assert_eq!(
            chosen["transport"],
            json!({"op":"subtitles","key":first,"id":"sub_manual_en-gb"})
        );
        apply(&mut queue, before);
        assert_eq!(queue.status()["tracks"]["subtitle_id"], "sub_manual_fr");
        assert_eq!(
            queue.status()["tracks"]["subtitle_selected"],
            "sub_manual_en-gb"
        );
        queue.checkpoint().unwrap();

        let mut queue = Queue::open(&dir.0).unwrap();
        let play = apply(&mut queue, json!({"op":"resume"}));
        assert_eq!(play["plan"]["current"]["resume"], 27.0);
        let ready = json!({"op":"tick","key":first,"video":"video/hevc","position":28,
            "subtitles":[{"id":"sub_manual_fr"},{"id":"sub_auto_en"}],"subtitle_id":""});
        let restored = apply(&mut queue, ready.clone());
        assert_eq!(
            restored["transport"],
            json!({"op":"subtitles","key":first,"id":"sub_auto_en","automatic":true})
        );
        assert!(restored["plan"].is_null());
        assert_eq!(queue.status()["position"], 28.0);
        assert_eq!(queue.status()["tracks"]["subtitle_id"], "");
        assert_eq!(
            queue.settings()["subtitle_preferences"],
            json!(["sub_manual_en-gb"])
        );
        assert!(apply(&mut queue, ready.clone())["transport"].is_null());
        let mut confirmed = ready;
        confirmed["subtitle_id"] = json!("sub_auto_en");
        assert!(apply(&mut queue, confirmed)["transport"].is_null());
        assert_eq!(queue.status()["tracks"]["subtitle_id"], "sub_auto_en");
    }

    #[test]
    fn subtitle_restore_on_transition_waits_for_one_lazy_catalog() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        add(&mut queue, THIRD, false);
        let third = queue.status()["queue"][2]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"settings","patch":{"subtitles_enabled":true,"subtitle_preferences":["sub_manual_en"]}}),
        );
        let prior = json!({"op":"tick","key":first,"video":"video/hevc",
            "subtitles":[{"id":"sub_manual_en"}],"subtitle_id":""});
        assert_eq!(
            apply(&mut queue, prior.clone())["transport"]["id"],
            "sub_manual_en"
        );
        apply(&mut queue, json!({"op":"transition","key":second}));
        assert!(apply(&mut queue, prior)["transport"].is_null());
        let stale_catalog = json!({"op":"track_catalog","key":first,"loading":false,
            "subtitles":[{"id":"sub_manual_en"}],"subtitle_id":"sub_manual_en"});
        assert!(apply(&mut queue, stale_catalog)["transport"].is_null());
        let loading =
            json!({"op":"tick","key":second,"loading":true,"subtitles":[],"subtitle_id":""});
        assert!(apply(&mut queue, loading)["transport"].is_null());

        let ready = json!({"op":"tick","key":second,"video":"video/hevc","position":9,
            "subtitles":[{"id":"sub_manual_fr"}],"subtitle_id":""});
        let discovery = apply(&mut queue, ready.clone());
        assert_eq!(
            discovery["transport"],
            json!({"op":"tracks","key":second,"automatic":true})
        );
        assert!(discovery["plan"].is_null());
        assert!(apply(&mut queue, ready)["transport"].is_null());
        let mut catalog = json!({"op":"track_catalog","key":second,"loading":true,
            "subtitles":[{"id":"sub_manual_en"}],"subtitle_id":""});
        assert!(apply(&mut queue, catalog.clone())["transport"].is_null());
        catalog["loading"] = json!(false);
        let restored = apply(&mut queue, catalog.clone());
        assert_eq!(
            restored["transport"],
            json!({"op":"subtitles","key":second,"id":"sub_manual_en","automatic":true})
        );
        assert!(restored["plan"].is_null());
        assert_eq!(queue.status()["position"], 9.0);
        assert!(apply(&mut queue, catalog)["transport"].is_null());

        apply(&mut queue, json!({"op":"transition","key":third}));
        let rows: Vec<_> = (0..160)
            .map(|i| json!({"id":format!("sub_translated_x-{i}")}))
            .collect();
        let full = json!({"op":"tick","key":third,"video":"video/hevc",
            "subtitles":rows,"subtitle_id":""});
        assert!(apply(&mut queue, full)["transport"].is_null());
    }

    #[test]
    fn explicit_subtitle_choice_or_off_wins_over_pending_restore() {
        for (id, enabled) in [("sub_manual_de", true), ("", false)] {
            let (_dir, mut queue) = TestDir::open();
            let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
            let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
            apply(
                &mut queue,
                json!({"op":"settings","patch":{"subtitles_enabled":true,"subtitle_preferences":["sub_manual_en"]}}),
            );
            let ready = json!({"op":"tick","key":first,"video":"video/hevc",
                "subtitles":[{"id":"sub_manual_de"}],"subtitle_id":""});
            assert_eq!(apply(&mut queue, ready)["transport"]["op"], "tracks");
            let explicit = apply(&mut queue, json!({"op":"subtitle","key":first,"id":id}));
            assert_eq!(
                explicit["transport"],
                json!({"op":"subtitles","key":first,"id":id})
            );
            let stale = json!({"op":"track_catalog","key":first,"loading":false,
                "subtitles":[{"id":"sub_manual_en"},{"id":"sub_manual_de"}],"subtitle_id":""});
            assert!(apply(&mut queue, stale)["transport"].is_null());
            assert_eq!(queue.status()["tracks"]["subtitle_id"], "");
            assert_eq!(queue.settings()["subtitles_enabled"], enabled);

            apply(&mut queue, json!({"op":"transition","key":second}));
            let next = json!({"op":"tick","key":second,"video":"video/hevc",
                "subtitles":[{"id":"sub_manual_en"},{"id":"sub_manual_de"}],"subtitle_id":""});
            let restored = apply(&mut queue, next);
            if enabled {
                assert_eq!(restored["transport"]["id"], id);
            } else {
                assert!(restored["transport"].is_null());
            }
        }
    }

    #[test]
    fn player_metadata_does_not_expose_media_urls_or_replay_a_failed_item() {
        let (_dir, mut queue) = TestDir::open();
        let current = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let meta = apply(
            &mut queue,
            json!({"op":"metadata","id":"ABCDEFGHIJK","title":"Ready","duration":80}),
        );
        assert_eq!(meta["plan"]["current"]["title"], "Ready");
        assert_eq!(meta["plan"]["restart"], false);

        let tick = apply(
            &mut queue,
            json!({"op":"tick","key":current,"position":32,"duration":80,
                "playing":true,"video":"video/hevc","subtitle":"en","cached":true,
                "video_width":1920,"video_height":1080,"video_fps":29.97,
                "subtitles":[{"language":"en","label":"English","url":"https://video.test/caption?token=private"}]
            }),
        );
        assert!(tick["plan"].is_null());
        let status = queue.status();
        assert_eq!(status["video"], "video/hevc");
        assert_eq!(status["cached"], true);
        assert_eq!(status["subtitle"], "en");
        assert_eq!(
            status["subtitles"],
            json!([{"language":"en","label":"English"}])
        );
        apply(
            &mut queue,
            json!({"op":"tick","key":current,"video_width":1280,"video_height":720,"video_fps":0.}),
        );
        let status = queue.status();
        assert_eq!(status["video_width"], 1280);
        assert_eq!(status["video_height"], 720);
        assert!(status.get("video_fps").is_none());
        apply(&mut queue, json!({"op":"mode","mode":"audio"}));
        let status = queue.status();
        for field in ["video_width", "video_height", "video_fps"] {
            assert!(status.get(field).is_none());
        }
        apply(
            &mut queue,
            json!({"op":"tick","key":current,"video_width":1280,"video_height":720,"video_fps":59.94}),
        );
        let status = queue.status();
        for field in ["video_width", "video_height", "video_fps"] {
            assert!(status.get(field).is_none());
        }

        let failure = apply(
            &mut queue,
            json!({"op":"failure","key":current,
            "error":"Error fetching https://video.test/streams?token=private"}),
        );
        assert!(failure["plan"].is_null());
        let status = queue.status();
        assert_eq!(status["error"], "Playback request failed");
        assert_eq!(status["playing"], false);
        assert_eq!(status["current"], current);
        let retry = apply(&mut queue, json!({"op":"play"}));
        assert_eq!(retry["plan"]["current"]["resume"], 32.);
    }

    #[test]
    fn youtube_live_replaces_stale_playhead_without_leaking_media_or_preparing_a_successor() {
        let (dir, mut queue) = TestDir::open();
        let current = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let next = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"metadata","id":"ABCDEFGHIJK","title":"Broadcast","duration":80}),
        );
        let seek = apply(&mut queue, json!({"op":"seek","key":current,"position":40}));
        let stale = apply(
            &mut queue,
            json!({"op":"tick","key":next,"youtube_live":true,"duration":600}),
        );
        assert!(stale["dirty"].is_null());
        assert_eq!(queue.status()["position"], 40.);
        queue
            .extras_mut()
            .insert("cache_coverage".into(), json!({"ABCDEFGHIJK":"full"}));
        let changed = apply(
            &mut queue,
            json!({"op":"tick","key":current,"youtube_live":true,"position":210,"duration":600,
                "cached":true,"undo_skip":true,"segments":[{"start":10,"end":20,"category":"sponsor"}],
                "video":"https://manifest.googlevideo.com/api/manifest/hls_playlist/test?sig=private"}),
        );
        assert_eq!(changed["dirty"], true);
        assert!(changed["plan"]["next"].is_null());
        assert_eq!(changed["plan"]["current"]["youtube_live"], true);
        assert_eq!(changed["plan"]["current"]["resume"], 0.);
        assert!(!changed.to_string().contains("sig=private"));
        let status = queue.state();
        assert_eq!(status["queue"][0]["id"], "ABCDEFGHIJK");
        assert!(status["queue"][0]["provider"].is_null());
        assert_eq!(status["queue"][0]["youtube_live"], true);
        assert_eq!(status["playlists"][0]["items"][0]["youtube_live"], true);
        assert_eq!(status["position"], 0.);
        assert_eq!(status["duration"], 0.);
        assert_eq!(status["queue"][0]["resume"], 0.);
        assert_eq!(status["queue"][0]["duration"], 0.);
        assert!(status["player"]["cache_status"].is_null());
        assert_eq!(status["segments"], json!([]));
        assert_eq!(status["undo_skip"], false);
        assert!(!status.to_string().contains("sig=private"));
        assert!(
            queue
                .apply(json!({"op":"seek","key":current,"position":30}))
                .is_err()
        );
        let undone = apply(
            &mut queue,
            json!({"op":"undo","token":seek["receipt"]["undo_token"]}),
        );
        assert!(undone["transport"].is_null());
        assert_eq!(queue.status()["position"], 0.);
        assert!(
            queue
                .preload_item(current.as_str().unwrap(), "")
                .unwrap()
                .is_null()
        );

        apply(&mut queue, json!({"op":"transition","key":next}));
        assert_eq!(queue.status()["current"], current);
        queue.checkpoint().unwrap();
        drop(queue);

        let mut queue = Queue::open(&dir.0).unwrap();
        assert_eq!(queue.status()["position"], 0.);
        assert_eq!(queue.plan(false)["warm_youtube"], false);
        let resumed = apply(&mut queue, json!({"op":"resume"}));
        assert_eq!(resumed["plan"]["current"]["key"], current);
        assert_eq!(resumed["plan"]["current"]["resume"], 0.);
        let stepped = apply(
            &mut queue,
            json!({"op":"next","_step_checkpoint":{"key":current,"position":490}}),
        );
        assert_eq!(stepped["plan"]["current"]["key"], next);
        assert_eq!(queue.status()["queue"][0]["resume"], 0.);

        let back = apply(&mut queue, json!({"op":"previous"}));
        assert_eq!(back["plan"]["current"]["key"], current);
        assert!(back["plan"]["next"].is_null());
        let stale_end = apply(&mut queue, json!({"op":"ended","key":next}));
        assert!(stale_end["plan"].is_null());
        let natural_end = apply(&mut queue, json!({"op":"ended","key":current}));
        assert_eq!(natural_end["plan"]["current"]["key"], next);
    }

    #[test]
    fn archived_youtube_status_clears_live_and_restores_vod_navigation() {
        let (_dir, mut queue) = TestDir::open();
        let broadcast = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let vod = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        let duplicate = add(&mut queue, FIRST, false)["receipt"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":broadcast,"youtube_live":true}),
        );
        assert_eq!(queue.status()["queue"][2]["youtube_live"], true);
        let fallback = apply(
            &mut queue,
            json!({"op":"tick","key":broadcast,"loading":true}),
        );
        assert!(fallback["plan"].is_null());
        assert_eq!(queue.status()["queue"][0]["youtube_live"], true);

        let stepped = apply(&mut queue, json!({"op":"next"}));
        assert_eq!(stepped["plan"]["current"]["key"], vod);
        assert!(
            stepped["plan"]["next"].is_null(),
            "known live is not prepared"
        );
        let replay = apply(&mut queue, json!({"op":"play","key":broadcast}));
        assert_eq!(replay["plan"]["current"]["youtube_live"], true);
        let archived = apply(
            &mut queue,
            json!({"op":"tick","key":broadcast,"youtube_live":false,"position":25,"duration":89}),
        );
        assert_eq!(archived["dirty"], true);
        assert_eq!(archived["plan"]["next"]["key"], vod);
        let status = queue.state();
        assert_eq!(status["queue"][0]["youtube_live"], false);
        assert_eq!(status["queue"][0]["duration"], 89.);
        assert_eq!(status["queue"][2]["key"], duplicate);
        assert_eq!(status["queue"][2]["youtube_live"], false);
        assert_eq!(status["duration"], 89.);
        assert_eq!(status["position"], 25.);
        let seek = apply(
            &mut queue,
            json!({"op":"seek","key":broadcast,"position":45}),
        );
        assert_eq!(seek["transport"]["position"], 45.);
        let ended = apply(&mut queue, json!({"op":"ended","key":broadcast}));
        assert_eq!(ended["plan"]["current"]["key"], vod);
        assert_eq!(ended["plan"]["next"]["key"], duplicate);
    }

    #[test]
    fn manual_steps_save_both_clips_and_ignore_a_mismatched_player_checkpoint() {
        let (dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":30.0,"playing":true}),
        );
        let next = apply(
            &mut queue,
            json!({"op":"next","_step_checkpoint":{"key":first,"position":41.25}}),
        );
        assert_eq!(next["plan"]["current"]["key"], second);
        apply(
            &mut queue,
            json!({"op":"tick","key":second,"position":63.5,"playing":true}),
        );

        let previous = apply(
            &mut queue,
            json!({"op":"previous","_step_checkpoint":{"key":first,"position":99.0}}),
        );
        assert_eq!(previous["plan"]["current"]["key"], first);
        assert_eq!(previous["plan"]["current"]["resume"], 41.25);

        let next = apply(
            &mut queue,
            json!({"op":"next","_step_checkpoint":{"key":first,"position":48.0}}),
        );
        assert_eq!(next["plan"]["current"]["key"], second);
        assert_eq!(next["plan"]["current"]["resume"], 63.5);
        queue.checkpoint().unwrap();
        drop(queue);

        let mut queue = Queue::open(&dir.0).unwrap();
        assert_eq!(queue.status()["position"], 63.5);
        let back = apply(&mut queue, json!({"op":"previous"}));
        assert_eq!(back["plan"]["current"]["key"], first);
        assert_eq!(back["plan"]["current"]["resume"], 48.0);
    }

    #[test]
    fn previous_without_a_distinct_target_keeps_the_position_and_history() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":57.0,"playing":true}),
        );
        for repeat in ["off", "all"] {
            apply(&mut queue, json!({"op":"repeat","repeat":repeat}));
            let before = queue.status();
            for wrap in [false, true] {
                let previous = apply(&mut queue, json!({"op":"previous","_osd_wrap":wrap}));
                assert!(previous["transport"].is_null());
                assert!(previous["plan"].is_null());
                assert!(previous["receipt"].is_null());
                assert_eq!(queue.status(), before);
            }
            let next = apply(&mut queue, json!({"op":"next","_osd_wrap":true}));
            assert!(next["plan"].is_null());
            assert_eq!(queue.status(), before);
        }
    }

    #[test]
    fn manual_next_wrap_resumes_a_distinct_clip_without_changing_eof_repeat() {
        for (repeat, reshuffle, wrap) in [
            ("off", false, true),
            ("all", false, false),
            ("all", true, false),
        ] {
            let (_dir, mut queue) = TestDir::open();
            let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
            let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
            apply(
                &mut queue,
                json!({"op":"playlist_options","repeat":repeat,"reshuffle":reshuffle}),
            );
            apply(
                &mut queue,
                json!({"op":"tick","key":first,"position":31.0,"playing":true}),
            );
            apply(&mut queue, json!({"op":"next"}));
            apply(
                &mut queue,
                json!({"op":"tick","key":second,"position":49.0,"playing":true}),
            );
            let next = apply(&mut queue, json!({"op":"next","_osd_wrap":wrap}));
            assert_eq!(next["plan"]["current"]["key"], first);
            assert_eq!(next["plan"]["current"]["resume"], 31.0);

            let status = queue.status();
            let saved = status["queue"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["key"] == second)
                .unwrap();
            assert_eq!(saved["resume"], 49.0);

            if repeat == "all" && !reshuffle {
                let ended = apply(&mut queue, json!({"op":"ended","key":first}));
                assert_eq!(ended["plan"]["current"]["key"], second);
                assert_eq!(ended["plan"]["current"]["resume"], 0.0);
                assert_eq!(ended["plan"]["restart"], true);
            }
        }
    }

    #[test]
    fn undo_and_redo_of_navigation_use_current_bookmarks_but_explicit_seek_still_replays() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":38.0,"playing":true}),
        );
        let next = apply(&mut queue, json!({"op":"next"}));
        apply(
            &mut queue,
            json!({"op":"tick","key":second,"position":61.0,"playing":true}),
        );
        let undo = apply(
            &mut queue,
            json!({"op":"undo","token":next["receipt"]["undo_token"]}),
        );
        assert_eq!(undo["plan"]["current"]["key"], first);
        assert_eq!(undo["plan"]["current"]["resume"], 38.0);
        let token = queue.status()["history"]["token"].clone();
        let redo = apply(&mut queue, json!({"op":"redo","token":token}));
        assert_eq!(redo["plan"]["current"]["key"], second);
        assert_eq!(redo["plan"]["current"]["resume"], 61.0);

        let previous = apply(&mut queue, json!({"op":"previous"}));
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":47.0,"playing":true}),
        );
        apply(
            &mut queue,
            json!({"op":"undo","token":previous["receipt"]["undo_token"]}),
        );
        let token = queue.status()["history"]["token"].clone();
        let redo = apply(&mut queue, json!({"op":"redo","token":token}));
        assert_eq!(redo["plan"]["current"]["key"], first);
        assert_eq!(redo["plan"]["current"]["resume"], 47.0);

        let seek = apply(&mut queue, json!({"op":"seek","position":20.0}));
        assert_eq!(seek["transport"]["position"], 20.0);
        let undo = apply(
            &mut queue,
            json!({"op":"undo","token":seek["receipt"]["undo_token"]}),
        );
        assert_eq!(undo["transport"]["position"], 47.0);
        let restart = apply(&mut queue, json!({"op":"play","key":first,"restart":true}));
        assert_eq!(restart["plan"]["restart"], true);
        assert_eq!(restart["plan"]["current"]["resume"], 12.0);
    }

    #[test]
    fn repeat_one_fallback_uses_shared_start_bookmark_and_manual_next_can_exit() {
        let (_dir, mut queue) = TestDir::open();
        let first = add(&mut queue, FIRST, true)["plan"]["current"]["key"].clone();
        let second = add(&mut queue, SECOND, false)["plan"]["next"]["key"].clone();
        let repeat = apply(&mut queue, json!({"op":"repeat","repeat":"one"}));
        assert!(repeat["plan"]["next"].is_null());
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":87,"playing":true}),
        );
        let replay = apply(&mut queue, json!({"op":"ended","key":first}));
        assert_eq!(replay["plan"]["current"]["key"], first);
        assert_eq!(replay["plan"]["current"]["resume"], 12.);
        assert_eq!(replay["plan"]["restart"], true);
        let advance = apply(&mut queue, json!({"op":"next"}));
        assert_eq!(advance["plan"]["current"]["key"], second);
    }

    #[test]
    fn moving_the_current_clip_undoes_across_lists_without_losing_its_bookmark() {
        let (_dir, mut queue) = TestDir::open();
        let initial = add(&mut queue, FIRST, true);
        let first = &initial["plan"]["current"]["key"];
        let added = add(&mut queue, SECOND, false);
        let second = &added["plan"]["next"]["key"];
        let main = queue.status()["active_playlist"].clone();
        let destination = apply(&mut queue, json!({"op":"playlist_create","name":"Archive"}));
        let archive = &destination["receipt"]["key"];
        apply(
            &mut queue,
            json!({"op":"tick","key":first,"position":54,"playing":true}),
        );
        apply(&mut queue, json!({"op":"pause"}));
        let moved = apply(
            &mut queue,
            json!({"op":"copy","move":true,"playlist":main,
            "target":archive,"keys":[first],"_client":"browser"}),
        );
        assert_eq!(moved["plan"]["current"]["key"], *second);
        assert_eq!(queue.state()["playlists"][1]["items"][0]["resume"], 54.);
        let token = &moved["receipt"]["undo_token"];
        let undone = apply(&mut queue, json!({"op":"undo","token":token}));
        assert_eq!(undone["plan"]["current"]["key"], *first);
        assert_eq!(undone["plan"]["current"]["resume"], 54.);
        assert_eq!(undone["plan"]["play"], false);
        assert!(queue.apply(json!({"op":"redo","token":token})).is_err());
        let next = queue.status()["history"]["token"].clone();
        let redone = apply(&mut queue, json!({"op":"redo","token":next}));
        assert_eq!(redone["plan"]["current"]["key"], *second);
        assert_eq!(queue.state()["playlists"][1]["items"][0]["key"], *first);
    }

    #[test]
    fn imported_stream_credentials_are_available_to_playback_but_not_to_snapshots() {
        let (_dir, mut queue) = TestDir::open();
        let document = json!({"version":1,"playlists":[{"name":"Cameras","items":[
            {"provider":"live","title":"Driveway","stream_url":"rtsp://operator:secret@camera.test/main?token=hidden"}
        ]}]}).to_string();
        let preview = apply(&mut queue, json!({"op":"import","text":document}));
        assert_eq!(preview["receipt"]["valid"], 1);
        assert_eq!(queue.state()["playlists"].as_array().unwrap().len(), 1);
        apply(
            &mut queue,
            json!({"op":"import","text":document,"confirm":true}),
        );
        let list = queue.state()["playlists"][1]["key"].clone();
        let output = apply(&mut queue, json!({"op":"playlist_play","playlist":list}));
        assert_eq!(
            output["plan"]["current"]["stream_url"],
            "rtsp://operator:secret@camera.test/main?token=hidden"
        );
        let camera = output["plan"]["current"]["key"].clone();
        apply(
            &mut queue,
            json!({"op":"tick","key":camera,"youtube_live":true}),
        );
        let state = queue.state();
        assert_eq!(state["queue"][0]["provider"], "live");
        assert!(state["queue"][0]["youtube_live"].is_null());
        let snapshot = state.to_string();
        assert!(
            !snapshot.contains("stream_url")
                && !snapshot.contains("secret")
                && !snapshot.contains("hidden")
        );
    }

    #[test]
    fn library_import_and_fixture_ids_cannot_inject_non_youtube_media() {
        let (_dir, mut queue) = TestDir::open();
        assert!(
            queue
                .apply(json!({"op":"add","url":"https://youtube.com.example/watch?v=ABCDEFGHIJK"}))
                .is_err()
        );
        assert!(
            queue
                .apply(json!({"op":"add","url":"local:sample.webm"}))
                .is_err()
        );
        assert!(
            queue
                .apply(json!({"op":"fixture","id":"local:../sample.webm"}))
                .is_err()
        );
        assert!(
            queue
                .apply(
                    json!({"op":"add","url":"https://www.youtube.com/playlist?list=PLabcdefghij"})
                )
                .is_err()
        );
        let requested = apply(
            &mut queue,
            json!({"op":"import","url":"https://www.youtube.com/playlist?list=PLabcdefghij"}),
        );
        assert_eq!(requested["import"]["id"], "PLabcdefghij");
        let before = queue.state();
        assert!(
            queue
                .apply(json!({"op":"imported","title":"Danger","items":[
                    {"id":"ABCDEFGHIJK"}, {"id":"local:sample.webm"}
                ]}))
                .is_err()
        );
        assert_eq!(queue.state(), before);
        apply(
            &mut queue,
            json!({"op":"fixture","id":"local:sample.webm","title":"First"}),
        );
        apply(
            &mut queue,
            json!({"op":"fixture","id":"local:sample.webm","title":"Changed"}),
        );
        let state = queue.state();
        assert!(state["current"].is_null());
        assert_eq!(
            state["playlists"][0]["items"],
            json!([{
                "key":state["playlists"][0]["items"][0]["key"], "id":"local:sample.webm",
                "title":"First", "duration":0., "resume":0., "thumbnail":"",
                "start":0., "channel":"", "status":"queued", "local":true
            }])
        );
    }
}

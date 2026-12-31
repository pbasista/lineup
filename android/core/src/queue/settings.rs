use crate::settings::{Platform, tracks, valid_skip_category};

use super::*;

pub(super) fn defaults() -> Value {
    Platform::Android.defaults()
}

pub(super) fn migrate(settings: &mut Value) -> bool {
    Platform::Android.normalize(settings)
}

impl Queue {
    pub(super) fn configure(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let op = text(command, "op");
        let legacy;
        let patch = match op {
            "settings" => &command["patch"],
            "volume" => {
                legacy = json!({"volume":command["volume"]});
                &legacy
            }
            "mode" => {
                legacy = json!({"mode":command["mode"]});
                &legacy
            }
            "prefer_sdr" => {
                legacy = json!({"prefer_sdr":command["enabled"]});
                &legacy
            }
            "set_mute" => {
                let muted = command["muted"].as_bool().context("Invalid muted")?;
                if muted == (self.volume() == 0) {
                    return Ok(());
                }
                legacy = json!({"volume":if muted { 0 } else { self.last_volume }});
                &legacy
            }
            _ => unreachable!(),
        };
        let fields = Platform::Android.validate_patch(patch)?;
        self.apply_settings(fields, effects);
        if op == "volume" && effects.transport.is_none() {
            effects.transport = Some(json!({"op":"volume","volume":self.volume()}));
        }
        Ok(())
    }

    pub(super) fn apply_settings(&mut self, fields: &Map<String, Value>, effects: &mut Effects) {
        let mode = self.mode();
        if mode != "audio" && fields.get("mode").is_some_and(|mode| mode == "audio") {
            self.player.video_geometry = VideoGeometry::default();
        }
        for (field, value) in fields {
            if self.library.settings[field] == *value {
                continue;
            }
            if field == "volume" {
                let old = self.volume();
                let volume = value.as_u64().unwrap();
                if volume > 0 {
                    self.last_volume = volume;
                } else if old > 0 {
                    self.last_volume = old;
                }
                effects.transport = Some(json!({"op":"volume","volume":volume}));
            } else {
                if field == "audio_preferences" {
                    self.audio_choice = None;
                }
                if matches!(
                    field.as_str(),
                    "mode" | "max_height" | "prefer_fps" | "prefer_sdr"
                ) {
                    self.player.quality_notice = None;
                }
                effects.plan = true;
            }
            self.library.settings[field] = value.clone();
            effects.save = true;
        }
    }

    pub(super) fn check_current(&self, command: &Value) -> Result<&str> {
        let current = self
            .library
            .current
            .as_deref()
            .context("No queue entry selected")?;
        if let Some(key) = optional(command, "key")? {
            ensure!(
                key == current,
                "The current clip changed. Try again on the new clip."
            );
        }
        Ok(current)
    }

    pub(super) fn seek(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        self.check_current(command)?;
        ensure!(
            !self.current_item().is_some_and(live_playback),
            "Live streams have no seek history"
        );
        let mut position = nonnegative(command, "position")?;
        if self.duration > 0. {
            position = position.min(self.duration);
        }
        self.position = position;
        effects.dirty |= self.remember();
        effects.transport = Some(json!({"op":"seek","position":position}));
        Ok(())
    }

    pub(super) fn update_segments(&mut self, tick: &Value) {
        if let Some(rows) = tick["segments"].as_array() {
            let rows = rows.iter().take(256).filter_map(|row| {
                let start = seconds(&row["start"])?;
                let end = seconds(&row["end"]).filter(|end| *end > start)?;
                valid_skip_category(&row["category"]).then(|| json!({"start":start,"end":end,"category":row["category"],"skip":row["skip"]==true}))
            });
            self.segments = rows.collect();
        }
        if let Some(undo) = tick["undo_skip"].as_bool() {
            self.undo_skip = undo;
        }
    }

    pub(super) fn tracks_view(&self) -> Value {
        if !self.armed {
            return Value::Null;
        }
        let mut tracks = self.tracks.clone();
        tracks["video"] = json!(self.mode() != "audio");
        tracks["subtitle_selected"] = json!(self.subtitle_choice);
        if tracks["subtitles"].is_null() {
            tracks["subtitles"] = self
                .player
                .subtitles
                .iter()
                .map(|row| {
                    let id = if row.id.is_empty() {
                        &row.language
                    } else {
                        &row.id
                    };
                    let label = if row.label.is_empty() {
                        &row.language
                    } else {
                        &row.label
                    };
                    json!({"id":id,"label":label,"language":row.language})
                })
                .collect();
        }
        if tracks["subtitle_id"].is_null() {
            tracks["subtitle_id"] = json!(self.player.subtitle);
        }
        tracks
    }

    pub(super) fn update_tracks(&mut self, tick: &Value) {
        let native = tick["op"] == "tick";
        for (field, input) in [
            ("audio", if native { "audio_tracks" } else { "audio" }),
            ("subtitles", "subtitles"),
        ] {
            // Legacy subtitle ticks have languages but no stable IDs. Do not
            // erase a resolver catalog with an incomplete native report.
            if let Some(rows) = tick[input].as_array()
                && (!native || field == "audio" || rows.iter().any(|row| row["id"].is_string()))
            {
                let rows = rows.iter().take(TRACK_LIMIT).filter_map(|row| {
                    let id = track_id(&row["id"])?;
                    if id.is_empty() {
                        return None;
                    }
                    let label = text(row, "label");
                    let language = text(row, "language");
                    Some(json!({"id":id,"label":if label.len() <= 256 && public_text(label) && !label.is_empty() { label } else { id },
                        "language":if language.len() <= 64 && public_text(language) { language } else { "" }}))
                });
                self.tracks[field] = rows.collect();
            }
        }
        for (field, input) in [
            ("audio_id", if native { "audio_track" } else { "audio_id" }),
            ("subtitle_id", "subtitle_id"),
            ("default_audio_id", "default_audio_id"),
        ] {
            if let Some(id) = track_id(&tick[input]) {
                self.tracks[field] = json!(id);
            }
        }
        if native
            && tick.get("subtitle_id").is_none()
            && let Some(id) = track_id(&tick["subtitle"])
        {
            self.tracks["subtitle_id"] = json!(id);
        }
        if !native {
            self.tracks["loading"] = json!(tick["loading"] == true);
            let error = text(tick, "error");
            self.tracks["error"] = json!(if error.len() <= 400 && public_text(error) {
                error
            } else {
                ""
            });
        }
    }

    pub(super) fn restore_subtitle(&mut self, effects: &mut Effects) {
        if self.subtitle_restore == SubtitleRestore::Done
            || self.mode() != "video"
            || self.settings()["subtitles_enabled"] != true
        {
            return;
        }
        let preferences = &self.settings()["subtitle_preferences"];
        if preferences.as_array().is_none_or(Vec::is_empty) {
            return;
        }
        let catalog = self.tracks["loading"].as_bool();
        if catalog == Some(true)
            || (catalog.is_none() && self.subtitle_restore == SubtitleRestore::Discovering)
        {
            return;
        }
        // A lazy catalog can arrive before the source is installed. Wait for
        // actual playback tracks so the engine can load a catalog-only caption.
        let ready =
            self.player.playing || !self.player.video.is_empty() || !self.player.audio.is_empty();
        if catalog.is_some() && !ready {
            return;
        }
        let rows = self.tracks["subtitles"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if let Some((_, row)) =
            tracks::preferred_subtitle(Platform::Android, preferences, rows.iter())
        {
            let id = text(row, "id");
            if self.tracks["subtitle_id"] != id {
                effects.transport = Some(json!({
                    "op":"subtitles","key":self.library.current,"id":id,"automatic":true
                }));
            }
            self.subtitle_restore = SubtitleRestore::Done;
        } else if ready {
            if catalog.is_none()
                && rows.len() < TRACK_LIMIT
                && self.current_item().is_some_and(commands::youtube_item)
            {
                self.subtitle_restore = SubtitleRestore::Discovering;
                effects.transport = Some(json!({
                    "op":"tracks","key":self.library.current,"automatic":true
                }));
            } else {
                self.subtitle_restore = SubtitleRestore::Done;
            }
        }
    }

    pub(super) fn track_command(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let op = text(command, "op");
        if op == "track_catalog" {
            if self.armed
                && command["key"].as_str().is_some()
                && command["key"].as_str() == self.library.current.as_deref()
            {
                self.update_tracks(command);
                self.restore_subtitle(effects);
            }
            return Ok(());
        }
        let key = self.check_current(command)?;
        ensure!(self.armed, "No clip is loaded");
        if op == "tracks" {
            effects.transport = Some(json!({"op":"tracks","key":key}));
            return Ok(());
        }
        let requested = track_id(&command["id"]).context("Invalid track ID")?;
        let audio = op == "audio_track";
        let field = if audio { "audio" } else { "subtitles" };
        let selected = if audio { "audio_id" } else { "subtitle_id" };
        let view = self.tracks_view();
        let rows = view[field]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let enable = command
            .get("enable")
            .map(|value| value.as_bool().context("Invalid subtitle state"))
            .transpose()?;
        let cycling = flag(command, "cycle")?;
        let previous = flag(command, "previous")?;
        let is_known = |id: &str| rows.iter().any(|row| row["id"] == id);
        let id = if cycling {
            ensure!(!rows.is_empty(), "No tracks found. Refresh the track list.");
            let existing = if !audio && !self.subtitle_choice.is_empty() {
                &self.subtitle_choice
            } else {
                text(&view, selected)
            };
            let current = rows.iter().position(|row| row["id"] == existing);
            let next = if previous {
                current.map_or(rows.len() - 1, |i| (i + rows.len() - 1) % rows.len())
            } else {
                current.map_or(0, |i| (i + 1) % rows.len())
            };
            text(&rows[next], "id")
        } else if !audio && enable == Some(true) && requested.is_empty() {
            if is_known(&self.subtitle_choice) {
                self.subtitle_choice.as_str()
            } else {
                tracks::preferred_subtitle(
                    Platform::Android,
                    &self.settings()["subtitle_preferences"],
                    rows.iter(),
                )
                .map(|(_, row)| text(row, "id"))
                .or_else(|| rows.first().map(|row| text(row, "id")))
                .context("No subtitles found. Refresh the track list.")?
            }
        } else {
            requested
        };
        ensure!(
            id.is_empty() || is_known(id),
            "That track is unavailable. Refresh the track list."
        );
        let id = id.to_owned();
        if audio {
            if !id.starts_with("media3:") && self.current_item().is_some_and(commands::youtube_item)
            {
                if id != "original" && tracks::valid_audio(Platform::Android, &id) {
                    effects.save |=
                        tracks::promote(&mut self.library.settings["audio_preferences"], &id);
                }
                if self.audio_choice.as_deref() != Some(id.as_str()) {
                    self.audio_choice = Some(id.clone());
                    effects.plan = true;
                }
            } else {
                effects.transport = Some(json!({"op":"audio_track","id":id}));
            }
            self.tracks[selected] = json!(id);
            return Ok(());
        }
        self.subtitle_restore = SubtitleRestore::Done;
        if !id.is_empty() {
            self.subtitle_choice.clone_from(&id);
            if tracks::valid_subtitle(Platform::Android, &id) {
                effects.save |=
                    tracks::promote(&mut self.library.settings["subtitle_preferences"], &id);
            }
        } else if self.subtitle_choice.is_empty() {
            text(&view, selected).clone_into(&mut self.subtitle_choice);
        }
        let visible = enable != Some(false) && !id.is_empty();
        if self.settings()["subtitles_enabled"] != visible {
            self.library.settings["subtitles_enabled"] = json!(visible);
            effects.save = true;
        }
        let id = if visible { id.as_str() } else { "" };
        if self
            .player
            .subtitles
            .iter()
            .any(|row| row.id.is_empty() && row.language == id)
        {
            effects.transport =
                Some(json!({"op":"subtitles","key":self.library.current,"language":id}));
        } else {
            effects.transport = Some(json!({"op":"subtitles","key":self.library.current,"id":id}));
        }
        Ok(())
    }
}

fn track_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| {
        id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    })
}

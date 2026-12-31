use std::collections::HashSet;

use super::*;
use crate::{
    library_model::{
        LIMIT, entry,
        operations::{PinnedClip, insertion_index, preferred_index, selected_before},
        order::{previous_index, replacement_index},
    },
    live as camera,
    youtube::{clean_playlist_title, playlist_import_name},
};

pub(super) fn selector(command: &Value) -> Result<&str> {
    match &command["playlist"] {
        Value::Null => Ok(""),
        Value::String(key) => Ok(key),
        _ => bail!("Invalid playlist key"),
    }
}

pub(super) fn target_list(target: &str) -> &str {
    if matches!(target, "now" | "next" | "queue") {
        ""
    } else {
        target
    }
}

pub(super) fn youtube_item(item: &Value) -> bool {
    item["local"] != true
        && (item["provider"].is_null() || item["provider"] == "youtube")
        && video_id(text(item, "id"))
}

pub(super) fn keys(command: &Value) -> Result<HashSet<&str>> {
    match (&command["key"], &command["keys"]) {
        (Value::String(key), Value::Null) if !key.is_empty() => Ok(HashSet::from([key.as_str()])),
        (Value::Null, Value::Array(keys)) => {
            ensure!(
                !keys.is_empty() && keys.len() <= LIMIT,
                "Select at least one entry"
            );
            let mut selected = HashSet::with_capacity(keys.len());
            for key in keys {
                let key = key
                    .as_str()
                    .filter(|key| !key.is_empty())
                    .context("Invalid entry key")?;
                ensure!(selected.insert(key), "Duplicate entry key");
            }
            Ok(selected)
        }
        _ => bail!("Supply either key or keys"),
    }
}

fn portable(item: &Value) -> bool {
    item["local"] != true && item["presentation_music"] != true && !fixture_id(text(item, "id"))
}

pub(super) struct Import {
    pub(super) key: String,
    pub(super) playlist: Option<String>,
    pub(super) web: bool,
    source: String,
    error: Option<String>,
    requested_name: Option<String>,
    previous: Option<String>,
    following: Option<String>,
    play: bool,
}

impl Import {
    pub(super) fn snapshot(&self) -> Value {
        json!({"key":self.key,"playlist":self.playlist,"url":format!("https://www.youtube.com/playlist?list={}",self.source),
            "count":0,"status":if self.error.is_some() { "error" } else { "running" }, "error":self.error})
    }

    pub(super) fn disarm(&mut self) {
        self.play = false;
    }
}

struct Intent<'a> {
    playlist: &'a str,
    at: usize,
    play: bool,
}

impl<'a> Intent<'a> {
    fn new(queue: &Queue, command: &'a Value) -> Result<Self> {
        let explicit = optional(command, "target")?;
        let legacy = command["op"] == "add"
            && explicit.is_none()
            && !command["playlist"].is_boolean()
            && command["position"].is_null();
        let target = if command["op"] == "immich_video" {
            let playlist = selector(command)?;
            if !playlist.is_empty() {
                playlist
            } else if flag(command, "enqueue")? {
                "queue"
            } else {
                "now"
            }
        } else {
            match explicit {
                Some(target) => target,
                None if command["playlist"].is_string() => selector(command)?,
                None => "queue",
            }
        };
        let playlist = target_list(target);
        let items = queue.library.items_view(playlist)?;
        let position = optional(command, "position")?;
        ensure!(
            matches!(position, None | Some("next" | "end")),
            "Invalid insertion position"
        );
        let next = position == Some("next")
            || position.is_none() && (matches!(target, "now" | "next") || flag(command, "next")?);
        let anchor = queue
            .library
            .list_cursor(playlist)
            .and_then(|key| find(items, key).ok());
        let at = if let Some(after) = optional(command, "after")? {
            find(items, after)? + 1
        } else if next {
            anchor.map_or_else(
                || if position.is_some() { items.len() } else { 0 },
                |i| i + 1,
            )
        } else {
            items.len()
        };
        let play = if command.get("play").is_some() {
            flag(command, "play")?
        } else {
            target == "now"
                || !legacy
                    && command["op"] == "add"
                    && position.is_none()
                    && matches!(target, "next" | "queue")
                    && queue.library.current.is_none()
        };
        Ok(Self { playlist, at, play })
    }
}

impl Queue {
    pub(crate) fn enqueue_prepared(
        &mut self,
        command: &Value,
        mut clips: Vec<Value>,
    ) -> Result<Value> {
        ensure!(!clips.is_empty(), "No clips to add");
        let intent = Intent::new(self, command)?;
        self.library.check_capacity(0, clips.len())?;
        for clip in &mut clips {
            ensure!(
                clip.is_object() && !text(clip, "id").is_empty(),
                "Invalid prepared entry"
            );
            clip["key"] = json!(key());
            if clip["status"].is_null() {
                clip["status"] = json!("queued");
            }
        }
        ensure!(!intent.play || available(&clips[0]), "Entry is unavailable");
        let capture = Capture::enqueue(self, intent.playlist);
        let mut effects = Effects::default();
        self.enqueue(intent, clips, &mut effects)?;
        Ok(self.finish(effects, capture, text(command, "_client")))
    }

    pub(crate) fn preload_item(&self, key: &str, playlist: &str) -> Result<Value> {
        let items = self.library.items_view(playlist)?;
        let item = if key.is_empty() {
            preferred_index(items, self.library.list_cursor(playlist)).map(|i| &items[i])
        } else {
            Some(&items[find(items, key)?])
        };
        Ok(item
            .filter(|item| available(item) && youtube_item(item) && item["youtube_live"] != true)
            .map_or(Value::Null, |item| {
                self.plan_item(item, resume(item), false)
            }))
    }

    fn enqueue(
        &mut self,
        intent: Intent<'_>,
        clips: Vec<Value>,
        effects: &mut Effects,
    ) -> Result<()> {
        let count = clips.len();
        let first = clips[0]["key"].clone();
        self.library
            .items(intent.playlist)?
            .splice(intent.at..intent.at, clips);
        effects.receipt = Some(if count == 1 {
            json!({"key":first})
        } else {
            json!({"key":first,"count":count})
        });
        effects.dirty = true;
        effects.list_change = true;
        effects.plan = true;
        if intent.play {
            self.select_in(intent.playlist, Some(intent.at), false, effects)?;
            effects.playback_activity = true;
        }
        Ok(())
    }

    fn youtube_entry(&self, id: &str, start: f64) -> Value {
        let mut clip = entry(id, start);
        if let Some(known) = self.library.all_items().find(|item| {
            item["id"] == id
                && youtube_item(item)
                && (item["title"] != id || item["youtube_live"] == true)
        }) {
            for field in [
                "title",
                "channel",
                "thumbnail",
                "duration",
                "upload_date",
                "view_count",
                "like_count",
                "dislike_count",
                "status",
                "youtube_live",
            ] {
                if let Some(value) = known.get(field) {
                    clip[field] = value.clone();
                }
            }
        }
        clip
    }

    pub(super) fn edit(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let op = text(command, "op");
        match op {
            "add" => {
                let raw = required(command, "url")?;
                let direct = command["target"].is_string() || command["playlist"].is_boolean();
                if direct
                    && command["playlist"] != true
                    && let Some(url) = camera::parse(raw)?
                {
                    self.library.check_capacity(0, 1)?;
                    let item = camera::item(url, text(command, "name"))?;
                    return self.enqueue(Intent::new(self, command)?, vec![item], effects);
                }
                let link = parse_link(raw, command["playlist"] == true)?;
                if link.list {
                    ensure!(
                        command["playlist"] == true,
                        "Use Import for a YouTube playlist"
                    );
                    self.start_import(command, &link.id, false, true, effects)?;
                } else {
                    self.library.check_capacity(0, 1)?;
                    let clip = self.youtube_entry(&link.id, link.start);
                    let intent = Intent::new(self, command)?;
                    ensure!(!intent.play || available(&clip), "Entry is unavailable");
                    self.enqueue(intent, vec![clip], effects)?;
                }
            }
            "playlist_import" | "import" if command.get("text").is_none() => {
                let link = parse_link(required(command, "url")?, true)?;
                let web = op == "playlist_import";
                self.start_import(command, &link.id, web, web, effects)?;
            }
            "import" | "playlist_import_text" => self.import_text(command, effects)?,
            "imported" => self.imported(command, effects)?,
            "cancel_import" => {
                let key = required(command, "key")?;
                ensure!(
                    self.import.as_ref().is_some_and(|job| job.key == key),
                    "Import not found"
                );
                self.cancel_import(effects);
            }
            "fixture" => {
                let id = required(command, "id")?;
                ensure!(fixture_id(id), "Invalid local fixture ID");
                if !self.library.all_items().any(|clip| clip["id"] == id) {
                    self.library.check_capacity(0, 1)?;
                    let title = title(text(command, "title"), id, 400);
                    self.library.queue.push(new_clip(id, &title, 0., 0.));
                    effects.dirty = true;
                    effects.plan = true;
                }
            }
            "create" | "playlist_create" => {
                let key = self
                    .library
                    .add_list(required(command, "name")?, Vec::new())?;
                effects.receipt = Some(if op == "create" {
                    json!({"playlist":key})
                } else {
                    json!({"key":key})
                });
                effects.dirty = true;
            }
            "rename" | "playlist_rename" => {
                let key = required(command, if op == "rename" { "playlist" } else { "key" })?;
                let name = required(command, "name")?;
                if self.library.list(key)?.name != name.trim() {
                    self.library.rename_list(key, name)?;
                    if let Some(job) = self
                        .import
                        .as_mut()
                        .filter(|job| job.playlist.as_deref() == Some(key))
                    {
                        job.requested_name = None;
                    }
                    effects.dirty = true;
                }
            }
            "delete" | "playlist_delete" => {
                let key = required(command, if op == "delete" { "playlist" } else { "key" })?;
                self.delete_playlist(key, effects)?;
            }
            "playlist_duplicate" => {
                let source = required(command, "key")?;
                let key = self.library.duplicate_playlist(source, portable)?;
                effects.receipt = Some(json!({"key":key}));
                effects.dirty = true;
            }
            "playlist_enqueue" => self.enqueue_playlist(command, effects)?,
            "move" => {
                let list = selector(command)?;
                let keys = keys(command)?;
                let before = optional(command, "before")?;
                let revision = command["revision"].as_u64();
                let legacy = command["keys"].is_null() && command.get("revision").is_none();
                ensure!(
                    legacy || revision == Some(self.revision),
                    "List changed. Try moving again."
                );
                let changed = self.library.reorder_matching(
                    list,
                    |key| keys.contains(key),
                    keys.len(),
                    before,
                )?;
                effects.dirty = changed;
                effects.plan = changed && self.library.is_active(list);
            }
            "remove" | "remove_many" | "copy" => self.transfer(command, effects)?,
            "clear" => self.clear_playlist(selector(command)?, effects)?,
            "shuffle" => self.shuffle_playlist(selector(command)?, effects)?,
            "playlist_options" | "repeat" => self.playlist_options(command, effects)?,
            "reset_plays" | "reset_position" => self.reset_entries(command, effects)?,
            "export" => effects.receipt = Some(Value::String(self.export(command)?)),
            "saved_cameras" => effects.receipt = Some(camera::saved_cameras(&self.library)),
            "stream_details" => {
                let key = required(command, "key")?;
                let item = self
                    .library
                    .all_items()
                    .find(|item| item["key"] == key && live(item))
                    .context("Live stream not found")?;
                effects.receipt = Some(camera::details(item));
            }
            "stream_edit" => self.edit_stream(command, effects)?,
            "stream_refresh" => {
                let key = self.check_current(command)?;
                ensure!(
                    self.current_item().is_some_and(live),
                    "No camera snapshot is active"
                );
                effects.transport = Some(json!({"op":op,"key":key}));
            }
            "kodi_playlist" => self.kodi_playlist(command, effects)?,
            _ => bail!("Unknown command"),
        }
        effects.list_change |= effects.dirty
            && matches!(
                op,
                "add"
                    | "playlist_import"
                    | "import"
                    | "playlist_import_text"
                    | "imported"
                    | "fixture"
                    | "create"
                    | "playlist_create"
                    | "rename"
                    | "playlist_rename"
                    | "delete"
                    | "playlist_delete"
                    | "playlist_duplicate"
                    | "playlist_enqueue"
                    | "move"
                    | "remove"
                    | "remove_many"
                    | "copy"
                    | "clear"
                    | "shuffle"
                    | "kodi_playlist"
            );
        Ok(())
    }

    fn start_import(
        &mut self,
        command: &Value,
        id: &str,
        create: bool,
        web: bool,
        effects: &mut Effects,
    ) -> Result<()> {
        ensure!(
            !self.import.as_ref().is_some_and(|job| job.error.is_none()),
            "A playlist import is already in progress."
        );
        let mut requested_name = None;
        let (playlist, at, play, created) = if create {
            self.library.check_capacity(1, 1)?;
            let name = optional(command, "name")?.unwrap_or("YouTube playlist");
            let playlist = self.library.add_list(name, Vec::new())?;
            if command["name"].is_null() {
                requested_name = Some(self.library.list(&playlist)?.name.clone());
            }
            effects.dirty = true;
            (Some(playlist), 0, false, true)
        } else if web {
            self.library.check_capacity(0, 1)?;
            let intent = Intent::new(self, command)?;
            (
                Some(self.library.playlist_key(intent.playlist).to_owned()),
                intent.at,
                intent.play,
                false,
            )
        } else {
            let playlist = optional(command, "playlist")?;
            self.library
                .check_capacity(usize::from(playlist.is_none()), 1)?;
            let len = playlist
                .map(|key| self.library.items_view(key).map(|items| items.len()))
                .transpose()?
                .unwrap_or(0);
            (playlist.map(str::to_owned), len, false, false)
        };
        let items = playlist
            .as_ref()
            .map(|list| self.library.items_view(list).expect("validated playlist"));
        let job = Import {
            key: key(),
            playlist,
            web,
            source: id.to_owned(),
            error: None,
            requested_name,
            previous: items
                .and_then(|items| at.checked_sub(1).and_then(|i| items.get(i)))
                .map(|item| text(item, "key").to_owned()),
            following: items
                .and_then(|items| items.get(at))
                .map(|item| text(item, "key").to_owned()),
            play,
        };
        let mut request = json!({"id":id,"key":job.key});
        if let Some(playlist) = &job.playlist {
            request["playlist"] = json!(playlist);
        }
        if web {
            effects.receipt = Some(if created {
                json!({"key":job.key,"playlist_key":job.playlist,"list":true})
            } else {
                json!({"key":job.key,"list":true})
            });
        }
        self.import = Some(job);
        effects.import = Some(request);
        self.error.clear();
        Ok(())
    }

    pub(super) fn cancel_import(&mut self, effects: &mut Effects) {
        if let Some(job) = self.import.take().filter(|job| job.error.is_none()) {
            effects.cancel_import = Some(job.key);
        }
    }

    fn cancel_import_for(&mut self, playlist: &str, effects: &mut Effects) {
        if self.import.as_ref().and_then(|job| job.playlist.as_deref())
            == Some(self.library.playlist_key(playlist))
        {
            self.cancel_import(effects);
        }
    }

    pub(super) fn imported_list<'a>(&'a self, command: &'a Value) -> Option<&'a str> {
        self.import
            .as_ref()
            .and_then(|job| job.playlist.as_deref())
            .or_else(|| command["playlist"].as_str())
    }

    fn imported(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        if let Some(key) = optional(command, "key")?
            && !self.import.as_ref().is_some_and(|job| job.key == key)
        {
            return Ok(());
        }
        let job = self.import.take();
        let result = self.finish_import(command, job.as_ref(), effects);
        match result {
            Err(err) if job.as_ref().is_some_and(|job| job.web) => {
                let mut job = job.unwrap();
                let mut message = String::new();
                update_text(&mut message, &err.to_string(), 400);
                if message.is_empty() {
                    message.push_str("Playlist import failed");
                }
                job.error = Some(message);
                self.import = Some(job);
                Ok(())
            }
            result => result,
        }
    }

    fn finish_import(
        &mut self,
        command: &Value,
        job: Option<&Import>,
        effects: &mut Effects,
    ) -> Result<()> {
        if let Some(error) = command["error"].as_str() {
            anyhow::bail!(
                "{}",
                if public_text(error) {
                    error
                } else {
                    "Playlist import failed"
                }
            );
        }
        let playlist = match job {
            Some(job) => job.playlist.as_deref(),
            None => optional(command, "playlist")?,
        };
        let rows = command["items"]
            .as_array()
            .context("Missing playlist items")?;
        ensure!(!rows.is_empty(), "No videos in playlist");
        self.library
            .check_capacity(usize::from(playlist.is_none()), rows.len())?;
        let mut clips = Vec::with_capacity(rows.len());
        for row in rows {
            let id = required(row, "id")?;
            ensure!(video_id(id), "Invalid YouTube video ID in playlist");
            let mut clip = self.youtube_entry(id, 0.);
            clip["title"] = json!(title(text(row, "title"), text(&clip, "title"), 400));
            if let Some(duration) = seconds(&row["duration"]).filter(|&n| n > 0.) {
                clip["duration"] = json!(duration);
            }
            clips.push(clip);
        }
        let owner = clean_playlist_title(text(command, "owner"));
        let name = clean_playlist_title(text(command, "title"))
            .map(|name| playlist_import_name(name, owner));
        let destination = if let Some(playlist) = playlist {
            let items = self.library.items_view(playlist)?;
            let at = insertion_index(
                items,
                job.and_then(|job| job.previous.as_deref()),
                job.and_then(|job| job.following.as_deref()),
                items.len(),
            );
            let first = clips.iter().position(available);
            self.library.items(playlist)?.splice(at..at, clips);
            if let Some(job) = job {
                if let Some((placeholder, name)) = job.requested_name.as_ref().zip(name.as_ref()) {
                    self.library
                        .apply_import_title(playlist, placeholder, name)?;
                }
                if job.play
                    && let Some(first) = first
                {
                    self.select_in(playlist, Some(at + first), false, effects)?;
                    effects.playback_activity = true;
                }
            }
            playlist.to_owned()
        } else {
            self.library
                .add_list(name.as_deref().unwrap_or("Imported playlist"), clips)?
        };
        let list = self.library.list(&destination)?;
        effects.receipt = Some(json!({"playlist":list.key,"name":list.name,"count":rows.len()}));
        self.error.clear();
        effects.dirty = true;
        effects.plan = true;
        Ok(())
    }

    fn delete_playlist(&mut self, playlist: &str, effects: &mut Effects) -> Result<()> {
        self.library.list(playlist)?;
        let active = self.library.is_active(playlist);
        if active {
            self.remember();
        }
        self.cancel_import_for(playlist, effects);
        self.library.remove_playlist(playlist)?;
        if active {
            self.armed = false;
            self.play = false;
            self.audio_choice = None;
            self.reset_status(self.library.index(), false);
            self.error.clear();
        }
        effects.dirty = true;
        effects.plan = active;
        Ok(())
    }

    fn clear_playlist(&mut self, playlist: &str, effects: &mut Effects) -> Result<()> {
        let changed = self.library.clear_items(playlist)?;
        self.cancel_import_for(playlist, effects);
        if self.library.is_active(playlist) && self.library.current.is_some() {
            self.select(None, false, false, false, effects);
        }
        effects.dirty |= changed;
        Ok(())
    }

    fn enqueue_playlist(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let playlist = required(command, "key")?;
        let replace = flag(command, "replace")?;
        let copied = self.library.playlist_copies(playlist, replace, portable)?;
        if replace {
            self.remember();
            self.cancel_import_for("", effects);
            self.library.queue = copied.into();
            self.library.active_playback_mut().repeats = 0;
            let next = self
                .armed
                .then(|| self.library.queue.iter().position(available))
                .flatten();
            self.select(next, self.armed, self.play, false, effects);
        } else {
            self.library.queue.extend(copied);
        }
        effects.dirty = true;
        effects.plan = true;
        Ok(())
    }

    fn transfer(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let op = text(command, "op");
        let source = selector(command)?;
        let keys = keys(command)?;
        let moving = op == "copy" && flag(command, "move")?;
        let target = if op == "copy" {
            let target = target_list(required(command, "target")?);
            ensure!(
                self.library.playlist_key(source) != self.library.playlist_key(target),
                "Choose a different playlist"
            );
            self.library.items_view(target)?;
            Some(target)
        } else {
            None
        };
        const NOT_PORTABLE: &str = "Temporary entries cannot be copied or moved between playlists";
        if let Some(target) = target.filter(|_| !moving) {
            self.library
                .copy_entries(source, target, &keys, portable, NOT_PORTABLE)?;
            effects.receipt = Some(json!({"count":keys.len()}));
            effects.plan = self.library.is_active(target);
            effects.dirty = true;
            return Ok(());
        }
        let active = self.library.is_active(source);
        let current = if active
            && self
                .library
                .current
                .as_deref()
                .is_some_and(|key| keys.contains(key))
        {
            self.library.index()
        } else {
            None
        };
        let before = if let Some(target) = target {
            ensure!(
                self.library.selected_items(source, &keys)?.all(portable),
                NOT_PORTABLE
            );
            let before = current.map_or(0, |i| selected_before(&self.library.queue, i, &keys));
            if current.is_some() {
                self.remember();
            }
            self.library.move_entries(source, target, &keys)?;
            before
        } else {
            self.library.remove_entries(source, &keys, current)?
        };
        let index = current.map(|index| index - before);
        if let Some(from) = index {
            let items = &self.library.queue;
            let legacy =
                command["_client"].is_null() && op == "remove" && command["playlist"].is_string();
            let next = if !self.armed {
                None
            } else if legacy {
                items[from..]
                    .iter()
                    .position(available)
                    .map(|i| from + i)
                    .or_else(|| {
                        (self.repeat() == "all")
                            .then(|| items.iter().position(available))
                            .flatten()
                    })
            } else {
                replacement_index(items, from)
            };
            self.library.reset_repeat_one();
            self.select(next, self.armed, self.play, false, effects);
        }
        self.library.clear_missing_cursor(source)?;
        effects.plan |= active || target.is_some_and(|target| self.library.is_active(target));
        effects.dirty = true;
        if op != "remove" {
            effects.receipt = Some(json!({"count":keys.len()}));
        }
        Ok(())
    }

    fn playlist_options(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let list = selector(command)?;
        self.library.items_view(list)?;
        let repeat = optional(command, "repeat")?;
        ensure!(
            repeat.is_none_or(|value| matches!(value, "off" | "all" | "one")),
            "Invalid repeat mode"
        );
        if command["op"] == "repeat" {
            ensure!(repeat.is_some(), "Invalid repeat mode");
        }
        let limit = command
            .get("repeat_limit")
            .map(|v| {
                v.as_u64()
                    .filter(|&n| u32::try_from(n).is_ok())
                    .context("Invalid repeat limit")
            })
            .transpose()?;
        let reshuffle = command
            .get("reshuffle")
            .map(|v| v.as_bool().context("Invalid reshuffle option"))
            .transpose()?;
        if self
            .library
            .update_playlist_options(list, repeat, limit, reshuffle)
        {
            effects.save = true;
            effects.plan |= self.library.is_active(list);
        }
        Ok(())
    }

    fn shuffle_playlist(&mut self, list: &str, effects: &mut Effects) -> Result<()> {
        if self.library.shuffle_playlist(list, PinnedClip::Current)? {
            effects.dirty = true;
            effects.plan |= self.library.is_active(list);
        }
        Ok(())
    }

    fn reset_entries(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let list = selector(command)?;
        effects.dirty = if command["op"] == "reset_position" {
            self.library.reset_clip_position(
                list,
                required(command, "key")?,
                "Stop playing this clip before resetting its position",
            )?
        } else {
            self.library.reset_plays(list, optional(command, "key")?)?
        };
        Ok(())
    }

    fn edit_stream(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let key = required(command, "key")?;
        let url = camera::parse(required(command, "url")?)?
            .context("Enter an HTTP, HTTPS, RTSP or HTSP stream address")?;
        let title = camera::title(&url, text(command, "name"))?;
        let current = self
            .library
            .all_items()
            .find(|item| item["key"] == key && live(item))
            .context("Live stream not found")?;
        let interval = if let Some(seconds) = command.get("still_seconds") {
            seconds.as_u64().context("Invalid snapshot interval")?
        } else {
            camera::still_seconds(current)
        };
        camera::validate_still_seconds(interval)?;
        let source_changed = current["stream_url"] != url.as_str();
        if !source_changed
            && current["title"] == title
            && camera::still_seconds(current) == interval
        {
            return Ok(());
        }
        let item = self
            .library
            .matching_items_mut(|item| item["key"] == key && live(item))
            .next()
            .unwrap();
        item["title"] = json!(title);
        item["still_seconds"] = json!(interval);
        if source_changed {
            item["channel"] = json!(url.scheme().to_ascii_uppercase());
            item["stream_url"] = Value::String(url.into());
        }
        effects.dirty = true;
        effects.plan = self.armed;
        if self.library.current.as_deref() == Some(key) && source_changed {
            if self.play {
                self.reset_status(self.library.index(), true);
                effects.restart = true;
            } else {
                self.armed = false;
                self.reset_status(self.library.index(), false);
            }
        }
        Ok(())
    }

    pub(super) fn play_command(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let list = selector(command)?;
        let key = optional(command, "key")?;
        let restart = flag(command, "restart")?;
        let items = self.library.items_view(list)?;
        let index = if let Some(key) = key {
            let index = find(items, key)?;
            ensure!(available(&items[index]), "Entry is unavailable");
            Some(index)
        } else {
            preferred_index(items, self.library.list_cursor(list))
        };
        if index.is_none() && self.library.is_active(list) && command["op"] == "playlist_play" {
            return Ok(());
        }
        self.select_in(list, index, restart, effects)?;
        effects.playback_activity = self.play;
        Ok(())
    }

    pub(super) fn step(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let op = text(command, "op");
        let current = self.library.index();
        let osd = command["_osd_wrap"] == true;
        let (next, advance) = if op == "next" {
            self.next_index(current, false, osd)
                .context("There are no more playable entries in the queue")?
        } else {
            let Some(index) = previous_index(&self.library, current, osd) else {
                return Ok(());
            };
            (index, Advance::Next)
        };
        if current == Some(next) {
            return Ok(());
        }
        effects.dirty |= self.remember();
        let next = self.advance_index(next, advance, false, effects);
        self.select(Some(next), true, true, false, effects);
        effects.playback_activity = true;
        Ok(())
    }

    fn kodi_playlist(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let playlist = required(command, "playlist")?;
        ensure!(
            playlist == self.library.active_playlist
                && command["revision"].as_u64() == Some(self.revision),
            "List changed. Try again."
        );
        match required(command, "action")? {
            "add" => {
                let urls = command["urls"]
                    .as_array()
                    .filter(|urls| !urls.is_empty() && urls.len() <= 8)
                    .context("Supply up to 8 links")?;
                let before = optional(command, "before")?;
                let at = before
                    .map(|key| find(&self.library.queue, key))
                    .transpose()?
                    .unwrap_or(self.library.queue.len());
                self.library.check_capacity(0, urls.len())?;
                let mut clips = Vec::with_capacity(urls.len());
                for url in urls {
                    let url = url.as_str().context("Invalid link")?;
                    let link = parse_link(url, url.contains("/playlist?"))?;
                    if link.list {
                        ensure!(
                            urls.len() == 1 && before.is_none(),
                            "Append playlist links one at a time"
                        );
                        return self.start_import(
                            &json!({"op":"add","target":"queue","position":"end","play":false}),
                            &link.id,
                            false,
                            true,
                            effects,
                        );
                    }
                    clips.push(self.youtube_entry(&link.id, link.start));
                }
                self.enqueue(
                    Intent {
                        playlist: "",
                        at,
                        play: false,
                    },
                    clips,
                    effects,
                )?;
            }
            "swap" => {
                let first = find(&self.library.queue, required(command, "first")?)?;
                let second = find(&self.library.queue, required(command, "second")?)?;
                if first != second {
                    self.library.queue.swap(first, second);
                    effects.dirty = true;
                    effects.plan = true;
                }
            }
            "open" => {
                let target = required(command, "target")?;
                let key = required(command, "key")?;
                let restart = flag(command, "restart")?;
                let shuffle = flag(command, "shuffle")?;
                let repeat = optional(command, "repeat")?;
                ensure!(
                    repeat.is_none_or(|value| matches!(value, "off" | "all" | "one")),
                    "Invalid repeat mode"
                );
                let items = self.library.items_view(target)?;
                ensure!(available(&items[find(items, key)?]), "Entry is unavailable");
                self.play_command(
                    &json!({"op":"playlist_play","playlist":target,"key":key,"restart":restart}),
                    effects,
                )?;
                if let Some(repeat) = repeat {
                    self.playlist_options(
                        &json!({"op":"playlist_options","repeat":repeat}),
                        effects,
                    )?;
                }
                if shuffle {
                    self.shuffle_playlist("", effects)?;
                }
            }
            "remove" => self.transfer(
                &json!({"op":"remove","key":required(command,"key")?}),
                effects,
            )?,
            "clear" => self.clear_playlist("", effects)?,
            "shuffle" => self.shuffle_playlist("", effects)?,
            "repeat" => {
                let repeat = optional(command, "mode")?.unwrap_or_else(|| match self.repeat() {
                    "off" => "one",
                    "one" => "all",
                    _ => "off",
                });
                self.playlist_options(&json!({"op":"repeat","repeat":repeat}), effects)?;
            }
            _ => bail!("Unknown playlist action"),
        }
        Ok(())
    }
}

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::{
    Controller, media,
    remote::{Focus, vertical},
};
use crate::library::{Library, set_resume, shuffle_items, text};

const QUEUE_NAME: &str = "Queue";

fn tv_playlist_index(lib: &Library, key: &str) -> Option<usize> {
    if key.is_empty() {
        Some(0)
    } else {
        lib.playlists
            .iter()
            .position(|list| list.key == key)
            .map(|index| index + 1)
    }
}

fn visible_index(lib: &Library, key: &str) -> usize {
    // Deletion can change which row occupies a slot; never use the slot as
    // identity. Show the active row if the focused playlist disappeared.
    tv_playlist_index(lib, key)
        .or_else(|| tv_playlist_index(lib, &lib.active_playlist))
        .unwrap_or(0)
}

pub(super) fn tv_playlist_step(lib: &Library, key: &mut String, down: bool) {
    match vertical(visible_index(lib, key), lib.playlists.len() + 1, down) {
        0 => key.clear(),
        index => lib.playlists[index - 1].key.as_str().clone_into(key),
    }
}

fn playable(items: &[Value]) -> bool {
    items.iter().any(|item| !media::unavailable(item))
}

fn playlist_entry<'a>(items: &'a [Value], preferred: Option<&str>) -> Option<&'a Value> {
    let available = || items.iter().filter(|item| !media::unavailable(item));
    preferred
        .and_then(|key| available().find(|item| item["key"] == key))
        .or_else(|| available().next())
}

fn tv_playlist_items<'a>(lib: &'a Library, key: &str) -> Option<&'a [Value]> {
    if key == lib.active_playlist {
        return None;
    }
    let selector = if key.is_empty() { "standalone" } else { key };
    lib.items_view(selector).ok()
}

pub(super) fn tv_playlist_entry<'a>(lib: &'a Library, key: &str) -> Option<&'a Value> {
    let saved = lib.playback.get(key).and_then(|p| p.current.as_deref());
    playlist_entry(tv_playlist_items(lib, key)?, saved)
}

pub(super) fn tv_playlist_action(lib: &Library, key: &str) -> Option<Value> {
    playable(tv_playlist_items(lib, key)?).then(|| json!({"op":"playlist_play", "playlist":key}))
}

pub(super) fn tv_playlist_view(lib: &Library, focus: &Focus, tv: &mut Value) {
    let active_list = lib
        .playlists
        .iter()
        .find(|list| list.key == lib.active_playlist);
    tv["playlist_name"] = json!(active_list.map_or(QUEUE_NAME, |list| &list.name));
    tv["playlist_is_queue"] = json!(active_list.is_none());
    let Focus::Playlists(key) = focus else {
        return;
    };
    tv["playlist_focus"] = json!(visible_index(lib, key));
    let row = |name: &str, is_queue: bool, active: bool, items: &[Value]| json!({"name":name, "is_queue":is_queue, "count":items.len(), "active":active, "playable":playable(items)});
    let active_queue = lib.active_playlist.is_empty();
    let mut rows = Vec::with_capacity(lib.playlists.len() + 1);
    rows.push(row(
        QUEUE_NAME,
        true,
        active_queue,
        if active_queue {
            &lib.queue
        } else {
            &lib.standalone
        },
    ));
    rows.extend(lib.playlists.iter().map(|list| {
        let active = list.key == lib.active_playlist;
        row(
            &list.name,
            false,
            active,
            if active { &lib.queue } else { &list.items },
        )
    }));
    tv["playlists"] = Value::Array(rows);
}

impl Controller {
    pub(super) fn remember_position(&mut self) {
        let Some(index) = self.lib.index() else {
            return;
        };
        let position = self.position();
        if set_resume(&mut self.lib.queue[index], position) {
            self.dirty_lib = true;
        }
        if self
            .lib
            .playback
            .get(&self.lib.active_playlist)
            .and_then(|p| p.current.as_ref())
            != self.lib.current.as_ref()
        {
            let current = self.lib.current.clone();
            self.lib.active_playback_mut().current = current;
            self.dirty_lib = true;
        }
    }

    pub(super) fn reset_position(&mut self, command: &Value) -> Result<()> {
        let selector = command["playlist"]
            .as_str()
            .filter(|key| !key.is_empty())
            .context("Choose a playlist")?;
        let key = clip_key(command)?.context("Choose a clip")?;
        self.dirty_lib |= self.lib.reset_position(selector, key)?;
        Ok(())
    }

    pub(super) async fn playlist_command(&mut self, command: &Value) -> Result<Value> {
        // Item edits use an omitted selector (or "") for the live queue. In
        // playback settings an explicitly empty key denotes standalone, just
        // as in the playback map; an omitted field still means the live queue.
        let selector = match &command["playlist"] {
            Value::Null => "",
            Value::String(key) if key.is_empty() => "standalone",
            Value::String(key) => key,
            _ => bail!("Invalid playlist key"),
        };
        let op = text(command, "op");
        if op == "playlist_play" {
            let key = clip_key(command)?;
            self.validate_playlist_play(selector, key)?;
            self.prepare_playlist_switch(selector).await?;
            let switched = self.lib.playlist_key(selector) != self.lib.active_playlist;
            let result = self
                .play_prepared_playlist(selector, key, command["restart"] == true)
                .await;
            if switched {
                self.structural();
            }
            result?;
            return Ok(json!({}));
        }

        self.lib.items_view(selector)?;
        match op {
            "shuffle" => {
                let first = if self.lib.playlist_key(selector) == self.lib.active_playlist {
                    self.lib.current.clone()
                } else {
                    None
                };
                if self.shuffle_playlist(selector, first.as_deref()) {
                    self.structural();
                }
            }
            "playlist_options" => {
                let repeat = command
                    .get("repeat")
                    .map(|v| {
                        v.as_str()
                            .filter(|s| matches!(*s, "off" | "one" | "all"))
                            .context("Invalid repeat mode")
                    })
                    .transpose()?;
                let limit = command
                    .get("repeat_limit")
                    .map(|v| {
                        v.as_u64()
                            .filter(|n| u32::try_from(*n).is_ok())
                            .context("Invalid repeat limit")
                    })
                    .transpose()?;
                let reshuffle = command
                    .get("reshuffle")
                    .map(|v| v.as_bool().context("Invalid reshuffle option"))
                    .transpose()?;
                self.update_playlist_options(selector, repeat, limit, reshuffle);
            }
            "reset_plays" => {
                let items = self.lib.items(selector)?;
                let selected = match clip_key(command)? {
                    Some(key) => std::slice::from_mut(
                        items
                            .iter_mut()
                            .find(|item| item["key"] == key)
                            .context("Entry missing")?,
                    ),
                    None => items.as_mut_slice(),
                };
                for item in selected {
                    if item["plays"].as_u64().unwrap_or_default() != 0 {
                        item["plays"] = json!(0);
                        self.dirty_lib = true;
                    }
                }
            }
            _ => bail!("Unknown command"),
        }
        Ok(json!({}))
    }

    pub(super) fn shuffle_playlist(&mut self, selector: &str, first: Option<&str>) -> bool {
        if self
            .lib
            .items_view(selector)
            .expect("validated playlist")
            .len()
            < 2
        {
            return false;
        }
        if let Some(playback) = self.lib.playback_for_mut(selector) {
            playback.repeats = 0;
        }
        shuffle_items(self.lib.items(selector).expect("validated playlist"), first);
        true
    }

    pub(super) fn update_playlist_options(
        &mut self,
        selector: &str,
        repeat: Option<&str>,
        limit: Option<u64>,
        reshuffle: Option<bool>,
    ) {
        let playlist = self.lib.playlist_key(selector);
        let active = playlist == self.lib.active_playlist;
        let current = self.lib.playback.get(playlist);
        let repeat = repeat.filter(|&value| value != current.map_or("off", |p| &p.repeat));
        let limit = limit.filter(|&value| value != current.map_or(0, |p| p.repeat_limit));
        let reshuffle = reshuffle.filter(|&value| value != current.is_some_and(|p| p.reshuffle));
        if repeat.is_some() || limit.is_some() || reshuffle.is_some() {
            let playback = self.lib.playback.entry(playlist.to_owned()).or_default();
            if let Some(repeat) = repeat {
                playback.repeat = repeat.to_owned();
                playback.repeats = 0;
            }
            if let Some(limit) = limit {
                playback.repeat_limit = limit;
                playback.repeats = 0;
            }
            if let Some(reshuffle) = reshuffle {
                playback.reshuffle = reshuffle;
            }
            if active {
                self.prefetch = None;
                self.prefetch_attempted = false;
            }
            self.dirty_lib = true;
        }
    }

    pub(super) fn validate_playlist_play(&self, selector: &str, key: Option<&str>) -> Result<()> {
        let items = self.lib.items_view(selector)?;
        if let Some(key) = key {
            let item = items
                .iter()
                .find(|item| item["key"] == key)
                .context("Entry missing")?;
            ensure!(!media::unavailable(item), "Entry is unavailable");
        }
        Ok(())
    }

    pub(super) async fn prepare_playlist_switch(&mut self, selector: &str) -> Result<()> {
        if self.lib.playlist_key(selector) != self.lib.active_playlist
            && self.soundtrack.has_playlist()
        {
            self.stop_slides().await?;
        }
        Ok(())
    }

    pub(super) async fn play_prepared_playlist(
        &mut self,
        selector: &str,
        key: Option<&str>,
        restart: bool,
    ) -> Result<()> {
        if self.lib.playlist_key(selector) == self.lib.active_playlist {
            if self.lib.queue.is_empty() {
                return Ok(());
            }
            return self.play(&json!({"key":key,"restart":restart})).await;
        }
        self.remember_position();
        self.set_wake(None);
        self.disarm_import_autoplay();
        self.lib.switch_playlist(if selector == "standalone" {
            ""
        } else {
            selector
        })?;

        let saved = self.lib.current.take();
        let item = playlist_entry(&self.lib.queue, key.or(saved.as_deref()));
        if let Some(item) = item {
            let key = text(item, "key").to_owned();
            let position = restart.then_some(0.);
            if let Some(playback) = self.lib.playback.get_mut(&self.lib.active_playlist)
                && playback.repeat == "one"
                && (restart || saved.as_deref() != Some(key.as_str()))
            {
                playback.repeats = 0;
            }
            self.select(key, position, false).await
        } else {
            if let Some(playback) = self.lib.playback.get_mut(&self.lib.active_playlist) {
                playback.current = None;
                playback.repeats = 0;
            }
            self.select_none().await
        }
    }
}

fn clip_key(command: &Value) -> Result<Option<&str>> {
    match &command["key"] {
        Value::Null => Ok(None),
        Value::String(key) if !key.is_empty() => Ok(Some(key)),
        _ => bail!("Invalid entry key"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Playlist;

    #[test]
    fn playlist_highlight_prefers_the_saved_clip_and_only_falls_back_to_playable_entries() {
        let mut lib = Library {
            active_playlist: "playing".into(),
            queue: vec![json!({"key":"active-clip"})].into(),
            standalone: vec![
                json!({"key":"private","status":"private"}),
                json!({"key":"first"}),
                json!({"key":"resume"}),
            ]
            .into(),
            ..Library::default()
        };
        lib.playback.entry(String::new()).or_default().current = Some("resume".into());
        assert_eq!(tv_playlist_entry(&lib, "").unwrap()["key"], "resume");
        assert!(tv_playlist_entry(&lib, "playing").is_none());
        lib.standalone[2]["status"] = json!("deleted");
        assert_eq!(tv_playlist_entry(&lib, "").unwrap()["key"], "first");
        lib.standalone.remove(1);
        assert!(tv_playlist_entry(&lib, "").is_none());
    }

    #[test]
    fn tv_playlist_picker_summarizes_the_actual_lists_only_while_open() {
        let lib = Library {
            queue: vec![json!({"key":"current", "title":"A clip"})].into(),
            active_playlist: "playing".into(),
            standalone: vec![json!({"key":"private","status":"private"})].into(),
            playlists: vec![
                Playlist {
                    key: "playing".into(),
                    name: "Playing".into(),
                    items: Default::default(),
                },
                Playlist {
                    key: "empty".into(),
                    name: "Empty".into(),
                    items: Default::default(),
                },
            ],
            ..Library::default()
        };
        let mut tv = json!({});
        tv_playlist_view(&lib, &Focus::default(), &mut tv);
        assert_eq!(
            tv,
            json!({"playlist_name":"Playing", "playlist_is_queue":false})
        );

        tv_playlist_view(&lib, &Focus::Playlists("empty".into()), &mut tv);
        assert_eq!(
            tv,
            json!({"playlist_name":"Playing", "playlist_is_queue":false, "playlist_focus":2, "playlists":[
                {"name":"Queue", "is_queue":true, "count":1, "active":false, "playable":false},
                {"name":"Playing", "is_queue":false, "count":1, "active":true, "playable":true},
                {"name":"Empty", "is_queue":false, "count":0, "active":false, "playable":false}
            ]})
        );
        for key in ["", "empty", "playing"] {
            assert!(tv_playlist_action(&lib, key).is_none());
        }
    }

    #[test]
    fn tv_playlist_selection_follows_the_key_and_never_plays_a_replacement_row() {
        let mut lib = Library {
            playlists: vec![
                Playlist {
                    key: "first".into(),
                    name: "First".into(),
                    items: vec![json!({"key":"first-clip"})].into(),
                },
                Playlist {
                    key: "second".into(),
                    name: "Second".into(),
                    items: vec![json!({"key":"second-clip"})].into(),
                },
            ],
            ..Library::default()
        };
        let mut selected = lib.active_playlist.clone();
        tv_playlist_step(&lib, &mut selected, false);
        assert_eq!(selected, "second");
        lib.playlists[1].name = "Renamed".into();
        lib.playlists.swap(0, 1);
        let mut tv = json!({});
        tv_playlist_view(&lib, &Focus::Playlists(selected.clone()), &mut tv);
        assert_eq!(tv["playlist_focus"], 1);
        assert_eq!(tv["playlists"][1]["name"], "Renamed");
        assert_eq!(
            tv_playlist_action(&lib, &selected),
            Some(json!({"op":"playlist_play", "playlist":"second"}))
        );

        lib.playlists.remove(0);
        tv_playlist_view(&lib, &Focus::Playlists(selected.clone()), &mut tv);
        assert_eq!(tv["playlist_focus"], 0);
        assert!(tv_playlist_action(&lib, &selected).is_none());
        tv_playlist_step(&lib, &mut selected, true);
        assert_eq!(selected, "first");
        tv_playlist_step(&lib, &mut selected, true);
        assert_eq!(selected, "");
    }

    #[test]
    fn tv_playlist_picker_wraps_a_queue_only_list_and_can_resume_standalone() {
        let mut lib = Library::default();
        let mut selected = String::new();
        for down in [true, false] {
            tv_playlist_step(&lib, &mut selected, down);
            assert_eq!(selected, "");
        }
        let mut tv = json!({});
        tv_playlist_view(&lib, &Focus::Playlists(selected.clone()), &mut tv);
        assert_eq!(
            tv,
            json!({"playlist_name":"Queue", "playlist_is_queue":true, "playlist_focus":0, "playlists":[
                {"name":"Queue", "is_queue":true, "count":0, "active":true, "playable":false}
            ]})
        );

        lib.queue.push(json!({"key":"standalone-clip"}));
        let list = lib.add_list("Saved", vec![]).unwrap();
        lib.switch_playlist(&list).unwrap();
        assert_eq!(
            tv_playlist_action(&lib, &selected),
            Some(json!({"op":"playlist_play","playlist":""}))
        );
    }
}

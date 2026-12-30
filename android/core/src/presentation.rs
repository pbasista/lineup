//! A slideshow owns the display, not the queue. Its music temporarily uses the
//! audio output; a family video with sound suspends rather than stops the music.
use crate::{photos::Photos, queue::Queue};
use anyhow::{Result, ensure};
use serde_json::{Value, json};

struct Bookmark {
    playlist: String,
    key: Option<String>,
    playing: bool,
    armed: bool,
}

#[derive(Default)]
pub(super) struct Presentation {
    active: bool,
    held: bool,
    music: bool,
    bookmark: Option<Bookmark>,
}

impl Presentation {
    pub fn command(
        &mut self,
        photos: &mut Photos,
        queue: &mut Queue,
        command: Value,
    ) -> Result<Value> {
        let op = command["op"].as_str().unwrap_or_default();
        let starting = op == "photo_start";
        let stop_music = op == "photo" && command["action"] == "stop_music";
        let previous = if starting {
            if let Some(key) = command["show"]["music"].as_str().filter(|s| !s.is_empty()) {
                let state = queue.state();
                ensure!(
                    state["playlists"]
                        .as_array()
                        .is_some_and(|lists| lists.iter().any(|p| p["key"] == key
                            && p["items"].as_array().is_some_and(|a| !a.is_empty()))),
                    "The associated music playlist is missing or empty"
                );
                let plan = queue.plan(false);
                Some(Bookmark {
                    playlist: state["active_playlist"].as_str().unwrap_or_default().into(),
                    key: state["current"].as_str().map(str::to_owned),
                    playing: plan["play"] == true,
                    armed: plan["current"].is_object(),
                })
            } else {
                None
            }
        } else {
            None
        };
        let native = photos
            .handle(command)
            .ok_or_else(|| anyhow::anyhow!("Unknown photo control"))??;
        let mut effects = if stop_music {
            if let Some(old) = &mut self.bookmark {
                old.armed = false;
                old.playing = false;
            }
            queue.apply(json!({"op":"stop"}))?
        } else if let Some(previous) = previous
            && let Some(key) = photos.soundtrack()
        {
            let effects = queue.apply(json!({"op":"play","playlist":key}))?;
            self.bookmark.get_or_insert(previous);
            effects
        } else {
            json!({})
        };
        if starting {
            effects["playbackActivity"] = json!(true);
        }
        if let Some(native) = native {
            effects["photo"] = native;
        }
        self.sync(photos, queue, &mut effects, true)?;
        Ok(effects)
    }

    pub fn video(
        &mut self,
        photos: &mut Photos,
        queue: &mut Queue,
        command: &Value,
    ) -> Result<Value> {
        let asset = &command["asset"];
        let (album, id) = (&asset["album"], &asset["id"]);
        let backend = photos.backend();
        let scope = backend.scope();
        ensure!(
            command["epoch"].as_u64() == Some(backend.epoch())
                && backend.permits(&scope, album.as_str().unwrap_or_default()),
            "Immich access changed; reopen the album"
        );
        let item = json!({"provider":"immich","album":album,"id":id,"scope":scope,"title":asset["title"],"channel":"Immich","duration":asset["duration"],"start":0,"status":"queued","thumbnail":format!("/api/photos/image/{}/{}",album.as_str().unwrap_or_default(),id.as_str().unwrap_or_default())});
        let mut effects = queue.enqueue_prepared(command, vec![item])?;
        if command["enqueue"] != true && photos.active() {
            self.bookmark = None;
            if let Some(native) = photos.stop() {
                effects["photo"] = native;
            }
        }
        self.sync(photos, queue, &mut effects, true)?;
        Ok(effects)
    }

    pub fn sync(
        &mut self,
        photos: &Photos,
        queue: &mut Queue,
        effects: &mut Value,
        changed: bool,
    ) -> Result<()> {
        let active = photos.active();
        if effects["photo"].is_object() {
            effects["photo"]["light"] = json!(queue.settings()["tv_theme"] == "light");
            effects["photo"]["correct_white_point"] =
                queue.settings()["correct_white_point"].clone();
        }
        let held = active && (photos.audible_clip() || photos.paused());
        if self.active
            && !active
            && let Some(old) = self.bookmark.take()
        {
            // A playlist may have been deleted from another controller during the show.
            let restored = queue.apply(json!({"op":"play","playlist":old.playlist,"key":old.key}));
            if restored.is_err() || !old.armed {
                queue.apply(json!({"op":"stop"}))?;
            } else if !old.playing {
                queue.apply(json!({"op":"pause"}))?;
            }
            effects["dirty"] = json!(true);
        }
        let gate_changed = self.active != active || self.held != held;
        let transport = effects["transport"]["op"].as_str().unwrap_or_default();
        if gate_changed || (active && matches!(transport, "stop" | "toggle" | "pause" | "resume")) {
            effects["plan"] = queue.plan(false);
            if active {
                effects.as_object_mut().unwrap().remove("transport");
            }
        }
        self.active = active;
        self.held = held;
        if effects["plan"].is_object() {
            self.music = active && effects["plan"]["current"].is_object();
            if active {
                effects["plan"]["mode"] = json!("audio");
                if held {
                    effects["plan"]["play"] = json!(false);
                }
            }
        }
        if changed || gate_changed || effects["plan"].is_object() {
            let mut view = photos.view();
            view["music_active"] = json!(self.music);
            if effects["plan"].is_object() {
                effects["plan"]["presentation"] = view.clone();
            } else if changed {
                effects["presentation"] = view.clone();
            }
            let extra = queue.extras_mut();
            extra.insert("presentation".into(), view);
            extra.insert("immich".into(), photos.backend().status());
        }
        Ok(())
    }
}

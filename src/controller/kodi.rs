use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Controller;
use crate::library::Library;

pub(crate) const MAX_KODI_ADD: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct KodiPlaylistEdit {
    pub(crate) active: String,
    pub(crate) revision: u64,
    pub(crate) edit: KodiEdit,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KodiEdit {
    Add {
        urls: Vec<String>,
        position: KodiPosition,
    },
    Swap {
        first: String,
        second: String,
    },
    Open {
        playlist: String,
        key: String,
        restart: bool,
        shuffle: bool,
        repeat: Option<KodiRepeat>,
    },
    Remove {
        key: String,
    },
    Clear,
    Shuffle,
    // None asks to cycle the live mode, not the mode in the HTTP snapshot.
    Repeat {
        mode: Option<KodiRepeat>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KodiPosition {
    Append,
    Insert { before: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KodiRepeat {
    Off,
    One,
    All,
}

impl KodiRepeat {
    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::One => "one",
            Self::All => "all",
        }
    }
}

impl KodiPlaylistEdit {
    fn validate(&self, lib: &Library) -> Result<()> {
        ensure!(
            self.revision == lib.revision && self.active == lib.active_playlist,
            "Playlist changed. Try again on the current playlist."
        );
        Ok(())
    }
}

fn selector(playlist: &str) -> &str {
    if playlist.is_empty() {
        "standalone"
    } else {
        playlist
    }
}

fn clip_index(items: &[Value], key: &str) -> Result<usize> {
    items
        .iter()
        .position(|item| item["key"] == key)
        .context("Entry missing")
}

impl Controller {
    // The server constructs these transactions after Kodi-specific access and
    // parameter checks. The browser command deserializer has no such variant.
    pub(super) async fn kodi_playlist(&mut self, request: KodiPlaylistEdit) -> Result<Value> {
        request.validate(&self.lib)?;
        let active = request.active;
        let playlist = selector(&active);
        let mut transport = Ok(());
        let (before, mut result) = match request.edit {
            KodiEdit::Add { urls, position } => {
                let plan = self.prepare_kodi_add(urls, position)?;
                self.note_interaction(Instant::now());
                let before = self.capture_kodi_add();
                let (result, playback) = self.commit_kodi_add(plan).await;
                transport = playback;
                (Some(before), result)
            }
            KodiEdit::Swap { first, second } => {
                let a = clip_index(&self.lib.queue, &first)?;
                let b = clip_index(&self.lib.queue, &second)?;
                self.note_interaction(Instant::now());
                if a == b {
                    return Ok(json!({}));
                }
                let (first, second) = if a < b {
                    (first, second)
                } else {
                    (second, first)
                };
                let before = self.capture_kodi_swap(first, second);
                self.lib.queue.swap(a, b);
                self.structural();
                (Some(before), json!({}))
            }
            KodiEdit::Open {
                playlist,
                key,
                restart,
                shuffle,
                repeat,
            } => {
                let target = selector(&playlist);
                self.validate_playlist_play(target, Some(&key))?;
                self.note_interaction(Instant::now());
                let before = self.capture_kodi_open(&playlist, shuffle);
                let was_active = playlist == active;
                let prior_key = self.lib.current.clone();
                let prior_transport = (self.phase, self.paused, self.position());
                self.prepare_playlist_switch(target).await?;
                self.cancel_channel_preview();
                transport = self
                    .play_prepared_playlist(target, Some(&key), restart)
                    .await;
                // A failed send can follow a committed selection. If so, finish
                // and journal the whole edit, rather than losing part of it.
                if transport.is_err()
                    && was_active
                    && self.lib.current == prior_key
                    && (self.phase, self.paused, self.position()) == prior_transport
                {
                    return transport.map(|()| json!({}));
                }
                self.update_playlist_options(target, repeat.map(KodiRepeat::as_str), None, None);
                let shuffled = shuffle
                    && self.shuffle_playlist(
                        target,
                        was_active.then_some(prior_key.as_deref()).flatten(),
                    );
                if shuffled || !was_active {
                    self.structural();
                }
                (Some(before), json!({}))
            }
            edit => {
                let command = match edit {
                    KodiEdit::Remove { key } => {
                        clip_index(&self.lib.queue, &key)?;
                        json!({"op":"remove","key":key,"playlist":playlist})
                    }
                    KodiEdit::Clear => json!({"op":"clear","playlist":playlist}),
                    KodiEdit::Shuffle => json!({"op":"shuffle","playlist":playlist}),
                    KodiEdit::Repeat { mode } => {
                        let repeat = mode.unwrap_or_else(|| {
                            match self.lib.playback.get(&active).map(|p| p.repeat.as_str()) {
                                Some("one") => KodiRepeat::All,
                                Some("all") => KodiRepeat::Off,
                                _ => KodiRepeat::One,
                            }
                        });
                        json!({"op":"playlist_options","playlist":playlist,"repeat":repeat.as_str()})
                    }
                    _ => unreachable!(),
                };
                self.note_interaction(Instant::now());
                if matches!(command["op"].as_str(), Some("clear" | "remove")) {
                    self.remember_position();
                }
                let before = self.recordable(&command);
                let result = self.execute(&command).await?;
                (before, result)
            }
        };
        if let Some(token) = self.finish_history(before, "Kodi", &result) {
            result["undo_token"] = json!(token);
        }
        transport?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_requires_the_observed_playlist_and_revision() {
        let mut lib = Library::default();
        let request = KodiPlaylistEdit {
            active: String::new(),
            revision: 0,
            edit: KodiEdit::Clear,
        };
        let saved = lib.add_list("Saved", vec![]).unwrap();
        assert!(request.validate(&lib).is_ok());
        lib.switch_playlist(&saved).unwrap();
        assert!(request.validate(&lib).is_err());
        lib.switch_playlist("").unwrap();
        lib.revision += 1;
        assert!(request.validate(&lib).is_err());
    }
}

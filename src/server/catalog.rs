//! Read-only projection of the Queue and saved playlists for LAN remotes.
use serde_json::Value;

use super::valid_key;
use crate::{
    library::{text, youtube},
    snapshot::Snapshot,
};

pub(super) fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn public_clip(item: &Value) -> bool {
    youtube(item)
        && valid_key(text(item, "key"))
        && !matches!(text(item, "status"), "private" | "deleted" | "unavailable")
}

pub(super) fn saved_key(key: &str) -> bool {
    key != "standalone" && valid_key(key)
}

#[derive(Clone, Copy)]
pub(super) struct Playlist<'a> {
    pub key: &'a str,
    pub name: &'a str,
    pub items: &'a [Value],
}

impl<'a> Playlist<'a> {
    // The empty key always means Queue. The active list's authoritative
    // contents are in `queue`, even when it is a named playlist.
    pub fn queue(state: &'a Snapshot) -> Self {
        Self {
            key: "",
            name: "Queue",
            items: items(
                &state[if state.active_playlist().is_empty() {
                    "queue"
                } else {
                    "standalone"
                }],
            ),
        }
    }

    pub fn resume(self, state: &Snapshot, playable: fn(&Value) -> bool) -> Option<&'a Value> {
        let current = if self.key == state.active_playlist() {
            state["current"].as_str()
        } else {
            state["playback"][self.key]["current"].as_str()
        };
        let mut clips = self.items.iter().filter(|item| playable(item));
        let first = clips.next()?;
        match current {
            Some(key) if first["key"] != key => {
                Some(clips.find(|item| item["key"] == key).unwrap_or(first))
            }
            _ => Some(first),
        }
    }
}

pub(super) fn saved_playlists(state: &Snapshot) -> impl Iterator<Item = Playlist<'_>> {
    let active = state.active_playlist();
    state.saved_playlists().filter_map(move |list| {
        saved_key(&list.key).then(|| Playlist {
            key: &list.key,
            name: &list.name,
            items: if list.key == active {
                items(state.queue())
            } else {
                list.items()
            },
        })
    })
}

pub(super) fn playlists(state: &Snapshot) -> impl Iterator<Item = Playlist<'_>> {
    std::iter::once(Playlist::queue(state)).chain(saved_playlists(state))
}

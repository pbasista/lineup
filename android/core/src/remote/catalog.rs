use serde_json::Value;

use super::backend::{Snapshot, text, valid_key, youtube};

pub(super) fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn public_clip(item: &Value) -> bool {
    youtube(item)
        && valid_key(text(item, "key"))
        && !matches!(text(item, "status"), "private" | "deleted" | "unavailable")
}

#[derive(Clone, Copy)]
pub(super) struct Playlist<'a> {
    pub key: &'a str,
    pub name: &'a str,
    pub items: &'a [Value],
}

impl<'a> Playlist<'a> {
    pub fn resume(self, state: &Snapshot, playable: fn(&Value) -> bool) -> Option<&'a Value> {
        let current = if self.key == state.active_playlist() {
            state["current"].as_str()
        } else {
            state["playback"][self.key]["current"].as_str()
        };
        let mut clips = self.items.iter().filter(|item| playable(item));
        let first = clips.next()?;
        Some(match current {
            Some(key) if first["key"] != key => {
                clips.find(|item| item["key"] == key).unwrap_or(first)
            }
            _ => first,
        })
    }
}

pub(super) fn playlists(state: &Snapshot) -> impl Iterator<Item = Playlist<'_>> {
    items(state.playlists()).iter().filter_map(move |list| {
        let key = text(list, "key");
        valid_key(key).then(|| Playlist {
            key,
            name: text(list, "name"),
            items: if key == state.active_playlist() {
                items(state.queue())
            } else {
                items(&list["items"])
            },
        })
    })
}

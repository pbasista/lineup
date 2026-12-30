use serde_json::Value;

use super::{Activity, Actor, valid_key};
use crate::{library::text, snapshot::Snapshot};

#[path = "../shared/activity.rs"]
mod labels;
pub(super) use labels::Action;
use labels::{clips, playlist_label};

fn playlist_title<'a>(snapshot: &'a Snapshot, key: &str) -> Option<&'a str> {
    snapshot
        .saved_playlists()
        .find(|playlist| playlist.key == key)
        .map(|playlist| playlist.name.as_str())
}

impl Activity {
    pub(crate) fn tv(&self, text: &str) {
        self.record(Actor::Tv, text.to_owned().into(), false, None);
    }

    pub(crate) fn tv_power_failed(&self, message: &'static str) {
        self.record(Actor::Tv, message.into(), true, None);
    }

    pub(crate) fn tv_action(&self, command: &Value, result: Option<&Value>) {
        if let Some(action) = Action::new(command, &Snapshot::default()) {
            self.record(
                Actor::Tv,
                action.text,
                result.is_none(),
                result.and_then(|r| r.get("undo_token")),
            );
        }
    }
}

impl Action {
    pub(super) fn kodi_playlist(
        request: &crate::controller::KodiPlaylistEdit,
        snapshot: &crate::snapshot::Snapshot,
    ) -> Self {
        use crate::controller::{KodiEdit, KodiPosition};
        let list = |key: &str| playlist_label(snapshot, key);
        Self::plain(match &request.edit {
            KodiEdit::Add {
                position: KodiPosition::Append,
                ..
            } => format!("Add media to {}", list(&request.active)),
            KodiEdit::Add {
                urls,
                position: KodiPosition::Insert { .. },
            } => format!(
                "Insert {} in {}",
                clips(urls.len() as u64),
                list(&request.active)
            ),
            KodiEdit::Swap { .. } => format!("Reorder {}", list(&request.active)),
            KodiEdit::Open { playlist, .. } => format!("Play {}", list(playlist)),
            KodiEdit::Remove { .. } => format!("Remove clip from {}", list(&request.active)),
            KodiEdit::Clear => format!("Clear {}", list(&request.active)),
            KodiEdit::Shuffle => format!("Shuffle {}", list(&request.active)),
            KodiEdit::Repeat { .. } => {
                format!("Change playback rules for {}", list(&request.active))
            }
        })
    }
}

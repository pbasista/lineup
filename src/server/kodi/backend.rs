use std::sync::{Arc, Mutex};

use axum::{
    http::Method,
    response::{IntoResponse, Response},
};
use serde_json::Value;

pub(in crate::server) use super::super::{
    ApiError, Budget, KodiMusicSelection, RemoteLink, Snapshots, TvPowerAction, WebState,
    catalog::{self, Playlist},
    remote_command, remote_kodi_playlist, single_header, valid_key,
};
pub(in crate::server) use crate::{
    controller::{KodiEdit, KodiPlaylistEdit, KodiPosition, KodiRepeat, MAX_KODI_ADD},
    library::{live_playback, number, text, youtube},
    snapshot::Snapshot,
    source::preferred_subtitle,
};

pub(in crate::server) type Published = Arc<Snapshot>;
pub(in crate::server) const POWER_CONTROL: bool = true;

pub(in crate::server) fn snapshot(web: &WebState) -> Published {
    web.snapshot()
}

pub(in crate::server) fn observe(web: &WebState) -> Snapshots {
    web.snapshots.clone()
}

pub(in crate::server) fn listener_closed(_: &WebState) -> std::future::Pending<()> {
    std::future::pending()
}

pub(in crate::server) fn queue(state: &Snapshot) -> &Value {
    state.queue()
}

pub(in crate::server) fn same_tracks(old: &Snapshot, new: &Snapshot) -> bool {
    old.same_field(new, "tracks")
}

pub(in crate::server) fn playlist_name_used(state: &Snapshot, name: &str) -> bool {
    state.saved_playlists().any(|list| list.name == name)
}

pub(in crate::server) fn music(web: &WebState) -> &Mutex<Option<KodiMusicSelection>> {
    &web.kodi_music
}

pub(in crate::server) async fn screen(web: &WebState, method: Method) -> Response {
    super::super::remote_screen(web, super::super::Grab::default(), method)
        .await
        .into_response()
}

// Integrations with the Linux controller remain tested in its crate.
macro_rules! linux_only {
    ($($items:item)*) => { $($items)* };
}
pub(in crate::server) use linux_only;

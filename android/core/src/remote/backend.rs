use std::{ops::Index, sync::Mutex, time::Instant};

use axum::{
    http::{HeaderMap, HeaderName, Method, StatusCode},
    response::Response,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use url::Url;

pub(super) use super::{catalog, playlist::*};
use crate::youtube::parse_link;
pub(super) use crate::{
    library_model::{live_playback, number, text},
    web::{Snapshot, Web as WebState},
};

pub(super) type Published = Snapshot;
pub(super) type Snapshots = watch::Receiver<Snapshot>;
pub(super) const POWER_CONTROL: bool = false;

// Integrations with the Linux controller remain tested in its crate.
macro_rules! linux_only {
    ($($items:item)*) => {};
}
pub(super) use linux_only;

impl Index<&str> for Snapshot {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        match key {
            "queue" => self.queue(),
            "playlists" => self.playlists(),
            _ => &self.telemetry()[key],
        }
    }
}

pub(super) fn observe(web: &WebState) -> Snapshots {
    web.remote_snapshots()
}

pub(super) fn listener_closed(web: &WebState) -> impl Future<Output = ()> + use<> {
    web.listener().cancelled_owned()
}

pub(super) fn snapshot(web: &WebState) -> Published {
    web.remote_snapshot()
}

pub(super) fn queue(state: &Snapshot) -> &Value {
    state.queue()
}

pub(super) fn same_tracks(old: &Snapshot, new: &Snapshot) -> bool {
    old["tracks"] == new["tracks"]
}

pub(super) fn playlist_name_used(state: &Snapshot, name: &str) -> bool {
    catalog::items(state.playlists())
        .iter()
        .any(|list| list["name"] == name)
}

pub(super) fn youtube(item: &Value) -> bool {
    item["local"] != true && (item["provider"].is_null() || item["provider"] == "youtube")
}

pub(super) fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(super) fn preferred_subtitle<'a>(
    preferences: &Value,
    tracks: impl Iterator<Item = &'a Value> + Clone,
) -> Option<(u8, &'a Value)> {
    for id in preferences.as_array()?.iter().filter_map(Value::as_str) {
        if let Some(track) = tracks.clone().find(|row| row["id"] == id) {
            return Some((u8::MAX, track));
        }
    }
    None
}

pub(crate) struct KodiMusicSelection {
    pub(super) playlist: String,
    pub(super) clip: Option<String>,
}

pub(super) fn music(web: &WebState) -> &Mutex<Option<KodiMusicSelection>> {
    &web.kodi_music
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TvPowerAction {
    Standby,
    Wake,
}

pub(super) struct RemoteLink {
    pub(super) url: String,
    pub(super) playlist: bool,
}

impl RemoteLink {
    pub(super) fn parse(input: &str) -> Option<Self> {
        if input.len() > 4096
            || input.contains(['\\', '@'])
            || input.bytes().any(|b| b.is_ascii_control())
        {
            return None;
        }
        let mut url = Url::parse(input).ok()?;
        if url.scheme() == "plugin" {
            if url.host_str() != Some("plugin.video.youtube")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
                || !matches!(url.path().trim_end_matches('/'), "/play" | "")
            {
                return None;
            }
            let mut link = Url::parse("https://www.youtube.com/watch").unwrap();
            {
                let mut query = link.query_pairs_mut();
                for (field, value) in url.query_pairs() {
                    let key = match field.as_ref() {
                        "video_id" | "videoid" | "videoId" => "v",
                        "playlist_id" | "playlistid" | "playlistId" => "list",
                        "start" | "t" => "t",
                        "action" if value != "play_video" && value != "play" => return None,
                        _ => continue,
                    };
                    query.append_pair(key, &value);
                }
            }
            url = link;
        }
        let link = parse_link(url.as_str(), false).ok()?;
        Some(Self {
            url: link.url,
            playlist: link.list,
        })
    }

    pub(super) fn into_add(self, target: &str) -> Value {
        json!({"op":"add","url":self.url,"playlist":self.playlist,"target":target})
    }
}

pub(super) struct ApiError(pub(super) StatusCode);

pub(super) fn single_header(
    headers: &HeaderMap,
    name: HeaderName,
) -> Result<Option<&str>, ApiError> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) => value
            .to_str()
            .map(Some)
            .map_err(|_| ApiError(StatusCode::BAD_REQUEST)),
        _ => Err(ApiError(StatusCode::BAD_REQUEST)),
    }
}

pub(super) struct Budget {
    pub(super) tokens: f64,
    pub(super) updated: Instant,
}

impl Budget {
    pub(super) const BURST: f64 = 24.0;

    pub(super) fn take(&mut self, now: Instant) -> Result<(), ApiError> {
        self.tokens =
            (self.tokens + 12.0 * now.duration_since(self.updated).as_secs_f64()).min(Self::BURST);
        self.updated = now;
        if self.tokens < 1.0 {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS));
        }
        self.tokens -= 1.0;
        Ok(())
    }
}

pub(super) async fn remote_command(
    web: &WebState,
    protocol: &'static str,
    mut command: Value,
) -> Result<Value, ApiError> {
    let _permit = web.remote_permit().map_err(ApiError)?;
    command["_client"] = json!(protocol);
    let receipt = web.request(command.clone()).await;
    web.record_activity(protocol, &command, receipt.as_ref().ok());
    receipt.map_err(|error| {
        ApiError(match error.as_str() {
            "Too many requests; try again shortly" => StatusCode::TOO_MANY_REQUESTS,
            "The playback controller is unavailable" => StatusCode::SERVICE_UNAVAILABLE,
            "The playback controller did not respond in time" => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::BAD_REQUEST,
        })
    })
}

pub(super) async fn screen(web: &WebState, method: Method) -> Response {
    super::capture::screen(web, method, super::capture::Grab::default()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_media_links_only_forward_canonical_youtube_urls() {
        let link = RemoteLink::parse(
            "plugin://plugin.video.youtube/play/?videoId=abcdefghijk&start=13&secret=hide-me",
        )
        .unwrap();
        assert_eq!(
            link.into_add("now"),
            json!({"op":"add","url":"https://www.youtube.com/watch?v=abcdefghijk&t=13",
                   "playlist":false,"target":"now"})
        );
        for invalid in [
            "file:///private/movie.mp4",
            "http://192.168.1.1/camera",
            "https://youtube.com@192.168.1.1/watch?v=abcdefghijk",
            "plugin://plugin.video.youtube/delete/?video_id=abcdefghijk",
            "plugin://plugin.video.youtube/play/?video_id=abcdefghijk&action=delete",
            "plugin://different.plugin/play/?video_id=abcdefghijk",
        ] {
            assert!(RemoteLink::parse(invalid).is_none());
        }
    }
}

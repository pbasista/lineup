//! Android facade over the LAN stream, Tvheadend and ONVIF implementation.
#[path = "../../../src/live/discovery.rs"]
mod discovery;
#[path = "../../../src/live/htsp.rs"]
mod htsp;
#[path = "../../../src/live/jpeg.rs"]
mod jpeg;
#[path = "../../../src/live/onvif.rs"]
mod onvif;
#[path = "../../../src/live/relay.rs"]
mod relay;
#[path = "../../../src/live/setup.rs"]
mod setup;
#[path = "live/still.rs"]
mod still;
#[path = "../../../src/live/stream.rs"]
mod stream;
#[path = "live/web.rs"]
mod web;

use anyhow::{Result, ensure};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use crate::library_model as library;

pub(crate) use setup::{load_snapshot_links, saved_cameras};
pub(crate) use still::Stills;
pub(crate) use stream::{item, parse, still_seconds, title, validate_still_seconds};
pub(crate) use web::{command, routes};

// Only the stream editor and other trusted actor code receive this URL.
pub(crate) fn details(item: &Value) -> Value {
    json!({"name":item["title"],"url":item["stream_url"],"still_seconds":still_seconds(item)})
}

pub(crate) fn redact(item: &mut Value) {
    if library::live(item) {
        item.as_object_mut().unwrap().remove("stream_url");
    }
}

// Own the anonymous HTTP endpoint until this source leaves the player. There
// is no media cache, URL cache, or reuse of a Tvheadend ticket across plays.
// This type must never be serialized into public state or activity.
pub(crate) struct Playback {
    pub(crate) uri: String,
    pub(crate) kind: &'static str,
    _relay: Option<relay::Relay>,
}

impl Playback {
    pub(crate) fn media(&self) -> Value {
        json!({"live":true,"video":self.uri,"live_kind":self.kind})
    }
}

pub(crate) async fn resolve_playback(address: &str) -> Result<Playback> {
    let (url, ip) = stream::connect(address).await?;
    if url.scheme() == "rtsp" {
        // Media3 uses decoded userinfo in the authorization header and
        // splits on the first colon. Reject logins that it would misread.
        let credentials_ok = |field: &str, username: bool| {
            percent_decode_str(field).decode_utf8().is_ok_and(|value| {
                !value.chars().any(char::is_control) && (!username || !value.contains(':'))
            })
        };
        ensure!(
            credentials_ok(url.username(), true)
                && credentials_ok(url.password().unwrap_or_default(), false),
            "Invalid RTSP credentials"
        );
        return Ok(Playback {
            uri: url.into(),
            kind: "rtsp",
            _relay: None,
        });
    }
    let (uri, lease, hls) = relay::start(url, ip, true).await?;
    let kind = if hls { "hls" } else { "http" };
    Ok(Playback {
        uri,
        kind,
        _relay: Some(lease),
    })
}

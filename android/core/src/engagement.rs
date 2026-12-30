#[path = "../../../src/shared/ratings.rs"]
mod client;
#[path = "../../../src/shared/public_dns.rs"]
mod public_dns;

use axum::http::StatusCode;
use public_dns::PublicDns;
use serde_json::Value;

use crate::{web::Snapshot, youtube::video_id};

/// The HTTP command is the opt-in. Never infer consent from playback or prefetch.
pub(crate) async fn ratings(
    snapshot: &Snapshot,
    command: &Value,
) -> Result<Value, (StatusCode, &'static str)> {
    let key = command["key"]
        .as_str()
        .filter(|key| {
            !key.is_empty()
                && key.len() <= 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .ok_or((StatusCode::BAD_REQUEST, "Invalid entry or playlist key"))?;
    let id = client::current_id(&snapshot.telemetry()["current"], snapshot.queue(), key)?;
    client::lookup(id).await
}

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::{setup, stream};
use crate::web::Web;

type Error = (StatusCode, String);
type Result = std::result::Result<Value, Error>;

static DISCOVERY: Semaphore = Semaphore::const_new(1);
static MEDIA_LOOKUPS: Semaphore = Semaphore::const_new(2);

fn bad(message: impl Into<String>) -> Error {
    (StatusCode::BAD_REQUEST, message.into())
}

fn busy() -> Error {
    (StatusCode::SERVICE_UNAVAILABLE, "Player busy".into())
}

async fn discover(web: &Web, body: &Value) -> Result {
    if !body.is_object() {
        return Err(bad("Invalid command"));
    }
    let _slot = DISCOVERY.try_acquire().map_err(|_| busy())?;
    let known = web
        .request(json!({"op":"saved_cameras"}))
        .await
        .map_err(|err| (StatusCode::SERVICE_UNAVAILABLE, err))?;
    Ok(setup::discover_cameras(known).await)
}

async fn inspect(web: &Web, body: &Value) -> Result {
    let host = body["host"]
        .as_str()
        .ok_or_else(|| bad("Enter a private IPv4 camera address"))?;
    let credential = |field| match body.get(field) {
        Some(value) => value
            .as_str()
            .ok_or_else(|| bad("Check camera username and password")),
        None => Ok(""),
    };
    let _slot = MEDIA_LOOKUPS.try_acquire().map_err(|_| busy())?;
    let max_height = web.remote_snapshots().borrow().telemetry()["device"]["max_height"]
        .as_u64()
        .unwrap_or_default();
    // MediaCodec owns the tunneled decode surfaces. Use the actual decoder
    // capability rather than Linux's software-frame memory limit.
    setup::inspect_camera(
        host,
        credential("username")?,
        credential("password")?,
        max_height,
        0,
    )
    .await
    .map_err(|err| bad(err.to_string()))
}

async fn profiles(web: &Web, body: &Value) -> Result {
    let key = body["key"]
        .as_str()
        .filter(|key| {
            !key.is_empty()
                && key.len() <= 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .ok_or_else(|| bad("Invalid entry or playlist key"))?;
    let _slot = MEDIA_LOOKUPS.try_acquire().map_err(|_| busy())?;
    let details = web
        .request(json!({"op":"stream_details","key":key}))
        .await
        .map_err(bad)?;
    let profiles = stream::profiles(details["url"].as_str().unwrap_or_default())
        .await
        .map_err(|err| bad(err.to_string()))?;
    Ok(json!({"ok":true,"profiles":profiles}))
}

// The canonical controller uses the same /api/command ops as Linux. Keep
// network work and the private replies out of the playback actor and SSE.
pub(crate) async fn command(web: &Web, body: &Value) -> Option<Result> {
    match body["op"].as_str()? {
        "camera_discover" => Some(discover(web, body).await),
        "camera_profiles" => Some(inspect(web, body).await),
        "stream_profiles" => Some(profiles(web, body).await),
        _ => None,
    }
}

fn receipt(result: Result) -> (StatusCode, Json<Value>) {
    match result {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err((status, error)) => (status, Json(json!({"ok":false,"error":error}))),
    }
}

pub(crate) fn routes() -> Router<Web> {
    Router::new()
        .route(
            "/api/camera/discover",
            post(
                |State(web): State<Web>, Json(body): Json<Value>| async move {
                    receipt(discover(&web, &body).await)
                },
            ),
        )
        .route(
            "/api/camera/profiles",
            post(
                |State(web): State<Web>, Json(body): Json<Value>| async move {
                    receipt(inspect(&web, &body).await)
                },
            ),
        )
        .route(
            "/api/stream/profiles",
            post(
                |State(web): State<Web>, Json(body): Json<Value>| async move {
                    receipt(profiles(&web, &body).await)
                },
            ),
        )
}

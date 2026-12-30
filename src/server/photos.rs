use axum::{Extension, body::Body};
use futures_util::stream;
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::Semaphore;

use axum::extract::{ConnectInfo, FromRequest, Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, HttpResult, REQUEST_TIMEOUT, WebState, check_key, send};
use crate::immich::{self, Error, Show};

pub(super) fn routes() -> Router<WebState> {
    Router::new()
        .route("/api/photos/config", get(config).post(configure))
        .route("/api/photos/offline", post(offline))
        .route("/api/photos/order", post(order))
        .route("/api/photos/albums", get(albums))
        .route("/api/photos/assets", get(assets))
        .route("/api/photos/image/{album}/{id}", get(image))
        .route("/api/photos/shows", get(shows).post(update_show))
        .route("/api/photos/play", post(play))
        .layer(Extension(Arc::new(Semaphore::new(3))))
}

fn photo_error(error: anyhow::Error) -> ApiError {
    let Some(error) = error.downcast_ref::<Error>() else {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not update Immich data or cache",
        );
    };
    let status = match error {
        Error::Invalid(_) => StatusCode::BAD_REQUEST,
        Error::Missing => StatusCode::NOT_FOUND,
        Error::Denied => StatusCode::FORBIDDEN,
        Error::Offline => StatusCode::SERVICE_UNAVAILABLE,
        Error::Changed | Error::Setup => StatusCode::CONFLICT,
        Error::Upstream | Error::NotCacheable => StatusCode::BAD_GATEWAY,
    };
    ApiError::new(status, error.to_string())
}

async fn body<T: serde::de::DeserializeOwned>(web: &WebState, req: Request) -> HttpResult<T> {
    let Json(body) = tokio::time::timeout(REQUEST_TIMEOUT, Json::from_request(req, web))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::REQUEST_TIMEOUT,
                "Timed out reading the Immich request",
            )
        })?
        // Never echo Serde's original input; configuration bodies may contain keys.
        .map_err(|err: axum::extract::rejection::JsonRejection| {
            ApiError::new(err.status(), "Invalid Immich request")
        })?;
    Ok(body)
}

async fn config(State(web): State<WebState>) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    web.photos.config().await.map(Json).map_err(photo_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    action: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    allowed: BTreeSet<String>,
}

async fn configure(State(web): State<WebState>, req: Request) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let request: Config = body(&web, req).await?;
    web.photos
        .configure(&request.action, request.url, request.key, request.allowed)
        .await
        .map(Json)
        .map_err(photo_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offline {
    album: String,
    enabled: bool,
}

async fn offline(State(web): State<WebState>, req: Request) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let request: Offline = body(&web, req).await?;
    web.photos
        .set_offline(request.album, request.enabled)
        .await
        .map(Json)
        .map_err(photo_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    album: Option<String>,
    order: String,
}

async fn order(State(web): State<WebState>, req: Request) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let request: Order = body(&web, req).await?;
    web.photos
        .set_order(request.album, &request.order)
        .await
        .map(Json)
        .map_err(photo_error)
}

async fn albums(State(web): State<WebState>) -> HttpResult<Json<Vec<Value>>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    web.photos.albums().await.map(Json).map_err(photo_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assets {
    album: String,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    #[serde(rename = "type")]
    kind: Option<AssetKind>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AssetKind {
    Image,
    Video,
}

async fn assets(
    State(web): State<WebState>,
    Query(query): Query<Assets>,
) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let kind = query.kind.map(|kind| match kind {
        AssetKind::Image => "image",
        AssetKind::Video => "video",
    });
    web.photos
        .assets(
            &query.album,
            query.offset,
            query.limit.unwrap_or(100).clamp(1, 200),
            kind,
        )
        .await
        .map(Json)
        .map_err(photo_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    #[serde(default)]
    preview: bool,
}

async fn image(
    State(web): State<WebState>,
    Extension(images): Extension<Arc<Semaphore>>,
    Path((album, id)): Path<(String, String)>,
    Query(query): Query<Image>,
) -> HttpResult<Response> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let slot = images.acquire_owned().await.map_err(|_| ApiError::busy())?;
    let (bytes, permit) = web
        .photos
        .leased_image(&album, &id, query.preview)
        .await
        .map_err(photo_error)?;
    let content_type =
        immich::image_type(&bytes).ok_or_else(|| photo_error(Error::Upstream.into()))?;
    let length = bytes.len().to_string();
    // Bound slow readers too. Recheck album access before handing off each
    // slice; splitting Bytes here shares the existing rendition's allocation.
    let body = Body::from_stream(stream::try_unfold(
        (bytes, slot, permit),
        |(mut bytes, slot, permit)| async move {
            if bytes.is_empty() {
                return Ok(None);
            }
            if permit.revoked() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Image access was revoked",
                ));
            }
            let chunk = bytes.split_to(bytes.len().min(64 * 1024));
            Ok(Some((chunk, (bytes, slot, permit))))
        },
    ));
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_LENGTH, length.as_str()),
        ],
        body,
    )
        .into_response())
}

async fn shows(State(web): State<WebState>) -> Json<Vec<Show>> {
    Json(web.photos.shows())
}

// Box the presentation to keep the delete variant small.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum ShowUpdate {
    Save { show: Box<Show> },
    Delete { id: String },
}

async fn update_show(State(web): State<WebState>, req: Request) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let result = match body(&web, req).await? {
        ShowUpdate::Save { show } => json!(web.photos.save_show(*show).await.map_err(photo_error)?),
        ShowUpdate::Delete { id } => {
            web.photos.delete_show(id).await.map_err(photo_error)?;
            json!({})
        }
    };
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Play {
    Show {
        show: Box<Show>,
        start_id: Option<String>,
        #[serde(default)]
        restart: bool,
    },
    Video {
        album: String,
        id: String,
        playlist: Option<String>,
        #[serde(default)]
        enqueue: bool,
    },
}

async fn play(
    State(web): State<WebState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    req: Request,
) -> HttpResult<Json<Value>> {
    let _request = web.photos.request().ok_or_else(ApiError::busy)?;
    let actor = web.clients.lock().unwrap().actor(
        super::claimed_client(req.headers()),
        super::client_name(req.headers()),
        peer.ip(),
    );
    let mut command = match body(&web, req).await? {
        Play::Show {
            show,
            start_id,
            restart,
        } => web
            .photos
            .prepare_show(*show, start_id, restart)
            .await
            .map_err(photo_error)?,
        Play::Video {
            album,
            id,
            playlist,
            enqueue,
        } => {
            if let Some(key) = &playlist {
                check_key(key)?;
            }
            let mut command = web
                .photos
                .prepare_video(&album, &id)
                .await
                .map_err(photo_error)?;
            if let Some(playlist) = playlist {
                command["playlist"] = json!(playlist);
            }
            command["enqueue"] = json!(enqueue);
            command
        }
    };
    command["_client"] = json!(actor.label());
    send(&web, command).await.map(Json).map_err(|error| {
        if error.0 == StatusCode::BAD_REQUEST {
            ApiError::bad(
                "Could not start the presentation or clip; check the current settings and playlist",
            )
        } else {
            error
        }
    })
}

use std::{future::Future, io, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{
        FromRequestParts, Path, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::{
    sync::Semaphore,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

use super::backend::{self, Budget, Published, Snapshots, WebState, linux_only};

#[path = "methods.rs"]
mod methods;
#[path = "tcp.rs"]
mod tcp;
#[path = "transport.rs"]
mod transport;
#[path = "view.rs"]
mod view;

pub(super) use tcp::serve_tcp;
pub(crate) use transport::ScopedListener;

pub(super) fn ws_routes() -> Router<WebState> {
    Router::new().route("/jsonrpc", get(ws_only))
}

async fn ws_only(State(web): State<WebState>, req: Request) -> Response {
    upgrade(web, req).await
}

linux_only! {
    #[cfg(test)]
    #[path = "tests.rs"]
    mod tests;
}

const MAX_MESSAGE: usize = 64 * 1024;
const MAX_BATCH: usize = 16;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(12);
const WS_PING: Duration = Duration::from_secs(25);
static STREAMS: Semaphore = Semaphore::const_new(16);
static HTTP_REQUESTS: Semaphore = Semaphore::const_new(8);

pub(super) fn routes() -> Router<WebState> {
    Router::new()
        .route(
            "/jsonrpc",
            get(http_get)
                .head(|| async { StatusCode::METHOD_NOT_ALLOWED })
                .post(http_post),
        )
        .route("/image/{*image}", get(artwork))
}

const SCREEN_ART: &str = "image://lineup-screen/";

fn screen_art(view: view::View<'_>, seconds: u64) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};

    // Home Assistant keys its artwork cache by URL, even for no-store
    // responses. Refresh on playback transitions and on later item polls.
    let mut tag = DefaultHasher::new();
    view.key().hash(&mut tag);
    view.0["player"]["status"].as_str().hash(&mut tag);
    view.0["settings"]["mode"].as_str().hash(&mut tag);
    view.0["tracks"]["audio_id"].as_str().hash(&mut tag);
    view.0["tracks"]["subtitle_id"].as_str().hash(&mut tag);
    (seconds / 10).hash(&mut tag);
    format!("{SCREEN_ART}{:016x}/", tag.finish())
}

fn is_screen_art(image: &str) -> bool {
    image == SCREEN_ART
        || image
            .strip_prefix(SCREEN_ART)
            .and_then(|s| s.strip_suffix('/'))
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

async fn artwork(
    State(web): State<WebState>,
    Path(image): Path<String>,
    method: axum::http::Method,
) -> Response {
    // Remotes URL-encode the entire image:// identifier after /image/.
    // Never open a URL or file supplied by the remote.
    if is_screen_art(&image) {
        return backend::screen(&web, method).await;
    }
    let Some(id) = image
        .strip_prefix("image://lineup-youtube-")
        .and_then(|image| image.strip_suffix('/'))
        .filter(|id| view::youtube_id(id))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(
            header::LOCATION,
            format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
        )],
    )
        .into_response()
}

async fn http_get(State(web): State<WebState>, req: Request) -> Response {
    if req.headers().contains_key(header::UPGRADE) {
        return upgrade(web, req).await;
    }
    let Ok(_permit) = HTTP_REQUESTS.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(query) = req
        .uri()
        .query()
        .filter(|query| query.len() <= MAX_MESSAGE * 3 + 8)
    else {
        return http_response(Some(encode_error(Value::Null, RpcError::Request)));
    };
    let mut requests = url::form_urlencoded::parse(query.as_bytes())
        .filter_map(|(key, value)| (key == "request").then_some(value));
    let Some(body) = requests.next().filter(|body| body.len() <= MAX_MESSAGE) else {
        return http_response(Some(encode_error(Value::Null, RpcError::Request)));
    };
    if requests.next().is_some() {
        return http_response(Some(encode_error(Value::Null, RpcError::Request)));
    }
    http_response(dispatch(&web, body.as_bytes(), Access::Read, &mut None).await)
}

async fn http_post(State(web): State<WebState>, req: Request) -> Response {
    let Ok(_permit) = HTTP_REQUESTS.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let is_json = backend::single_header(req.headers(), header::CONTENT_TYPE)
        .ok()
        .flatten()
        .and_then(|ty| ty.split(';').next())
        .is_some_and(|ty| ty.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    match time::timeout(IO_TIMEOUT, to_bytes(req.into_body(), MAX_MESSAGE)).await {
        Ok(Ok(body)) => http_response(dispatch(&web, &body, Access::Write, &mut None).await),
        Ok(Err(_)) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

fn http_response(body: Option<Vec<u8>>) -> Response {
    match body {
        Some(body) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Body::from(body),
        )
            .into_response(),
        None => (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response(),
    }
}

async fn upgrade(web: WebState, req: Request) -> Response {
    let Ok(permit) = STREAMS.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (mut parts, _) = req.into_parts();
    let transport = parts.extensions.remove::<CancellationToken>();
    match WebSocketUpgrade::from_request_parts(&mut parts, &web).await {
        Ok(ws) => ws
            .protocols(["jsonrpc.xbmc.org"])
            .max_message_size(MAX_MESSAGE)
            .max_frame_size(MAX_MESSAGE)
            .read_buffer_size(8 * 1024)
            .write_buffer_size(0)
            .max_write_buffer_size(MAX_RESPONSE + 4096)
            .on_upgrade(move |socket| async move {
                let _permit = permit;
                let observation = Observation::new(&web);
                let client = stream(web, socket, observation);
                if let Some(stop) = transport {
                    tokio::select! {
                        biased;
                        _ = stop.cancelled() => {}
                        _ = client => {}
                    }
                } else {
                    client.await;
                }
            }),
        Err(err) => err.into_response(),
    }
}

enum Frame {
    Request(Bytes),
    Control,
}

// One task owns both the socket and the snapshot subscriber. A slow receiver
// cannot accumulate notifications in a separate unbounded queue.
trait Peer {
    const HEARTBEAT: bool = false;

    fn recv(&mut self) -> impl Future<Output = Option<Frame>> + Send;
    fn send(&mut self, data: Vec<u8>) -> impl Future<Output = bool> + Send;
    fn ping(&mut self) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
}

impl Peer for WebSocket {
    const HEARTBEAT: bool = true;

    async fn recv(&mut self) -> Option<Frame> {
        match WebSocket::recv(self).await?.ok()? {
            Message::Text(body) => Some(Frame::Request(Bytes::from(body))),
            Message::Binary(_) => None,
            Message::Ping(_) | Message::Pong(_) => Some(Frame::Control),
            Message::Close(_) => None,
        }
    }

    async fn send(&mut self, data: Vec<u8>) -> bool {
        let text = String::from_utf8(data).expect("JSON is UTF-8");
        matches!(
            time::timeout(
                IO_TIMEOUT,
                WebSocket::send(self, Message::Text(text.into()))
            )
            .await,
            Ok(Ok(()))
        )
    }

    async fn ping(&mut self) -> bool {
        matches!(
            time::timeout(
                IO_TIMEOUT,
                WebSocket::send(self, Message::Ping(Bytes::new()))
            )
            .await,
            Ok(Ok(()))
        )
    }
}

struct Observation {
    snapshots: Snapshots,
    seen: Published,
    seen_at: Instant,
}

impl Observation {
    fn new(web: &WebState) -> Self {
        let mut snapshots = backend::observe(web);
        let seen = snapshots.borrow_and_update().clone();
        Self {
            snapshots,
            seen,
            seen_at: Instant::now(),
        }
    }
}

async fn stream<P: Peer>(web: WebState, peer: P, observation: Observation) {
    tokio::select! {
        biased;
        _ = backend::listener_closed(&web) => {}
        _ = run_stream(&web, peer, observation) => {}
    }
}

async fn run_stream<P: Peer>(web: &WebState, mut peer: P, observation: Observation) {
    let mut config = Some(view::Subscriptions::default());
    let Observation {
        mut snapshots,
        mut seen,
        mut seen_at,
    } = observation;
    let mut budget = Budget {
        tokens: Budget::BURST,
        updated: std::time::Instant::now(),
    };
    let mut awaiting_av = matches!(
        seen["player"]["status"].as_str(),
        Some("loading" | "buffering")
    );
    let mut heartbeat = time::interval_at(Instant::now() + WS_PING, WS_PING);
    heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut heard = true;
    loop {
        tokio::select! {
            frame = peer.recv() => {
                let Some(frame) = frame else { return };
                heard = true;
                if let Frame::Request(body) = frame {
                    if budget.take(std::time::Instant::now()).is_err() { return; }
                    if let Some(response) = dispatch(web, &body, Access::Write, &mut config).await
                        && !peer.send(response).await
                    { return; }
                }
            }
            changed = snapshots.changed() => {
                if changed.is_err() { return; }
                let new = snapshots.borrow_and_update().clone();
                let now = Instant::now();
                let elapsed = now.duration_since(seen_at).as_secs_f64();
                for event in view::notifications(&seen, &new, elapsed, config.as_ref().unwrap(), &mut awaiting_av) {
                    if !peer.send(serde_json::to_vec(&event).expect("notification serializes")).await { return; }
                }
                seen = new;
                seen_at = now;
            }
            _ = heartbeat.tick(), if P::HEARTBEAT => {
                if !heard || !peer.ping().await { return; }
                heard = false;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Access {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcError {
    Parse,
    Request,
    Method,
    Params,
    Failed,
    Unavailable,
    TooLarge,
}

type RpcResult<T> = Result<T, RpcError>;

impl RpcError {
    fn as_value(self) -> Value {
        let (code, message) = match self {
            Self::Parse => (-32700, "Parse error"),
            Self::Request => (-32600, "Invalid Request"),
            Self::Method => (-32601, "Method not found"),
            Self::Params => (-32602, "Invalid params"),
            Self::Failed => (-32100, "Failed to execute method"),
            Self::Unavailable => (-32000, "Playback controller busy or unavailable"),
            Self::TooLarge => (-32001, "Request or response exceeds server limits"),
        };
        json!({"code":code,"message":message})
    }
}

struct Call {
    id: Option<Value>,
    method: String,
    params: Value,
}

impl Call {
    fn parse(value: Value) -> RpcResult<Self> {
        let Value::Object(mut object) = value else {
            return Err(RpcError::Request);
        };
        if object.remove("jsonrpc").is_none_or(|value| value != "2.0") {
            return Err(RpcError::Request);
        }
        let Some(Value::String(method)) = object.remove("method") else {
            return Err(RpcError::Request);
        };
        let id = object.remove("id");
        if !matches!(
            id,
            None | Some(Value::Null | Value::String(_) | Value::Number(_))
        ) {
            return Err(RpcError::Request);
        }
        let params = match object.remove("params") {
            None => Value::Null,
            Some(params @ (Value::Object(_) | Value::Array(_))) => params,
            Some(_) => return Err(RpcError::Request),
        };
        Ok(Self { id, method, params })
    }
}

fn encode_error(id: Value, err: RpcError) -> Vec<u8> {
    serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"error":err.as_value()}))
        .expect("error serializes")
}

async fn dispatch(
    web: &WebState,
    body: &[u8],
    access: Access,
    config: &mut Option<view::Subscriptions>,
) -> Option<Vec<u8>> {
    async fn single(
        web: &WebState,
        value: Value,
        access: Access,
        config: &mut Option<view::Subscriptions>,
        deadline: Instant,
    ) -> Option<Value> {
        let Call { id, method, params } = match Call::parse(value) {
            Ok(call) => call,
            Err(err) => return Some(json!({"jsonrpc":"2.0","id":null,"error":err.as_value()})),
        };
        let result = if Instant::now() >= deadline {
            Err(RpcError::Unavailable)
        } else {
            time::timeout_at(
                deadline,
                methods::invoke(web, &method, params, access, config),
            )
            .await
            .unwrap_or(Err(RpcError::Unavailable))
        };
        let id = id?;
        let (field, value) = match result {
            Ok(result) => ("result", result),
            Err(err) => ("error", err.as_value()),
        };
        Some(Value::Object(
            [
                ("jsonrpc".into(), json!("2.0")),
                ("id".into(), id),
                (field.into(), value),
            ]
            .into_iter()
            .collect(),
        ))
    }

    let deadline = Instant::now() + DISPATCH_TIMEOUT;
    match serde_json::from_slice::<Value>(body) {
        Err(_) => Some(encode_error(Value::Null, RpcError::Parse)),
        Ok(Value::Array(batch)) if batch.is_empty() => {
            Some(encode_error(Value::Null, RpcError::Request))
        }
        Ok(Value::Array(batch)) if batch.len() > MAX_BATCH => {
            Some(encode_error(Value::Null, RpcError::TooLarge))
        }
        Ok(Value::Array(batch)) => {
            let limit = (MAX_RESPONSE - MAX_BATCH - 2) / batch.len();
            let mut out = vec![b'['];
            for call in batch {
                if let Some(response) = single(web, call, access, config, deadline).await {
                    if out.len() > 1 {
                        out.push(b',');
                    }
                    append_response(&mut out, response, limit);
                }
            }
            if out.len() == 1 {
                return None;
            }
            out.push(b']');
            Some(out)
        }
        Ok(call) => {
            let response = single(web, call, access, config, deadline).await?;
            let mut out = Vec::new();
            append_response(&mut out, response, MAX_RESPONSE);
            Some(out)
        }
    }
}

fn append_response(out: &mut Vec<u8>, mut response: Value, limit: usize) {
    struct Limited<'a> {
        out: &'a mut Vec<u8>,
        remaining: usize,
    }
    impl io::Write for Limited<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.remaining {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.remaining -= bytes.len();
            self.out.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let start = out.len();
    if serde_json::to_writer(
        Limited {
            out,
            remaining: limit,
        },
        &response,
    )
    .is_err()
    {
        out.truncate(start);
        out.extend(encode_error(response["id"].take(), RpcError::TooLarge));
    }
}

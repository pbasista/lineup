use std::{io, net::SocketAddr, sync::Arc, time::Duration};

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
use bytes::{Buf, Bytes, BytesMut};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc},
    time::{self, Instant},
};

use super::{Budget, WebState};
use crate::snapshot::Snapshot;

mod methods;
mod view;

const MAX_MESSAGE: usize = 64 * 1024;
const MAX_BATCH: usize = 16;
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(12);
const TCP_PREFACE_WAIT: Duration = Duration::from_millis(300);
const WS_PING: Duration = Duration::from_secs(25);
static STREAMS: Semaphore = Semaphore::const_new(16);
static HTTP_REQUESTS: Semaphore = Semaphore::const_new(8);
static TCP_SOCKETS: Semaphore = Semaphore::const_new(24);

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
        return super::remote_screen(&web, super::Grab::default(), method)
            .await
            .into_response();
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

pub(super) fn ws_routes() -> Router<WebState> {
    Router::new().route("/jsonrpc", get(ws_only))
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
    let is_json = super::single_header(req.headers(), header::CONTENT_TYPE)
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

async fn ws_only(State(web): State<WebState>, req: Request) -> Response {
    upgrade(web, req).await
}

async fn upgrade(web: WebState, req: Request) -> Response {
    let Ok(permit) = STREAMS.try_acquire() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (mut parts, _) = req.into_parts();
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
                stream(web, Peer::Ws(socket), observation).await;
            }),
        Err(err) => err.into_response(),
    }
}

/// The optional Kodi TCP port accepts raw JSON, plus WS via the same HTTP boundary
/// as the main listener. A permit stays with the socket, including across upgrades.
struct Accepted {
    io: TcpStream,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl AsyncRead for Accepted {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Accepted {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

struct Upgrades {
    incoming: mpsc::Receiver<(Accepted, SocketAddr)>,
    address: SocketAddr,
}

impl axum::serve::Listener for Upgrades {
    type Io = Accepted;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.incoming.recv().await {
            Some(accepted) => accepted,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.address)
    }
}

pub(super) async fn serve_tcp(
    listener: TcpListener,
    web: WebState,
    ws_router: Router,
) -> io::Result<()> {
    let (upgrades, incoming) = mpsc::channel(8);
    let address = listener.local_addr()?;
    let accept = async move {
        loop {
            let (io, peer) = listener.accept().await?;
            let Ok(permit) = TCP_SOCKETS.try_acquire() else {
                continue;
            };
            let upgrades = upgrades.clone();
            let web = web.clone();
            let observation = Observation::new(&web);
            tokio::spawn(async move {
                let socket = Accepted {
                    io,
                    _permit: permit,
                };
                let mut first = [0];
                let before = time::timeout(TCP_PREFACE_WAIT, socket.io.peek(&mut first)).await;
                if matches!(before, Ok(Ok(1))) && first[0] == b'G' {
                    let _ = upgrades.try_send((socket, peer));
                // No initial bytes also permits passive announcement subscribers.
                } else if (before.is_err()
                    || matches!(before, Ok(Ok(1))) && framing_start(first[0]))
                    && let Ok(_permit) = STREAMS.try_acquire()
                {
                    stream(web, Peer::Tcp(Raw::new(socket)), observation).await;
                }
            });
        }
    };
    tokio::select! {
        result = accept => result,
        result = axum::serve(Upgrades { incoming, address }, ws_router) => result,
    }
}

fn json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn framing_start(byte: u8) -> bool {
    matches!(byte, b'{' | b'[') || json_space(byte)
}

#[derive(Default)]
struct Framing {
    data: BytesMut,
    scanned: usize,
    depth: usize,
    quoted: bool,
    escaped: bool,
}

impl Framing {
    // Kodi sends adjacent objects (or batches) without a delimiter. Scan each byte
    // once, including when a string/escape or a multibyte character crosses reads.
    fn next(&mut self) -> io::Result<Option<Bytes>> {
        if self.scanned == 0 {
            let blanks = self.data.iter().take_while(|&&ch| json_space(ch)).count();
            self.data.advance(blanks);
            match self.data.first() {
                None => return Ok(None),
                Some(b'{' | b'[') => {}
                Some(_) => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        while self.scanned < self.data.len().min(MAX_MESSAGE) {
            let byte = self.data[self.scanned];
            self.scanned += 1;
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
            } else {
                match byte {
                    b'"' => self.quoted = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => {
                        self.depth -= 1;
                        if self.depth == 0 {
                            let message = self.data.split_to(self.scanned).freeze();
                            self.scanned = 0;
                            return Ok(Some(message));
                        }
                    }
                    _ => {}
                }
            }
        }
        if self.scanned == MAX_MESSAGE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(None)
    }
}

struct Raw {
    socket: Accepted,
    framing: Framing,
    deadline: Option<Instant>,
}

impl Raw {
    fn new(socket: Accepted) -> Self {
        Self {
            socket,
            framing: Framing::default(),
            deadline: None,
        }
    }

    async fn recv(&mut self) -> Option<Bytes> {
        loop {
            if let Some(message) = self.framing.next().ok()? {
                self.deadline = None;
                return Some(message);
            }
            if self.framing.scanned != 0 && self.deadline.is_none() {
                self.deadline = Some(Instant::now() + IO_TIMEOUT);
            }
            let mut chunk = [0; 8192];
            let read = self.socket.read(&mut chunk);
            let n = match self.deadline {
                Some(deadline) => time::timeout_at(deadline, read).await.ok()?.ok()?,
                None => read.await.ok()?,
            };
            if n == 0 {
                return None;
            }
            self.framing.data.extend_from_slice(&chunk[..n]);
        }
    }
}

// Keep the socket and the snapshot subscriber in one task. A slow receiver
// cannot accumulate notifications in a separate unbounded queue.
enum Peer {
    Ws(WebSocket),
    Tcp(Raw),
}

enum Frame {
    Request(Bytes),
    Control,
}

impl Peer {
    async fn recv(&mut self) -> Option<Frame> {
        match self {
            Self::Ws(ws) => match ws.recv().await?.ok()? {
                Message::Text(body) => Some(Frame::Request(Bytes::from(body))),
                Message::Binary(_) => None,
                Message::Ping(_) | Message::Pong(_) => Some(Frame::Control),
                Message::Close(_) => None,
            },
            Self::Tcp(raw) => raw.recv().await.map(Frame::Request),
        }
    }

    async fn send(&mut self, data: Vec<u8>) -> bool {
        match self {
            Self::Ws(ws) => {
                let text = String::from_utf8(data).expect("JSON is UTF-8");
                matches!(
                    time::timeout(IO_TIMEOUT, ws.send(Message::Text(text.into()))).await,
                    Ok(Ok(()))
                )
            }
            Self::Tcp(raw) => matches!(
                time::timeout(IO_TIMEOUT, raw.socket.write_all(&data)).await,
                Ok(Ok(()))
            ),
        }
    }
}

struct Observation {
    snapshots: super::Snapshots,
    seen: Arc<Snapshot>,
    seen_at: Instant,
}

impl Observation {
    fn new(web: &WebState) -> Self {
        let mut snapshots = web.snapshots.clone();
        let seen = snapshots.borrow_and_update().clone();
        Self {
            snapshots,
            seen,
            seen_at: Instant::now(),
        }
    }
}

async fn stream(web: WebState, mut peer: Peer, observation: Observation) {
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
    let ws = matches!(&peer, Peer::Ws(_));
    let mut heard = true;
    loop {
        tokio::select! {
            frame = peer.recv() => {
                let Some(frame) = frame else { return };
                heard = true;
                if let Frame::Request(body) = frame {
                    if budget.take(std::time::Instant::now()).is_err() { return; }
                    if let Some(response) = dispatch(&web, &body, Access::Write, &mut config).await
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
            _ = heartbeat.tick(), if ws => {
                if !heard { return; }
                heard = false;
                if let Peer::Ws(socket) = &mut peer
                    && !matches!(time::timeout(IO_TIMEOUT, socket.send(Message::Ping(Bytes::new()))).await, Ok(Ok(())))
                { return; }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{Activity, AllowedHosts, KodiListeners, router};
    use tokio::sync::watch;

    #[tokio::test]
    async fn secondary_http_serves_kodi_rpc_and_artwork_without_exposing_the_controller() {
        let main = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kodi = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let main_addr = main.local_addr().unwrap();
        let hosts = AllowedHosts::new(main_addr, None).unwrap();
        let allowed = hosts.with_port(kodi.local_addr().unwrap().port());
        let main_url = hosts.base_url();
        let kodi_url = allowed.base_url();
        let (_snapshots, rx) = watch::channel(Arc::new(Snapshot::from_json(json!({
            "current":"playing", "playback_active":true, "active_playlist":"main",
            "player":{"status":"playing","duration":120},
            "device":{"display":true},
            "queue":[{"key":"playing","id":"abcdefghijk","title":"Now playing"}],
            "playlists":[{"key":"main","name":"Queue","items":[
                {"key":"playing","id":"abcdefghijk","title":"Now playing"}
            ]}],
        }))));
        let (screen, mut captures) = mpsc::channel(1);
        let (commands, mut playback) = mpsc::channel(1);
        let app = router(
            hosts,
            commands,
            rx,
            screen,
            Activity::default(),
            Arc::default(),
            crate::immich::Photos::default(),
            KodiListeners {
                http: Some((kodi, allowed)),
                ..KodiListeners::default()
            },
        );
        let server = tokio::spawn(async move { axum::serve(main, app).await.unwrap() });

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let send = |request: reqwest::RequestBuilder| async move { request.send().await.unwrap() };
        let jsonrpc = format!("{kodi_url}/jsonrpc");
        let permission = json!({"jsonrpc":"2.0","id":1,"method":"JSONRPC.Permission"});
        let get_rpc = |request: &Value| {
            client
                .get(&jsonrpc)
                .query(&[("request", request.to_string())])
        };
        let post = |request: &Value| client.post(&jsonrpc).json(request);
        let read = send(get_rpc(&permission))
            .await
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(read["result"]["ControlPower"], false);
        let calls = json!([
            permission,
            {"jsonrpc":"2.0","id":2,"method":"Player.GetItem",
             "params":{"playerid":1,"properties":["thumbnail"]}}
        ]);
        let rpc = send(post(&calls)).await;
        assert_eq!(rpc.status(), StatusCode::OK);
        assert_eq!(rpc.headers()["x-content-type-options"], "nosniff");
        let rpc: Value = rpc.json().await.unwrap();
        assert_eq!(rpc[0]["result"]["ControlPower"], true);
        let item = &rpc[1]["result"]["item"];
        assert_eq!(item["label"], "Now playing");
        let image = percent_encoding::utf8_percent_encode(
            item["thumbnail"].as_str().unwrap(),
            percent_encoding::NON_ALPHANUMERIC,
        );
        let artwork = || client.get(format!("{kodi_url}/image/{image}"));
        let mut jpeg = io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let jpeg = jpeg.into_inner();
        let (frame, ()) = tokio::join!(send(artwork()), async {
            let capture = time::timeout(Duration::from_secs(2), captures.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(!capture.preview);
            capture.reply.send(Ok(jpeg.clone())).unwrap();
        });
        assert_eq!(frame.status(), StatusCode::OK);
        assert_eq!(frame.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(frame.bytes().await.unwrap().as_ref(), jpeg.as_slice());

        let seek = json!({"jsonrpc":"2.0","id":3,"method":"Player.Seek",
            "params":{"playerid":1,"value":{"percentage":25}}});
        let (response, ()) = tokio::join!(send(post(&seek)), async {
            let (command, reply) = time::timeout(Duration::from_secs(2), playback.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                command,
                crate::controller::Request::Command(
                    json!({"op":"seek","position":30.0,"key":"playing","_client":"Kodi"})
                )
            );
            // Playback can advance between the adapter reading the clock and
            // the controller processing the command. Do not retry on the next clip.
            reply
                .send(Err(anyhow::anyhow!("Current clip changed")))
                .unwrap();
        });
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            -32100
        );
        assert!(matches!(
            playback.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let state = send(client.get(format!("{main_url}/api/state")))
            .await
            .error_for_status()
            .unwrap();
        assert_eq!(state.headers()[header::CONTENT_TYPE], "application/json");
        let state: Value = state.json().await.unwrap();
        assert_eq!(state["current"], "playing");
        assert_eq!(state["player"]["duration"], 120);
        for path in [
            "/",
            "/api/state",
            "/api/download",
            "/api/photos/config",
            "/grab",
            "/web/about",
        ] {
            assert_eq!(
                send(client.get(format!("{kodi_url}{path}"))).await.status(),
                StatusCode::NOT_FOUND,
                "{path}",
            );
        }
        let denied = send(post(&calls).header(header::HOST, main_addr.to_string())).await;
        assert_eq!(denied.status(), StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(
            denied.headers()["cross-origin-resource-policy"],
            "same-origin"
        );
        assert_eq!(
            send(post(&calls).header(header::ORIGIN, &main_url))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(artwork().header("sec-fetch-site", "cross-site"))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                client
                    .post(&jsonrpc)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(vec![b' '; MAX_MESSAGE + 1])
            )
            .await
            .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        server.abort();
    }

    #[tokio::test]
    async fn tv_power_rpc_is_readable_without_granting_write_access() {
        async fn response(request: reqwest::RequestBuilder) -> Value {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap()
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let url = format!("{}/jsonrpc", hosts.base_url());
        let (tx, mut commands) = mpsc::channel(1);
        let (snapshots, rx) = watch::channel(Arc::new(Snapshot::default()));
        let app = router(
            hosts,
            tx,
            rx,
            mpsc::channel(1).0,
            Activity::default(),
            Arc::default(),
            crate::immich::Photos::default(),
            KodiListeners::default(),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let get = |request: Value| http.get(&url).query(&[("request", request.to_string())]);
        let post = |request: Value| http.post(&url).json(&request);
        let call =
            |method: &str, params| json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let state = call("LineUp.GetTVPower", json!({}));
        let caps = call(
            "System.GetProperties",
            json!({"properties":["cansuspend","canshutdown","canhibernate","canreboot"]}),
        );
        let permission = call("JSONRPC.Permission", json!({}));
        let introspect = call(
            "JSONRPC.Introspect",
            json!({"getmetadata":true,"filter":{"type":"namespace","id":"System"}}),
        );
        let addon = |args| {
            call(
                "Addons.ExecuteAddon",
                json!({"addonid":"script.json-cec","params":args}),
            )
        };
        let input = |action| call("Input.ExecuteAction", json!({"action":action}));

        assert_eq!(
            response(get(state.clone())).await["result"],
            json!({"power":"unavailable","power_error":null})
        );
        for power in ["on", "sleeping", "waking", "unavailable", "standby"] {
            let error = (power == "unavailable").then_some("HDMI-CEC disconnected");
            snapshots.send_replace(Arc::new(Snapshot::from_json(
                json!({"tv":{"power":power,"power_error":error}}),
            )));
            let result = response(get(json!([state, caps]))).await;
            assert_eq!(
                result[0]["result"],
                json!({"power":power,"power_error":error})
            );
            assert_eq!(
                result[1]["result"],
                json!({
                    "cansuspend":power != "unavailable","canshutdown":power != "unavailable",
                    "canhibernate":false,"canreboot":false
                })
            );
        }
        let readable = response(get(json!([permission, introspect]))).await;
        let writable = response(post(json!([permission, introspect]))).await;
        assert_eq!(readable[0]["result"]["ControlPower"], false);
        assert_eq!(writable[0]["result"]["ControlPower"], true);
        for method in ["System.Suspend", "System.Shutdown"] {
            assert!(readable[1]["result"]["methods"].get(method).is_none());
            assert_eq!(
                writable[1]["result"]["methods"][method]["permission"],
                "ControlPower"
            );
        }

        let power = |request, action| {
            (
                request,
                json!({"op":"tv_power","action":action,"_client":"Kodi"}),
            )
        };
        let writes = [
            power(call("System.Suspend", json!([])), "standby"),
            power(call("System.Shutdown", json!({})), "standby"),
            power(
                call("LineUp.SetTVPower", json!({"action":"standby"})),
                "standby",
            ),
            power(call("LineUp.SetTVPower", json!({"action":"wake"})), "wake"),
            power(addon(json!({"command":"activate"})), "wake"),
            power(addon(json!({"command":"standby"})), "standby"),
            power(addon(json!({"command":"toggle"})), "wake"),
            power(input("CECStandby"), "standby"),
            power(input("CECActivateSource"), "wake"),
            power(input("CECToggleState"), "wake"),
            power(input("power"), "wake"),
            (
                input("left"),
                json!({"op":"remote","key":"left","_client":"Kodi"}),
            ),
        ];
        let batch = Value::Array(writes.iter().map(|(call, _)| call.clone()).collect());
        let denied = response(get(batch.clone())).await;
        assert_eq!(denied.as_array().unwrap().len(), writes.len());
        assert!(
            denied
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["error"]["code"] == -32601)
        );
        let (accepted, ()) = tokio::join!(response(post(batch)), async {
            for (_, expected) in &writes {
                let (command, reply) = time::timeout(Duration::from_secs(2), commands.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    command,
                    crate::controller::Request::Command(expected.clone())
                );
                reply.send(Ok(json!({}))).unwrap();
            }
        });
        assert_eq!(accepted.as_array().unwrap().len(), writes.len());
        assert!(
            accepted
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["result"] == "OK")
        );

        let rejected = response(post(json!([
            call("System.Reboot", json!({})),
            call("System.Hibernate", json!({})),
            call("System.Shutdown", json!({"target":"host"})),
            call("LineUp.SetTVPower", json!({"action":"toggle"})),
            input("CECStandby(host)"),
            input("RunScript(script.json-cec)"),
            addon(json!({"command":"activate","target":"host"})),
            addon(json!({"command":"stop_and_standby"})),
            addon(json!(["command=activate"])),
        ])))
        .await;
        assert_eq!(rejected[0]["error"]["code"], -32601);
        assert_eq!(rejected[1]["error"]["code"], -32601);
        for result in &rejected.as_array().unwrap()[2..] {
            assert_eq!(result["error"]["code"], -32602);
        }
        snapshots.send_replace(Arc::new(Snapshot::from_json(
            json!({"tv":{"power":"unavailable"}}),
        )));
        let result = response(post(addon(json!({"command":"toggle"})))).await;
        assert_eq!(result["error"]["code"], -32000);
        assert!(matches!(
            commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        snapshots.send_replace(Arc::new(Snapshot::from_json(json!({"tv":{"power":"on"}}))));
        let (failed, ()) = tokio::join!(response(post(input("power"))), async {
            let (command, reply) = time::timeout(Duration::from_secs(2), commands.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                command,
                crate::controller::Request::Command(
                    json!({"op":"tv_power","action":"standby","_client":"Kodi"})
                )
            );
            reply
                .send(Err(anyhow::anyhow!("HDMI-CEC is busy")))
                .unwrap();
        });
        assert_eq!(failed["error"]["code"], -32100);
        server.abort();
    }

    #[test]
    fn screen_art_expires_without_exposing_private_items_or_accepting_paths() {
        let mut state = json!({"current":"private-key", "player":{"status":"loading"}});
        let loading = screen_art(view::View(&Snapshot::from_json(state.clone())), 100);
        state["player"]["status"] = json!("playing");
        let playing_view = Snapshot::from_json(state.clone());
        let playing = screen_art(view::View(&playing_view), 101);
        assert!(is_screen_art(&playing));
        assert!(!playing.contains("private-key"));
        assert_ne!(loading, playing);
        assert_eq!(playing, screen_art(view::View(&playing_view), 109));
        assert_ne!(playing, screen_art(view::View(&playing_view), 110));
        state["current"] = json!("second");
        assert_ne!(
            playing,
            screen_art(view::View(&Snapshot::from_json(state)), 101)
        );
        assert!(!is_screen_art("image://lineup-screen/../../file/"));
        assert!(!is_screen_art(
            "image://lineup-screen/0123456789abcdef/more/"
        ));
    }

    #[test]
    fn raw_tcp_frames_a_fragmented_string_and_concatenated_batch() {
        let request = br#"{"jsonrpc":"2.0","id":"escaped \"[}]\"","method":"JSONRPC.Ping"}"#;
        let batch = br#"[{"jsonrpc":"2.0","id":9,"method":"JSONRPC.Ping"}]"#;
        let mut framing = Framing::default();
        for &byte in &request[..request.len() - 1] {
            framing.data.extend_from_slice(&[byte]);
            assert!(framing.next().unwrap().is_none());
        }
        framing
            .data
            .extend_from_slice(&request[request.len() - 1..]);
        framing.data.extend_from_slice(b"\r\n");
        framing.data.extend_from_slice(batch);
        assert_eq!(framing.next().unwrap().unwrap().as_ref(), request);
        assert_eq!(framing.next().unwrap().unwrap().as_ref(), batch);
    }

    #[test]
    fn raw_tcp_rejects_non_kodi_prefaces_and_unfinished_oversize_frames() {
        let mut framing = Framing::default();
        framing.data.extend_from_slice(b"  POST /jsonrpc HTTP/1.1");
        assert_eq!(
            framing.next().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut framing = Framing::default();
        framing.data.resize(MAX_MESSAGE, b' ');
        framing.data[0] = b'{';
        assert_eq!(
            framing.next().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn null_id_requires_a_response_but_missing_id_is_a_notification() {
        let null = Call::parse(json!({"jsonrpc":"2.0","id":null,"method":"JSONRPC.Ping"})).unwrap();
        let missing = Call::parse(json!({"jsonrpc":"2.0","method":"JSONRPC.Ping"})).unwrap();
        assert_eq!(null.id, Some(Value::Null));
        assert_eq!(missing.id, None);
        assert_eq!(
            Call::parse(json!({"jsonrpc":"2.0","method":"JSONRPC.Ping","id":{}})).err(),
            Some(RpcError::Request)
        );
    }

    #[test]
    fn oversized_results_preserve_the_call_id_and_preceding_results() {
        let mut body = br#"[{"jsonrpc":"2.0","id":1,"result":"pong"},"#.to_vec();
        append_response(
            &mut body,
            json!({"jsonrpc":"2.0","id":"large","result":"x".repeat(256)}),
            100,
        );
        body.push(b']');
        let response: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(response[0]["result"], "pong");
        assert_eq!(response[1]["id"], "large");
        assert_eq!(response[1]["error"]["code"], -32001);
    }
}

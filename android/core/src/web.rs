use std::{
    collections::BTreeMap,
    convert::Infallible,
    fs::{self, File},
    io::{self, ErrorKind, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU16,
    ops::RangeInclusive,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context;
use axum::{
    Json, Router,
    body::Body,
    extract::{
        ConnectInfo, DefaultBodyLimit, FromRequest, Query, Request, State,
        rejection::QueryRejection,
    },
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::ListenerExt,
};
use bytes::Bytes;
use include_dir::{Dir, include_dir};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, SemaphorePermit, mpsc, watch},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{Message, immich::Photos, library_model::text, queue::Queue, remote};

#[path = "../../../src/shared/activity.rs"]
mod labels;
use labels::Action;
#[path = "../../../src/shared/presence.rs"]
mod presence;
use presence::{Activity, Actor, ClientConnection, Clients, claimed_client, client_name};
#[path = "../../../src/shared/http.rs"]
mod http_policy;
use http_policy::{ApiError, Budget, HttpResult, check_key, single_header, valid_key};
#[path = "../../../src/server/photos.rs"]
mod photo_routes;
use Web as WebState;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) static ASSETS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../../web");
static EMPTY: Value = Value::Array(Vec::new());
static NULL: Value = Value::Null;
const BODY_LIMIT: usize = 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(15);

// Keep one immutable library across progress updates. SSE cursors only hold
// their previous telemetry and a version, not an old copy of the library.
struct Library {
    token: String,
    value: Value,
    changed: u64,
    items_changed: Vec<u64>,
    full: Mutex<Option<FullFrame>>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    version: u64,
    status: Arc<Value>,
    library: Arc<Library>,
    active: Option<usize>,
    cache_downloads: Arc<Value>,
    cache_changed: u64,
}

#[derive(Serialize)]
struct StateView<'a, T> {
    #[serde(flatten)]
    status: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    queue: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playlists: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    playlist_delta: Option<Vec<PlaylistDelta<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_downloads: Option<&'a Value>,
}

#[derive(Serialize)]
struct PlaylistDelta<'a> {
    key: &'a Value,
    name: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    items: Option<&'a Value>,
}

#[derive(Clone)]
struct FullFrame {
    version: u64,
    event: Bytes,
    payload: std::ops::Range<usize>,
}

impl Snapshot {
    pub(crate) fn telemetry(&self) -> &Value {
        &self.status
    }

    pub(crate) fn playlists(&self) -> &Value {
        &self.library.value
    }

    pub(crate) fn active_playlist(&self) -> &str {
        text(self.telemetry(), "active_playlist")
    }

    pub(crate) fn cache_downloads(&self) -> &Value {
        &self.cache_downloads
    }

    fn lists(&self) -> &[Value] {
        self.playlists()
            .as_array()
            .expect("queue playlists are an array")
    }

    pub(crate) fn queue(&self) -> &Value {
        self.active
            .map_or(&EMPTY, |index| &self.lists()[index]["items"])
    }

    fn full(&self, lists: bool) -> StateView<'_, &Value> {
        StateView {
            status: self.telemetry(),
            queue: lists.then(|| self.queue()),
            playlists: lists.then(|| self.lists()),
            playlist_delta: None,
            cache_downloads: lists.then_some(&*self.cache_downloads),
        }
    }

    fn full_frame(&self) -> FullFrame {
        let mut cached = self.library.full.lock().unwrap();
        if let Some(frame) = cached
            .as_ref()
            .filter(|frame| frame.version == self.version)
        {
            return frame.clone();
        }
        // Pollers and new SSE subscribers share the same heavy JSON payload.
        let mut event = Vec::new();
        write!(event, "id: {}\ndata: ", self.version).unwrap();
        let start = event.len();
        serde_json::to_writer(&mut event, &self.full(true))
            .expect("serializing a snapshot to memory");
        let end = event.len();
        event.extend_from_slice(b"\n\n");
        let frame = FullFrame {
            version: self.version,
            event: event.into(),
            payload: start..end,
        };
        *cached = Some(frame.clone());
        frame
    }

    fn frame(&self, previous: Option<&Cursor>, incremental: bool) -> Bytes {
        let Some(previous) = previous else {
            return self.full_frame().event;
        };
        let status = self.status.as_object().unwrap();
        let old = previous.status.as_object().unwrap();
        if old.keys().any(|key| !status.contains_key(key)) {
            return self.full_frame().event;
        }
        let status: BTreeMap<_, _> = status
            .iter()
            .filter(|&(key, value)| old.get(key) != Some(value))
            .collect();
        let library_changed = self.library.changed > previous.version;
        let items_changed = |index: usize| self.library.items_changed[index] > previous.version;
        let queue_changed = self.status["active_playlist"] != previous.status["active_playlist"]
            || self.active.is_some_and(items_changed);
        let patch = StateView {
            status,
            queue: queue_changed.then(|| self.queue()),
            playlists: (library_changed && !incremental).then(|| self.lists()),
            cache_downloads: (self.cache_changed > previous.version)
                .then_some(&*self.cache_downloads),
            playlist_delta: (library_changed && incremental).then(|| {
                self.lists()
                    .iter()
                    .enumerate()
                    .map(|(index, list)| PlaylistDelta {
                        key: &list["key"],
                        name: &list["name"],
                        items: if !items_changed(index) {
                            None
                        } else if queue_changed && self.active == Some(index) {
                            Some(&NULL)
                        } else {
                            Some(&list["items"])
                        },
                    })
                    .collect()
            }),
        };
        patch_frame(previous.version, self.version, &patch)
    }
}

struct Cursor {
    version: u64,
    status: Arc<Value>,
}

fn patch_frame(base: u64, version: u64, body: &impl Serialize) -> Bytes {
    let mut frame = Vec::new();
    write!(frame, "event: patch\nid: {base}:{version}\ndata: ").unwrap();
    finish_frame(frame, body)
}

fn event_frame(name: &str, body: &impl Serialize) -> Bytes {
    let mut frame = Vec::new();
    write!(frame, "event: {name}\ndata: ").unwrap();
    finish_frame(frame, body)
}

fn finish_frame(frame: Vec<u8>, body: &impl Serialize) -> Bytes {
    presence::finish_sse_frame(frame, |out| serde_json::to_writer(out, body))
}

pub(crate) struct Publisher {
    device: Value,
    snapshots: watch::Sender<Snapshot>,
    images: watch::Sender<Option<(Instant, Bytes)>>,
    cache_downloads: Arc<Value>,
}

#[derive(Clone)]
pub(crate) struct Web {
    pub(crate) tx: mpsc::Sender<Message>,
    state: watch::Receiver<Snapshot>,
    image: watch::Receiver<Option<(Instant, Bytes)>>,
    capture: Arc<tokio::sync::Mutex<()>>,
    shared: Arc<Shared>,
    clients: Arc<Mutex<Clients>>,
    photos: Photos,
    listener: CancellationToken,
    pub(crate) kodi_music: Arc<Mutex<Option<remote::KodiMusicSelection>>>,
}

struct Shared {
    activity: Activity,
    requests: Semaphore,
    budget: Mutex<Budget>,
    verified_host: Mutex<Option<Box<str>>>,
}

pub(crate) fn channels(
    mut device: Value,
    tx: mpsc::Sender<Message>,
    backend: Photos,
) -> (Publisher, Web) {
    let fields = device.as_object_mut().expect("Android capability object");
    if let Some(version) = fields.insert("android".into(), Value::Bool(true))
        && version.is_string()
    {
        fields.entry("android_version").or_insert(version);
    }
    if let Some(codecs) = fields.get_mut("codecs").and_then(Value::as_array_mut) {
        for codec in codecs {
            if let Some(label) = codec.as_str().filter(|label| label.contains(" · tunnel")) {
                *codec = Value::String(label.replace(" · tunnel", ""));
            }
        }
    }
    let cache_downloads = Arc::new(json!({}));
    let (snapshots, state) = watch::channel(Snapshot {
        version: 0,
        status: Arc::new(json!({})),
        active: None,
        cache_downloads: cache_downloads.clone(),
        cache_changed: 0,
        library: Arc::new(Library {
            token: String::new(),
            value: EMPTY.clone(),
            changed: 0,
            items_changed: Vec::new(),
            full: Mutex::default(),
        }),
    });
    let (images, image) = watch::channel(None);
    (
        Publisher {
            device,
            snapshots,
            images,
            cache_downloads,
        },
        Web {
            tx,
            state,
            image,
            capture: Arc::default(),
            photos: backend,
            clients: Arc::default(),
            listener: CancellationToken::new(),
            kodi_music: Arc::default(),
            shared: Arc::new(Shared {
                activity: Activity::default(),
                requests: Semaphore::new(24),
                budget: Mutex::new(Budget {
                    tokens: Budget::BURST,
                    updated: Instant::now(),
                }),
                verified_host: Mutex::default(),
            }),
        },
    )
}

impl Publisher {
    pub(crate) fn refresh_cache(&mut self, queue: &Queue) {
        if let Some(downloads) = queue.cache_downloads()
            && downloads != self.cache_downloads.as_ref()
        {
            self.cache_downloads = Arc::new(downloads.clone());
        }
    }

    pub(crate) fn update(
        &mut self,
        queue: &Queue,
        dirty: bool,
        error: Option<&str>,
    ) -> anyhow::Result<bool> {
        let previous = self.snapshots.borrow().clone();
        let mut status = queue.telemetry_without_cache_maps();
        if let Some(error) = error {
            status["error"] = Value::String(error.to_owned());
            status["message"] = status["error"].clone();
        }
        if ["current", "active_playlist", "mode", "presentation"]
            .into_iter()
            .any(|key| status.get(key) != previous.status.get(key))
        {
            self.images.send_replace(None);
        }
        let playing = status["playing"] == true;
        let version = previous.version + 1;
        let mut library = previous.library;
        if dirty {
            let value = queue.playlists();
            if value != library.value {
                let old: BTreeMap<_, _> = library
                    .value
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(&library.items_changed)
                    .map(|(list, &stamp)| (list["key"].as_str(), (&list["items"], stamp)))
                    .collect();
                let items_changed = value
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|list| match old.get(&list["key"].as_str()) {
                        Some(&(items, stamp)) if *items == list["items"] => stamp,
                        _ => version,
                    })
                    .collect();
                library = Arc::new(Library {
                    token: format!("{:016x}", rand::random::<u64>()),
                    changed: version,
                    value,
                    items_changed,
                    full: Mutex::default(),
                });
            }
        }
        status["device"] = self.device.clone();
        if let Some(tools) = self.device.get("tools") {
            status["tools"] = tools.clone();
        }
        status["library"] = json!(library.token);
        let cache_dirty = !Arc::ptr_eq(&previous.cache_downloads, &self.cache_downloads);
        let status_dirty = status != *previous.status;
        if !cache_dirty && !status_dirty {
            return Ok(playing);
        }
        let active = if library.changed == version
            || status["active_playlist"] != previous.status["active_playlist"]
        {
            library
                .value
                .as_array()
                .unwrap()
                .iter()
                .position(|list| list["key"] == status["active_playlist"])
        } else {
            previous.active
        };
        self.snapshots.send_replace(Snapshot {
            version,
            status: if status_dirty {
                Arc::new(status)
            } else {
                previous.status
            },
            library,
            active,
            cache_downloads: self.cache_downloads.clone(),
            cache_changed: if cache_dirty {
                version
            } else {
                previous.cache_changed
            },
        });
        Ok(playing)
    }

    pub(crate) fn image(&self, image: Bytes) {
        // An empty completion (for example after Home) must wake the waiter too.
        self.images.send_replace(Some((Instant::now(), image)));
    }
}

async fn send(web: &Web, command: Value) -> HttpResult<Value> {
    let result = web.call(command).await?;
    Ok(if result.is_null() { json!({}) } else { result })
}

impl Web {
    // The caller supplies only the normalized name confirmed for the bound LAN address.
    pub(super) fn set_verified_host(&self, name: Option<&str>) {
        let mut current = self.shared.verified_host.lock().unwrap();
        if current.as_deref() != name {
            *current = name.map(Box::from);
        }
    }

    pub(crate) fn client_count(&self) -> watch::Receiver<usize> {
        self.clients.lock().unwrap().count()
    }

    pub(crate) fn remote_snapshots(&self) -> watch::Receiver<Snapshot> {
        self.state.clone()
    }

    pub(crate) fn remote_snapshot(&self) -> Snapshot {
        self.state.borrow().clone()
    }

    pub(crate) fn listener(&self) -> CancellationToken {
        self.listener.clone()
    }

    pub(crate) async fn request(&self, command: Value) -> Result<Value, String> {
        self.call(command).await.map_err(|error| error.1)
    }

    pub(crate) fn remote_permit(&self) -> Result<SemaphorePermit<'_>, StatusCode> {
        self.permit().map_err(|error| error.0)
    }

    async fn call(&self, mut command: Value) -> HttpResult<Value> {
        if command["op"] != "remote" {
            return self.submit(command).await;
        }
        // The TV knows which menu is open. Apply its resolved action through
        // the actor for both the browser remote and native compatibility APIs.
        let client = command["_client"].take();
        let mut response = self.submit(command).await?;
        if let Some(mut action) = response.get_mut("resolved_action").map(Value::take) {
            action["_client"] = client;
            let mut receipt = self.submit(action.clone()).await?;
            receipt["resolved_action"] = action;
            return Ok(receipt);
        }
        Ok(response)
    }

    async fn submit(&self, command: Value) -> HttpResult<Value> {
        let wait = match command["op"].as_str() {
            Some("cache_export") => 90,
            Some("import" | "playlist_import") => 88,
            Some("add") if command["playlist"] == true => 88,
            Some("preview") => 15,
            _ => 5,
        };
        let (reply, result) = tokio::sync::oneshot::channel();
        self.tx
            .try_send(Message::Request(command, reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ApiError::busy(),
                mpsc::error::TrySendError::Closed(_) => ApiError::unavailable(),
            })?;
        timeout(Duration::from_secs(wait), result)
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "The playback controller did not respond in time",
                )
            })?
            .map_err(|_| ApiError::unavailable())?
            .map_err(ApiError::bad)
    }

    fn permit(&self) -> HttpResult<SemaphorePermit<'_>> {
        let permit = self
            .shared
            .requests
            .try_acquire()
            .map_err(|_| ApiError::busy())?;
        self.shared.budget.lock().unwrap().take(Instant::now())?;
        Ok(permit)
    }

    pub(crate) async fn screenshot(&self) -> Option<Bytes> {
        self.capture(Duration::from_secs(8)).await
    }

    async fn capture(&self, max_age: Duration) -> Option<Bytes> {
        let mut image = self.image.clone();
        let requested = Instant::now();
        // Only one PixelCopy/artwork job at a time; requests already waiting
        // for its result can reuse the new sample even for a manual refresh.
        timeout(Duration::from_secs(3), async {
            let _capture = self.capture.lock().await;
            if let Some((at, bytes)) = image.borrow_and_update().as_ref()
                && !bytes.is_empty()
                && requested.saturating_duration_since(*at) <= max_age
            {
                return Some(bytes.clone());
            }
            self.tx
                .try_send(Message::Command(json!({"op":"capture"})))
                .ok()?;
            loop {
                image.changed().await.ok()?;
                if let Some((_, bytes)) = image.borrow_and_update().as_ref() {
                    return (!bytes.is_empty()).then(|| bytes.clone());
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    pub(crate) fn record_activity(
        &self,
        actor: &'static str,
        command: &Value,
        receipt: Option<&Value>,
    ) {
        let client = if actor == "TV remote" {
            Actor::Tv
        } else {
            Actor::Remote(actor)
        };
        let snap = self.state.borrow().clone();
        if let Some(command) = resolved(command, receipt)
            && let Some(action) = describe(command, &snap)
            && let Some(label) = action.finish(receipt.and_then(Value::as_object), &snap)
        {
            self.shared.activity.record(
                client,
                label,
                receipt.is_none(),
                receipt.and_then(|r| r.get("undo_token")),
            );
        }
    }
}

fn playlist_title<'a>(snapshot: &'a Snapshot, key: &str) -> Option<&'a str> {
    snapshot.lists().iter().find(|list| list["key"] == key)?["name"].as_str()
}

fn resolved<'a>(command: &'a Value, receipt: Option<&'a Value>) -> Option<&'a Value> {
    if command["op"] == "remote" {
        receipt?.get("resolved_action")
    } else {
        Some(command)
    }
}

fn describe(command: &Value, snapshot: &Snapshot) -> Option<Action> {
    if command["op"] != "kodi_playlist" {
        return Action::new(command, snapshot);
    }
    let list = || {
        labels::playlist_label(
            snapshot,
            match text(command, "playlist") {
                "" | "queue" => snapshot.active_playlist(),
                key => key,
            },
        )
    };
    Some(Action::plain(match text(command, "action") {
        "add" if command["before"].is_string() => {
            let count = command["urls"].as_array().map_or(0, Vec::len);
            format!("Insert {} in {}", labels::clips(count as u64), list())
        }
        "add" => format!("Add media to {}", list()),
        "swap" => format!("Reorder {}", list()),
        "open" => format!(
            "Play {}",
            labels::playlist_label(snapshot, text(command, "target"))
        ),
        "remove" => format!("Remove clip from {}", list()),
        "clear" => format!("Clear {}", list()),
        "shuffle" => format!("Shuffle {}", list()),
        "repeat" => format!("Change playback rules for {}", list()),
        _ => return None,
    }))
}

#[derive(Deserialize)]
struct EventOptions {
    lists: Option<u8>,
}

async fn events(
    State(web): State<Web>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(options): Query<EventOptions>,
    headers: HeaderMap,
) -> HttpResult<Response> {
    let (connection, identity, mut clients) =
        ClientConnection::join(web.clients.clone(), peer.ip(), &headers)?;
    let mut activity = web.shared.activity.subscribe();
    let mut snapshots = web.remote_snapshots();
    let stop = web.listener();
    let stream = async_stream::stream! {
        let _connection = connection;
        yield Ok::<_, Infallible>(identity);
        let frame = clients.borrow_and_update().clone();
        yield Ok(frame);
        let frame = activity.borrow_and_update().clone();
        yield Ok(frame);
        let mut cursor: Option<Cursor> = None;
        let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let frame = {
                let snap = snapshots.borrow_and_update().clone();
                let frame = snap.frame(cursor.as_ref(), options.lists == Some(1));
                cursor = Some(Cursor { version: snap.version, status: snap.status });
                frame
            };
            yield Ok(frame);
            loop {
                let frame = tokio::select! {
                    _ = stop.cancelled() => return,
                    update = snapshots.changed() => {
                        if update.is_err() { return; }
                        break;
                    }
                    Ok(()) = clients.changed() => clients.borrow_and_update().clone(),
                    Ok(()) = activity.changed() => activity.borrow_and_update().clone(),
                    _ = heartbeat.tick() => event_frame("heartbeat", &cursor.as_ref().unwrap().version),
                };
                yield Ok(frame);
            }
        }
    };
    Ok((
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

#[derive(Deserialize)]
struct StateOptions {
    library: Option<String>,
}

async fn state(State(web): State<Web>, Query(query): Query<StateOptions>) -> Response {
    let snap = web.state.borrow().clone();
    if query.library.as_deref() == Some(snap.library.token.as_str()) {
        return Json(snap.full(false)).into_response();
    }
    let full = snap.full_frame();
    (
        [(header::CONTENT_TYPE, "application/json")],
        full.event.slice(full.payload),
    )
        .into_response()
}

fn jpeg(bytes: Bytes) -> Response {
    ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response()
}

async fn screen(State(web): State<Web>) -> HttpResult<Response> {
    let _permit = web.permit()?;
    Ok(web
        .screenshot()
        .await
        .map_or_else(|| StatusCode::NO_CONTENT.into_response(), jpeg))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureOptions {
    #[serde(default)]
    preview: bool,
}

async fn capture_screen(State(web): State<Web>, req: Request) -> HttpResult<Response> {
    let _permit = web.permit()?;
    let CaptureOptions { preview } = read_json(&web, req).await?;
    if let Some(bytes) = web
        .capture(if preview {
            Duration::from_secs(1)
        } else {
            Duration::ZERO
        })
        .await
    {
        return Ok(jpeg(bytes));
    }
    let mut response = ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "TV capture is not ready. Check that the player is running.",
    )
    .into_response();
    if preview {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    Ok(response)
}

async fn read_json<T: serde::de::DeserializeOwned>(web: &Web, req: Request) -> HttpResult<T> {
    if !single_header(req.headers(), header::CONTENT_TYPE)?.is_some_and(|ty| {
        ty.split(';')
            .next()
            .is_some_and(|ty| ty.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        ));
    }
    let Json(value) = timeout(Duration::from_secs(10), Json::<T>::from_request(req, web))
        .await
        .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "Timed out reading the command"))?
        .map_err(|error| ApiError::new(error.status(), error.body_text()))?;
    Ok(value)
}

fn public_command(op: &str) -> bool {
    matches!(
        op,
        "prime" | "tv_power" | "photo" | "add" | "preview" | "preload" | "stream_details"
        | "stream_edit" | "stream_refresh" | "stream_profiles" | "camera_discover" | "camera_profiles"
        | "ratings" | "tracks" | "audio_track" | "subtitle" | "cancel_import" | "play"
        | "playlist_play" | "shuffle" | "playlist_options" | "reset_plays" | "reset_position"
        | "set_mute" | "pause" | "toggle" | "next" | "previous" | "stop" | "seek" | "remote"
        | "settings" | "remove" | "remove_many" | "copy" | "move" | "clear" | "undo" | "redo"
        | "undo_skip" | "playlist_import" | "playlist_create" | "playlist_rename" | "playlist_delete"
        | "playlist_duplicate" | "playlist_enqueue" | "import" | "clear_cache" | "probe" | "benchmark"
        | "cancel_benchmark"
        // Android clients predating the shared controller.
        | "create" | "rename" | "delete" | "resume" | "volume" | "mode" | "prefer_sdr" | "repeat" | "subtitles"
    )
}

async fn command(
    State(web): State<Web>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> HttpResult<Json<Value>> {
    let _permit = web.permit()?;
    let claimed = claimed_client(req.headers());
    let name = client_name(req.headers());
    let mut value: Value = read_json(&web, req).await?;
    if !value["op"].as_str().is_some_and(public_command) {
        return Err(ApiError::bad("Unknown command"));
    }
    let fields = value.as_object_mut().unwrap();
    fields.retain(|key, _| !key.starts_with('_') && key != "immich_import");
    let remote = value["op"] == "remote";
    let initial_action = {
        let snap = web.state.borrow().clone();
        describe(&value, &snap)
    };
    let actor = (initial_action.is_some() || remote)
        .then(|| web.clients.lock().unwrap().actor(claimed, name, peer.ip()));
    if let Some(client) = &actor {
        value["_client"] = Value::String(client.label());
    }
    let outcome = async {
        if value["op"] == "ratings" {
            let snap = web.state.borrow().clone();
            return crate::engagement::ratings(&snap, &value)
                .await
                .map_err(|(status, error)| ApiError::new(status, error));
        }
        if let Some(result) = crate::live::command(&web, &value).await {
            return result.map_err(|(status, error)| ApiError::new(status, error));
        }
        if value["op"] == "import" && value.get("text").is_some() {
            crate::photos::prepare_playlist_import(&mut value, &web.photos)
                .await
                .map_err(|error| ApiError::bad(error.to_string()))?;
        }
        let clear_cache = value["op"] == "clear_cache";
        let result = web.call(value).await?;
        if clear_cache && result["ok"] != false {
            web.photos.clear_photo_cache().await.map_err(|_| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not update Immich data or cache",
                )
            })?;
        }
        Ok(result)
    }
    .await;
    let receipt = outcome.as_ref().ok();
    let snap = web.state.borrow().clone();
    let action = if remote {
        receipt
            .and_then(|result| result.get("resolved_action"))
            .and_then(|resolved| describe(resolved, &snap))
    } else {
        initial_action
    };
    if let Some(client) = actor
        && let Some(label) =
            action.and_then(|a| a.finish(receipt.and_then(Value::as_object), &snap))
    {
        web.shared.activity.record(
            client,
            label,
            outcome.is_err(),
            receipt.and_then(|r| r.get("undo_token")),
        );
    }
    let mut result = match outcome? {
        Value::Object(object) => object,
        Value::Null => Default::default(),
        _ => {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid command result",
            ));
        }
    };
    result.remove("resolved_action");
    result.entry("ok").or_insert(Value::Bool(true));
    Ok(Json(Value::Object(result)))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExportFormat {
    Json,
    M3u,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportQuery {
    format: ExportFormat,
    #[serde(default)]
    key: String,
}

async fn export(
    State(web): State<Web>,
    query: Result<Query<ExportQuery>, QueryRejection>,
) -> HttpResult<Response> {
    let Query(query) = query.map_err(|error| ApiError::bad(error.body_text()))?;
    if query.key.len() > 64
        || !query
            .key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ApiError::bad("Invalid entry or playlist key"));
    }
    let _permit = web.permit()?;
    let (format, content_type, filename) = match query.format {
        ExportFormat::Json => (
            "json",
            "application/json; charset=utf-8",
            "attachment; filename=\"lineup-playlists.json\"",
        ),
        ExportFormat::M3u => (
            "m3u",
            "audio/x-mpegurl; charset=utf-8",
            "attachment; filename=\"lineup-playlists.m3u8\"",
        ),
    };
    let Value::String(document) = web
        .call(json!({"op":"export","format":format,"key":query.key}))
        .await?
    else {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid playlist export",
        ));
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, filename),
        ],
        document,
    )
        .into_response())
}

#[derive(Clone)]
struct Boundary {
    address: Arc<str>,
    shared: Arc<Shared>,
    listener: CancellationToken,
}

impl Boundary {
    fn accepts(&self, host: &str) -> bool {
        if host == self.address.as_ref() {
            return true;
        }
        let Some((name, port)) = host.rsplit_once(':') else {
            return false;
        };
        let (_, listen_port) = self.address.rsplit_once(':').unwrap();
        port == listen_port
            && self
                .shared
                .verified_host
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|verified| name.eq_ignore_ascii_case(verified))
    }
}

async fn boundary(
    State(policy): State<Boundary>,
    req: Request,
    next: Next,
) -> HttpResult<Response> {
    let listener = &policy.listener;
    let stopped = || {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "The playback controller is unavailable",
        )
    };
    if listener.is_cancelled() {
        return Err(stopped());
    }
    let headers = req.headers();
    let host = single_header(headers, header::HOST)?
        .filter(|host| {
            policy.accepts(host)
                && req
                    .uri()
                    .authority()
                    .is_none_or(|authority| authority.as_str().eq_ignore_ascii_case(host))
        })
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "Unrecognized Host"))?;
    if req
        .uri()
        .scheme_str()
        .is_some_and(|scheme| scheme != "http")
    {
        return Err(ApiError::bad("Invalid HTTP scheme"));
    }
    let origin = single_header(headers, header::ORIGIN)?;
    if origin.is_some_and(|origin| {
        !origin
            .strip_prefix("http://")
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
    }) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Origin must match the controller address",
        ));
    }
    let path = req.uri().path();
    let remote = path == "/jsonrpc"
        || (matches!(*req.method(), Method::GET | Method::HEAD) && remote::allows_native_get(path));
    let site = single_header(headers, HeaderName::from_static("sec-fetch-site"))?;
    if remote
        && (site.is_some_and(|site| !matches!(site, "same-origin" | "none"))
            || (origin.is_none() && headers.contains_key(header::REFERER)))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Use a native remote or the same origin",
        ));
    }
    // Native QA clients predate Origin on the Android JSON command and
    // capture endpoints. Other browser writes need Origin even if Fetch
    // Metadata is unavailable (for example plain HTTP on a TV's LAN).
    let legacy_json = matches!(path, "/api/command" | "/api/screen")
        && site.is_none()
        && !headers.contains_key(header::REFERER);
    if !remote
        && req.method() == Method::POST
        && (site.is_some_and(|site| site != "same-origin") || (origin.is_none() && !legacy_json))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "A same-origin request is required",
        ));
    }
    tokio::select! {
        biased;
        _ = listener.cancelled() => Err(stopped()),
        response = next.run(req) => Ok(response),
    }
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob: data: https://i.ytimg.com https://i1.ytimg.com https://i2.ytimg.com https://i3.ytimg.com https://i4.ytimg.com; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn asset(req: Request) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    let path = match req.uri().path() {
        "/" => "index.html",
        path => &path[1..],
    };
    if path.split('/').any(|p| p.starts_with('.') || p.is_empty()) || path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let media_type = match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("txt") => "text/plain; charset=utf-8",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(file) = ASSETS.get_file(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let contents = file.contents();
    let mut response = if req.method() == Method::HEAD {
        ().into_response()
    } else {
        contents.into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(contents.len()));
    response
}

const CONTROLLER_PORTS: RangeInclusive<u16> = 8080..=8099;

async fn choose_port<T>(
    preferred: Option<u16>,
    mut bind: impl AsyncFnMut(u16) -> io::Result<T>,
) -> io::Result<T> {
    for port in preferred
        .into_iter()
        .chain(CONTROLLER_PORTS.filter(|&port| Some(port) != preferred))
    {
        match bind(port).await {
            Err(error) if error.kind() == ErrorKind::AddrInUse => continue,
            result => return result,
        }
    }
    bind(0).await
}

async fn bind_controller<T>(
    dir: &Path,
    bind: impl AsyncFnMut(u16) -> io::Result<(u16, T)>,
) -> anyhow::Result<T> {
    let path = dir.join("controller-port");
    let preferred = match fs::read_to_string(&path) {
        Ok(value) => Some(
            value
                .trim()
                .parse::<NonZeroU16>()
                .context("Read saved controller port")?
                .get(),
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("Open saved controller port"),
    };
    let (port, listener) = choose_port(preferred, bind).await?;
    if Some(port) != preferred {
        let save = || -> io::Result<()> {
            let temp = path.with_extension("tmp");
            let mut file = File::create(&temp)?;
            writeln!(file, "{port}")?;
            file.sync_all()?;
            fs::rename(temp, path)?;
            File::open(dir)?.sync_all()
        };
        save().context("Save controller port")?;
    }
    Ok(listener)
}

const KODI_HTTP_PORT: u16 = 8080;
const KODI_TCP_PORT: u16 = 9090;

#[derive(Default)]
struct KodiSockets {
    http: Option<(TcpListener, SocketAddr)>,
    notifications: Option<(TcpListener, SocketAddr)>,
}

impl KodiSockets {
    async fn bind(primary: SocketAddrV4, http_port: u16, tcp_port: u16) -> anyhow::Result<Self> {
        async fn secondary(
            primary: SocketAddrV4,
            port: u16,
            service: &str,
        ) -> anyhow::Result<Option<(TcpListener, SocketAddr)>> {
            if port == primary.port() {
                return Ok(None);
            }
            let address = SocketAddrV4::new(*primary.ip(), port);
            let listener = TcpListener::bind(address)
                .await
                .with_context(|| format!("Cannot bind Kodi {service} at {address}"))?;
            let address = listener.local_addr()?;
            Ok(Some((listener, address)))
        }

        // A stock remote uses both default ports on the same host. Do not
        // publish half a pair that might point it at two different players.
        Ok(Self {
            http: secondary(primary, http_port, "HTTP").await?,
            notifications: secondary(primary, tcp_port, "notifications").await?,
        })
    }

    async fn serve(self, mut web: Web) {
        if self.http.is_none() && self.notifications.is_none() {
            return;
        }
        let stop = web.listener.child_token();
        let _close = stop.clone().drop_guard();
        web.listener = stop.clone();

        let http = async {
            if let Some((listener, addr)) = self.http {
                let app = with_http_policy(remote::kodi_routes(), addr, web.clone());
                axum::serve(remote::ScopedListener::new(listener, stop.clone()), app).await
            } else {
                std::future::pending().await
            }
        };
        let notifications = async {
            if let Some((listener, addr)) = self.notifications {
                let ws = with_http_policy(remote::kodi_ws_routes(), addr, web.clone());
                remote::serve_kodi_tcp(listener, web.clone(), ws).await
            } else {
                std::future::pending().await
            }
        };
        // If either optional listener exits, retire the pair together, but
        // leave the primary controller running.
        let (service, result) = tokio::select! {
            result = http => ("HTTP", result),
            result = notifications => ("notifications", result),
        };
        if let Err(error) = result {
            listener_warning(format!("Kodi {service} listener stopped: {error}"));
        }
    }
}

#[cfg(target_os = "android")]
fn listener_warning(message: String) {
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(
            priority: i32,
            tag: *const libc::c_char,
            text: *const libc::c_char,
        ) -> i32;
    }
    if let Ok(message) = std::ffi::CString::new(message) {
        unsafe { __android_log_write(5, c"LineUpController".as_ptr(), message.as_ptr()) };
    }
}

#[cfg(not(target_os = "android"))]
fn listener_warning(message: String) {
    eprintln!("{message}");
}

pub(crate) struct Server {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl Server {
    pub(crate) fn abort(&self) {
        self.stop.cancel();
        self.task.abort();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.abort();
    }
}

pub(crate) async fn serve(
    dir: &Path,
    ip: Ipv4Addr,
    web: Web,
) -> anyhow::Result<(String, Server)> {
    anyhow::ensure!(
        ip.is_private() || ip.is_loopback(),
        "Choose a private LAN address"
    );
    let (listener, addr) = bind_controller(dir, async |port| {
        let listener = TcpListener::bind(SocketAddrV4::new(ip, port)).await?;
        let addr = listener.local_addr()?;
        Ok((addr.port(), (listener, addr)))
    })
    .await?;
    let kodi = if ip.is_private() {
        let primary = SocketAddrV4::new(ip, addr.port());
        if addr.port() == KODI_TCP_PORT {
            listener_warning(format!(
                "Controller already owns {addr}; Kodi WebSocket is available but raw Kodi TCP is not"
            ));
        }
        match KodiSockets::bind(primary, KODI_HTTP_PORT, KODI_TCP_PORT).await {
            Ok(kodi) => kodi,
            Err(error) => {
                listener_warning(format!(
                    "{error:#}; the controller remains available at {addr}"
                ));
                KodiSockets::default()
            }
        }
    } else {
        // Loopback is a fallback for the controller, not an advertised LAN remote.
        KodiSockets::default()
    };
    Ok((format!("http://{addr}/"), start(listener, addr, web, kodi)))
}

fn with_http_policy(routes: Router<Web>, addr: SocketAddr, web: Web) -> Router {
    let policy = Boundary {
        address: Arc::from(addr.to_string()),
        shared: web.shared.clone(),
        listener: web.listener(),
    };
    routes
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(policy, boundary))
        .layer(middleware::from_fn(security_headers))
        .with_state(web)
}

fn start(listener: TcpListener, addr: SocketAddr, mut web: Web, kodi: KodiSockets) -> Server {
    let stop = CancellationToken::new();
    web.listener = stop.clone();
    // Clearing or staging music in the old listener generation must not
    // change what a client of the new LAN address opens.
    web.kodi_music = Arc::default();
    let routes = Router::new()
        .route("/api/command", post(command))
        .route("/api/state", get(state))
        .route("/api/screen", get(screen).post(capture_screen))
        .route("/api/screen.jpg", get(screen))
        .route("/api/export", get(export))
        .route(
            "/api/events",
            get(events).head(|| async { ([(header::CONTENT_TYPE, "text/event-stream")], ()) }),
        )
        .merge(photo_routes::routes())
        .merge(crate::download::routes())
        .merge(crate::live::routes())
        .merge(remote::routes())
        .fallback(asset);
    let app = with_http_policy(routes, addr, web.clone());
    let transport = remote::ScopedListener::new(listener, stop.clone());
    let close = stop.clone().drop_guard();
    let task = tokio::spawn(async move {
        let _close = close;
        // TapIo provides Axum's SocketAddr ConnectInfo for custom listeners.
        let primary = async {
            axum::serve(
                transport.tap_io(|_| {}),
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
        };
        tokio::pin!(primary);
        let result = tokio::select! {
            result = &mut primary => result,
            () = kodi.serve(web) => primary.await,
        };
        if let Err(error) = result {
            listener_warning(format!("Controller listener at {addr} stopped: {error}"));
        }
    });
    Server { stop, task }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use std::path::PathBuf;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
    };
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{self, client::IntoClientRequest},
    };

    #[test]
    fn coalesced_patch_keeps_earlier_library_edits_and_reuses_active_items() {
        let snapshot = Snapshot {
            version: 7,
            status: Arc::new(json!({"active_playlist":"b","player":{"position":8.0}})),
            cache_downloads: Arc::new(json!({"video-id":{"kind":"video","height":720}})),
            cache_changed: 4,
            library: Arc::new(Library {
                token: "new".into(),
                value: json!([
                    {"key":"b", "name":"Playing", "items":[{"key":"clip-2"}]},
                    {"key":"a", "name":"Renamed", "items":[{"key":"clip-1"}]}
                ]),
                changed: 6,
                items_changed: vec![5, 1],
                full: Mutex::default(),
            }),
            active: Some(0),
        };
        let cursor = Cursor {
            version: 3,
            status: Arc::new(json!({"active_playlist":"a","player":{"position":0.0}})),
        };
        let frame = snapshot.frame(Some(&cursor), true);
        let (prefix, data) = std::str::from_utf8(&frame)
            .unwrap()
            .split_once("\ndata: ")
            .unwrap();
        assert_eq!(prefix, "event: patch\nid: 3:7");
        assert_eq!(
            serde_json::from_str::<Value>(data).unwrap(),
            json!({
                "active_playlist":"b",
                "player":{"position":8.0},
                "queue":[{"key":"clip-2"}],
                "cache_downloads":{"video-id":{"kind":"video","height":720}},
                "playlist_delta":[
                    {"key":"b","name":"Playing","items":null},
                    {"key":"a","name":"Renamed"}
                ]
            })
        );
    }

    #[test]
    fn disappearing_telemetry_uses_replacement_not_a_sticky_patch() {
        let snapshot = Snapshot {
            version: 4,
            status: Arc::new(json!({"current":null})),
            cache_downloads: Arc::new(json!({})),
            cache_changed: 0,
            library: Arc::new(Library {
                token: "same".into(),
                value: EMPTY.clone(),
                changed: 1,
                items_changed: Vec::new(),
                full: Mutex::default(),
            }),
            active: None,
        };
        let cursor = Cursor {
            version: 3,
            status: Arc::new(json!({"current":null,"message":"An earlier status"})),
        };
        let frame = snapshot.frame(Some(&cursor), true);
        let (prefix, data) = std::str::from_utf8(&frame)
            .unwrap()
            .split_once("\ndata: ")
            .unwrap();
        assert_eq!(prefix, "id: 4");
        assert_eq!(
            serde_json::from_str::<Value>(data).unwrap(),
            json!({"current":null,"queue":[],"playlists":[],"cache_downloads":{}})
        );
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("lineup-tv-port-{:016x}", rand::random::<u64>()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn remembers_fallback_even_when_default_becomes_free() {
        let dir = TestDir::new();
        let mut attempts = Vec::new();
        let port = bind_controller(&dir.0, async |port| {
            attempts.push(port);
            match port {
                8080 => Err(ErrorKind::AddrInUse.into()),
                _ => Ok((port, port)),
            }
        })
        .await
        .unwrap();
        assert_eq!(port, 8081);
        assert_eq!(attempts, [8080, 8081]);

        attempts.clear();
        let port = bind_controller(&dir.0, async |port| {
            attempts.push(port);
            Ok((port, port))
        })
        .await
        .unwrap();
        assert_eq!(port, 8081);
        assert_eq!(attempts, [8081]);
    }

    #[tokio::test]
    async fn exhausted_range_uses_and_remembers_an_ephemeral_port() {
        let dir = TestDir::new();
        let mut attempts = Vec::new();
        let port = bind_controller(&dir.0, async |port| {
            attempts.push(port);
            match port {
                0 => Ok((49152, 49152)),
                _ => Err(ErrorKind::AddrInUse.into()),
            }
        })
        .await
        .unwrap();
        assert_eq!(port, 49152);
        assert!(attempts.into_iter().eq((8080..=8099).chain([0])));

        let port = bind_controller(&dir.0, async |port| Ok((port, port)))
            .await
            .unwrap();
        assert_eq!(port, 49152);
    }

    #[tokio::test]
    async fn replaces_a_remembered_port_held_by_another_listener() {
        let dir = TestDir::new();
        let ip = Ipv4Addr::LOCALHOST;
        let occupied = TcpListener::bind((ip, 0)).await.unwrap();
        let blocked = occupied.local_addr().unwrap().port();
        let path = dir.0.join("controller-port");
        fs::write(&path, blocked.to_string()).unwrap();

        let (tx, _commands) = mpsc::channel(1);
        let (_, web) = channels(json!({}), tx, Photos::default());
        let (url, task) = serve(&dir.0, ip, web).await.unwrap();
        let port: u16 = fs::read_to_string(path).unwrap().trim().parse().unwrap();
        assert_ne!(port, blocked);
        assert_eq!(url, format!("http://{ip}:{port}/"));
        tokio::net::TcpStream::connect((ip, port)).await.unwrap();
        task.abort();
    }

    async fn loopback_listener() -> (TcpListener, SocketAddrV4) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!();
        };
        (listener, addr)
    }

    async fn http_status(
        addr: SocketAddrV4,
        target: &str,
        host: &str,
        origin: Option<&str>,
    ) -> u16 {
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let mut request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        if let Some(origin) = origin {
            request.push_str("Origin: ");
            request.push_str(origin);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut status = String::new();
        BufReader::new(socket).read_line(&mut status).await.unwrap();
        status
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }

    #[tokio::test]
    async fn verified_controller_host_matches_each_request_and_can_be_invalidated() {
        timeout(Duration::from_secs(3), async {
            let (listener, addr) = loopback_listener().await;
            let (tx, _commands) = mpsc::channel(1);
            let (_, web) = channels(json!({}), tx, Photos::default());
            let _server = start(listener, addr.into(), web.clone(), KodiSockets::default());
            let state = "/api/state";
            let name = "philips-tv.b.v";
            let port = addr.port();
            let ip = addr.to_string();
            let dns = format!("{name}:{port}");
            assert_eq!(http_status(addr, state, &dns, None).await, 403);

            web.set_verified_host(Some(name));
            let uppercase = dns.to_ascii_uppercase();
            let dns_origin = format!("http://{uppercase}");
            let ip_origin = format!("http://{ip}");
            let dns_target = format!("{dns_origin}{state}");
            let ip_target = format!("{ip_origin}{state}");
            let alias = format!("philips-tv.local:{port}");
            let wrong_port = format!("{name}:{}", if port == 8080 { 8081 } else { 8080 });
            let wrong_port_origin = format!("http://{wrong_port}");
            for (target, host, origin, expected) in [
                (state, dns.as_str(), Some(dns_origin.as_str()), 200),
                (&dns_target, &dns, Some(&dns_origin), 200),
                (&ip_target, &ip, Some(&ip_origin), 200),
                (state, &dns, Some(&ip_origin), 403),
                (state, &ip, Some(&dns_origin), 403),
                (state, &dns, Some(&wrong_port_origin), 403),
                (&ip_target, &dns, None, 403),
                (&dns_target, &ip, None, 403),
                (state, &alias, None, 403),
                (state, &wrong_port, None, 403),
                (state, name, None, 403),
            ] {
                assert_eq!(
                    http_status(addr, target, host, origin).await,
                    expected,
                    "{target} with Host {host} and Origin {origin:?}",
                );
            }

            web.set_verified_host(None);
            assert_eq!(http_status(addr, state, &dns, None).await, 403);
            assert_eq!(http_status(addr, state, &ip, None).await, 200);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn verified_host_uses_the_port_of_each_kodi_listener() {
        timeout(Duration::from_secs(3), async {
            let (primary, main) = loopback_listener().await;
            let kodi = KodiSockets::bind(main, 0, 0).await.unwrap();
            let http = kodi.http.as_ref().unwrap().1;
            let tcp = kodi.notifications.as_ref().unwrap().1;
            let (tx, _commands) = mpsc::channel(1);
            let (_, web) = channels(json!({}), tx, Photos::default());
            let _server = start(primary, main.into(), web.clone(), kodi);
            let name = "philips-tv.b.v";
            web.set_verified_host(Some(name));

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let rpc = format!("http://{http}/jsonrpc");
            let ping = json!({"jsonrpc":"2.0","id":1,"method":"JSONRPC.Ping"});
            let response = client
                .post(&rpc)
                .header(header::HOST, format!("{name}:{}", http.port()))
                .json(&ping)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"jsonrpc":"2.0","id":1,"result":"pong"}),
            );
            let response = client
                .post(&rpc)
                .header(header::HOST, format!("{name}:{}", main.port()))
                .json(&ping)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);

            let url = format!("ws://{tcp}/jsonrpc");
            let dns = format!("{name}:{}", tcp.port());
            let request = |origin: String| {
                let mut request = url.as_str().into_client_request().unwrap();
                request.headers_mut().insert(header::HOST, dns.parse().unwrap());
                request.headers_mut().insert(header::ORIGIN, origin.parse().unwrap());
                request
            };
            assert!(matches!(
                connect_async(request(format!("http://{tcp}"))).await,
                Err(tungstenite::Error::Http(response)) if response.status() == StatusCode::FORBIDDEN
            ));
            let (_ws, response) = connect_async(request(format!("http://{dns}"))).await.unwrap();
            assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn kodi_secondaries_reuse_the_primary_port_and_release_a_partial_pair() {
        let (_primary, main) = loopback_listener().await;
        let shared = KodiSockets::bind(main, main.port(), 0).await.unwrap();
        assert!(shared.http.is_none());
        assert_eq!(
            shared.notifications.unwrap().1.ip(),
            std::net::IpAddr::V4(*main.ip()),
        );

        let (_occupied, tcp) = loopback_listener().await;
        let (http_probe, http) = loopback_listener().await;
        drop(http_probe);
        let error = KodiSockets::bind(main, http.port(), tcp.port())
            .await
            .err()
            .expect("an existing listener must not be shared");
        assert!(
            error
                .to_string()
                .contains(&format!("Kodi notifications at {tcp}"))
        );
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::AddrInUse
        );
        TcpListener::bind(http).await.unwrap();
    }

    #[tokio::test]
    async fn kodi_pair_serves_native_clients_and_retires_in_flight_requests_on_rebind() {
        timeout(Duration::from_secs(3), async {
            let (primary, main) = loopback_listener().await;
            let kodi = KodiSockets::bind(main, 0, 0).await.unwrap();
            let http = kodi.http.as_ref().unwrap().1;
            let tcp = kodi.notifications.as_ref().unwrap().1;
            let (tx, mut commands) = mpsc::channel(4);
            let (_publisher, web) = channels(json!({}), tx, Photos::default());
            let mut old = start(primary, main.into(), web.clone(), kodi);

            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap();
            let rpc = format!("http://{http}/jsonrpc");
            let ping = json!({"jsonrpc":"2.0","id":1,"method":"JSONRPC.Ping"});
            let expected = json!({"jsonrpc":"2.0","id":1,"result":"pong"});
            let response = client.post(&rpc).json(&ping).send().await.unwrap();
            assert_eq!(response.json::<Value>().await.unwrap(), expected);
            let art = "image%3A%2F%2Flineup-youtube-abcdefghijk%2F";
            let response = client
                .get(format!("http://{http}/image/{art}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(
                response.headers()[header::LOCATION],
                "https://i.ytimg.com/vi/abcdefghijk/mqdefault.jpg"
            );
            let response = client
                .get(format!("http://{http}/api/state"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = client
                .post(&rpc)
                .header(header::HOST, main.to_string())
                .json(&ping)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);

            let url = format!("ws://{tcp}/jsonrpc");
            let mut wrong_origin = url.as_str().into_client_request().unwrap();
            wrong_origin
                .headers_mut()
                .insert(header::ORIGIN, format!("http://{main}").parse().unwrap());
            assert!(matches!(
                connect_async(wrong_origin).await,
                Err(tungstenite::Error::Http(response)) if response.status() == StatusCode::FORBIDDEN
            ));

            let mut request = url.into_client_request().unwrap();
            request.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_static("jsonrpc.xbmc.org"),
            );
            let (mut ws, response) = connect_async(request).await.unwrap();
            assert_eq!(
                response.headers()[header::SEC_WEBSOCKET_PROTOCOL],
                "jsonrpc.xbmc.org"
            );
            ws.send(tungstenite::Message::Text(ping.to_string().into()))
                .await
                .unwrap();
            let reply = ws.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap(),
                expected
            );

            let mut raw = BufReader::new(TcpStream::connect(tcp).await.unwrap());
            raw.get_mut()
                .write_all(ping.to_string().as_bytes())
                .await
                .unwrap();
            let mut body = Vec::new();
            raw.read_until(b'}', &mut body).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);

            let input = json!({"jsonrpc":"2.0","id":2,"method":"Input.Back"});
            ws.send(tungstenite::Message::Text(input.to_string().into()))
                .await
                .unwrap();
            let Message::Request(_, ws_reply) = commands.recv().await.unwrap() else {
                panic!("expected a WebSocket back command");
            };
            let in_flight = tokio::spawn(async move { client.post(&rpc).json(&input).send().await });
            let Message::Request(_, http_reply) = commands.recv().await.unwrap() else {
                panic!("expected an HTTP back command");
            };
            let (replacement, next) = loopback_listener().await;
            let kodi = KodiSockets::bind(next, 0, 0).await.unwrap();
            let next_tcp = kodi.notifications.as_ref().unwrap().1;
            let _new = start(replacement, next.into(), web, kodi);
            old.abort();
            assert!((&mut old.task).await.unwrap_err().is_cancelled());

            assert!(ws.next().await.is_none_or(|result| result.is_err()));
            assert!(ws_reply.is_closed());
            assert!(in_flight.await.unwrap().is_err());
            assert!(http_reply.is_closed());
            assert_eq!(raw.read(&mut [0]).await.unwrap(), 0);
            for address in [SocketAddr::V4(main), tcp, http] {
                assert!(TcpStream::connect(address).await.is_err(), "{address}");
            }

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let response = client
                .get(format!("http://{next}/api/state"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let (mut ws, _) = connect_async(format!("ws://{next_tcp}/jsonrpc"))
                .await
                .unwrap();
            ws.send(tungstenite::Message::Text(ping.to_string().into()))
                .await
                .unwrap();
            let reply = ws.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap(),
                expected
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn non_conflict_bind_error_stops_port_selection() {
        let dir = TestDir::new();
        let mut attempts = Vec::new();
        let error = bind_controller(&dir.0, async |port| {
            attempts.push(port);
            match port {
                8080 => Err(ErrorKind::AddrInUse.into()),
                8081 => Err(ErrorKind::PermissionDenied.into()),
                _ => Ok((port, port)),
            }
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, [8080, 8081]);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
    }
}

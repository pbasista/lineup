//! Browser presence and action journal shared by the two playback servers.
//! Keep one encoded event per change even with many simultaneous listeners.
use super::{ApiError, HttpResult, single_header};
use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderName, header},
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    fmt,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

const EVENT_CLIENT_LIMIT: usize = 32;
pub(super) fn sse_frame(
    prefix: &[u8],
    encode: impl FnOnce(&mut Vec<u8>) -> serde_json::Result<()>,
) -> Bytes {
    finish_sse_frame(prefix.to_vec(), encode)
}

pub(super) fn finish_sse_frame(
    mut frame: Vec<u8>,
    encode: impl FnOnce(&mut Vec<u8>) -> serde_json::Result<()>,
) -> Bytes {
    // Compact JSON escapes CR and LF in strings, so it fits one SSE data line.
    encode(&mut frame).expect("serializing a JSON value to memory cannot fail");
    frame.extend_from_slice(b"\n\n");
    frame.into()
}

#[derive(Serialize)]
pub(super) struct Client {
    id: String,
    name: ClientName,
    address: IpAddr,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ClientName {
    browser: &'static str,
    platform: &'static str,
}

impl fmt::Display for ClientName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.platform.is_empty() {
            f.write_str(self.browser)
        } else {
            write!(f, "{} · {}", self.browser, self.platform)
        }
    }
}

impl Serialize for ClientName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

pub(super) fn client_name(headers: &HeaderMap) -> ClientName {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    // Most browsers include tokens from other browsers for compatibility.
    let has_token = |tokens: &[&str]| tokens.iter().any(|&token| ua.contains(token));
    let browser = if has_token(&["Edg/", "EdgA/", "EdgiOS/", "Edge/"]) {
        "Edge"
    } else if has_token(&["OPR/", "OPT/", "Opera/"]) {
        "Opera"
    } else if ua.contains("SamsungBrowser/") {
        "Samsung Internet"
    } else if ua.contains("Firefox/") || ua.contains("FxiOS/") {
        "Firefox"
    } else if ua.contains("Chromium/") {
        "Chromium"
    } else if ua.contains("Chrome/") || ua.contains("CriOS/") {
        "Chrome"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        "Unknown browser"
    };
    let platform = if has_token(&["iPhone", "iPad", "iPod"]) {
        "iOS"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("CrOS") {
        "ChromeOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    ClientName { browser, platform }
}

pub(super) fn claimed_client(headers: &HeaderMap) -> Option<u64> {
    let id = single_header(headers, HeaderName::from_static("x-lineup-client"))
        .ok()
        .flatten()?;
    // The presence stream emits canonical decimal IDs only.
    if !matches!(id.as_bytes().first(), Some(b'1'..=b'9')) {
        return None;
    }
    id.parse().ok()
}

pub(super) struct Clients {
    next_id: u64,
    active: BTreeMap<u64, Arc<Client>>,
    updates: watch::Sender<Bytes>,
    count: watch::Sender<usize>,
}

impl Default for Clients {
    fn default() -> Self {
        Self {
            next_id: 0,
            active: BTreeMap::new(),
            updates: watch::Sender::new(Bytes::new()),
            count: watch::Sender::new(0),
        }
    }
}

impl Clients {
    pub(super) fn count(&self) -> watch::Receiver<usize> {
        self.count.subscribe()
    }

    fn publish(&self) {
        self.count.send_replace(self.active.len());
        let frame = sse_frame(b"event: clients\ndata: ", |out| {
            serde_json::Serializer::new(out).collect_seq(self.active.values().map(Arc::as_ref))
        });
        self.updates.send_replace(frame);
    }

    pub(super) fn actor(&self, claimed: Option<u64>, name: ClientName, address: IpAddr) -> Actor {
        let address = address.to_canonical();
        if let Some(client) = claimed.and_then(|id| self.active.get(&id))
            && client.address == address
            && client.name == name
        {
            return Actor::Web(client.clone());
        }
        Actor::Web(Arc::new(Client {
            id: format!("peer:{address}"),
            name,
            address,
        }))
    }
}

// Owned by the response body so cancellation removes the client even if the
// stream was never polled. The registry also enforces the event-stream limit.
pub(super) struct ClientConnection {
    clients: Arc<Mutex<Clients>>,
    id: u64,
}

impl ClientConnection {
    pub(super) fn join(
        clients: Arc<Mutex<Clients>>,
        address: IpAddr,
        headers: &HeaderMap,
    ) -> HttpResult<(Self, Bytes, watch::Receiver<Bytes>)> {
        let (id, identity, updates) = {
            let mut registry = clients.lock().unwrap();
            if registry.active.len() == EVENT_CLIENT_LIMIT {
                return Err(ApiError::busy());
            }
            registry.next_id += 1;
            let id = registry.next_id;
            let client = Client {
                id: id.to_string(),
                name: client_name(headers),
                address: address.to_canonical(),
            };
            let identity = sse_frame(b"event: self\ndata: ", |out| {
                serde_json::to_writer(out, &client.id)
            });
            registry.active.insert(id, Arc::new(client));
            registry.publish();
            (id, identity, registry.updates.subscribe())
        };
        Ok((Self { clients, id }, identity, updates))
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        let mut registry = self.clients.lock().unwrap();
        registry.active.remove(&self.id);
        registry.publish();
    }
}

const LIMIT: usize = 80;
type Label = Cow<'static, str>;

pub(super) enum Actor {
    Web(Arc<Client>),
    Remote(&'static str),
    Tv,
}

impl Actor {
    pub(super) fn label(&self) -> String {
        match self {
            Self::Web(c) if c.id.starts_with("peer:") => format!("{} · {}", c.name, c.address),
            Self::Web(c) => format!("{} #{}", c.name, c.id),
            Self::Remote(name) => (*name).into(),
            Self::Tv => "TV remote".into(),
        }
    }
}

impl Serialize for Actor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Local {
            id: &'static str,
            name: &'static str,
            address: &'static str,
        }
        match self {
            Self::Web(client) => client.as_ref().serialize(serializer),
            Self::Remote(name) => Local {
                id: name,
                name,
                address: "Remote control",
            }
            .serialize(serializer),
            Self::Tv => Local {
                id: "cec",
                name: "TV remote",
                address: "HDMI-CEC",
            }
            .serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct Entry {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<String>,
    at: u128,
    client: Actor,
    text: Label,
    error: bool,
}

#[derive(Default)]
struct History {
    next_id: u64,
    entries: VecDeque<Entry>,
}

struct Journal {
    history: Mutex<History>,
    updates: watch::Sender<Bytes>,
}

#[derive(Clone)]
pub(crate) struct Activity(Arc<Journal>);

impl Default for Activity {
    fn default() -> Self {
        Self(Arc::new(Journal {
            history: Mutex::default(),
            updates: watch::Sender::new(Bytes::from_static(b"event: activity\ndata: []\n\n")),
        }))
    }
}

impl Activity {
    pub(super) fn subscribe(&self) -> watch::Receiver<Bytes> {
        self.0.updates.subscribe()
    }

    pub(super) fn record(&self, client: Actor, text: Label, error: bool, token: Option<&Value>) {
        let mut history = self.0.history.lock().unwrap();
        history.next_id += 1;
        let id = history.next_id;
        if history.entries.len() == LIMIT {
            history.entries.pop_front();
        }
        history.entries.push_back(Entry {
            id,
            change_id: token.and_then(Value::as_str).map(str::to_owned),
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            client,
            text: if error {
                format!("Failed: {text}").into()
            } else {
                text
            },
            error,
        });
        // Publish under the history lock so concurrent actions cannot deliver
        // an older tail after a newer one. Each stream shares the encoded frame.
        self.0
            .updates
            .send_replace(sse_frame(b"event: activity\ndata: ", |out| {
                serde_json::to_writer(out, &history.entries)
            }));
    }
}

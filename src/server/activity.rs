use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::watch;

use super::{Client, sse_frame, valid_key};
use crate::{library::text, snapshot::Snapshot};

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

    pub(crate) fn tv(&self, text: &str) {
        self.record(Actor::Tv, text.to_owned().into(), false, None);
    }

    pub(crate) fn tv_power_failed(&self, message: &'static str) {
        self.record(Actor::Tv, message.into(), true, None);
    }

    pub(crate) fn tv_action(&self, command: &Value, result: Option<&Value>) {
        if let Some(action) = Action::new(command, &Snapshot::default()) {
            self.record(
                Actor::Tv,
                action.text,
                result.is_none(),
                result.and_then(|r| r.get("undo_token")),
            );
        }
    }
}

enum Detail {
    None,
    CreatedPlaylist(&'static str),
    RenamedPlaylist(Box<str>),
    Imported,
    ResolvedRemote,
}

pub(super) struct Action {
    text: Label,
    detail: Detail,
}

impl Action {
    pub(super) fn kodi_playlist(
        request: &crate::controller::KodiPlaylistEdit,
        snapshot: &crate::snapshot::Snapshot,
    ) -> Self {
        use crate::controller::{KodiEdit, KodiPosition};
        let list = |key: &str| playlist_label(snapshot, key);
        Self::plain(match &request.edit {
            KodiEdit::Add {
                position: KodiPosition::Append,
                ..
            } => format!("Add media to {}", list(&request.active)),
            KodiEdit::Add {
                urls,
                position: KodiPosition::Insert { .. },
            } => format!(
                "Insert {} in {}",
                clips(urls.len() as u64),
                list(&request.active)
            ),
            KodiEdit::Swap { .. } => format!("Reorder {}", list(&request.active)),
            KodiEdit::Open { playlist, .. } => format!("Play {}", list(playlist)),
            KodiEdit::Remove { .. } => format!("Remove clip from {}", list(&request.active)),
            KodiEdit::Clear => format!("Clear {}", list(&request.active)),
            KodiEdit::Shuffle => format!("Shuffle {}", list(&request.active)),
            KodiEdit::Repeat { .. } => {
                format!("Change playback rules for {}", list(&request.active))
            }
        })
    }

    fn plain(text: impl Into<Label>) -> Self {
        Self {
            text: text.into(),
            detail: Detail::None,
        }
    }

    pub(super) fn new(command: &Value, snapshot: &Snapshot) -> Option<Self> {
        let key = text(command, "key");
        let playlist = text(command, "playlist");
        let count = || command["keys"].as_array().map_or(0, Vec::len) as u64;
        let target = text(command, "target");
        let list = || destination(snapshot, playlist);
        let saved = || playlist_label(snapshot, key);
        let action = match text(command, "op") {
            "prime" | "preview" | "preload" | "ratings" => return None,
            "tv_power" => Self::plain(match text(command, "action") {
                "standby" => "Request TV standby",
                "wake" => "Wake TV and select LineUp’s HDMI input",
                _ => return None,
            }),
            "photo" => Self::plain(match text(command, "action") {
                "stop" => "Stop presentation",
                "stop_music" => "Stop slideshow music",
                "videos" => match text(command, "videos") {
                    "play" => "Play with sound",
                    "silent" => "Play muted",
                    "poster" => "Show video stills",
                    "skip" => "Skip videos",
                    _ => return None,
                },
                "next" => "Next photograph",
                "next_video" => "Next video",
                "previous" => "Previous photograph",
                "pause" => "Pause presentation",
                "resume" => "Resume presentation",
                "jump" => "Select photograph",
                _ => "Control presentation",
            }),
            "remote" if matches!(key, "ok" | "mute" | "volume_up" | "volume_down") => Self {
                text: "Select on TV".into(),
                detail: Detail::ResolvedRemote,
            },
            "add" => {
                let item = if command["playlist"] == true {
                    "playlist"
                } else {
                    "link"
                };
                Self::plain(match target {
                    "now" => format!("Play {item} now"),
                    "next" => format!("Queue {item} next"),
                    _ => {
                        let list =
                            destination(snapshot, if target == "queue" { "" } else { target });
                        if command["play"] == true {
                            format!("Play {item} in {list}")
                        } else if command["position"] == "next" {
                            format!("Add {item} next in {list}")
                        } else {
                            format!("Add {item} to {list}")
                        }
                    }
                })
            }
            "tracks" => Self::plain("Find audio and subtitle tracks"),
            "audio_track" => Self::plain("Change audio track"),
            "subtitle" => Self::plain("Change subtitle track"),
            "cancel_import" => Self::plain("Cancel playlist import"),
            "play" if !key.is_empty() => Self::plain("Play selected clip"),
            "play" => Self::plain("Play"),
            "pause" => Self::plain("Pause"),
            "toggle" => Self::plain("Play / pause"),
            "next" => Self::plain("Next clip"),
            "previous" => Self::plain("Previous clip"),
            "stop" => Self::plain("Stop playback"),
            "seek" => Self::plain(seek_label(&command["position"])),
            "settings" => Self::plain(settings_label(&command["patch"])?),
            "remove" => Self::plain(format!("Remove clip from {}", list())),
            "remove_many" => Self::plain(format!("Remove {} from {}", clips(count()), list())),
            "copy" => {
                let verb = if command["move"] == true {
                    "Move"
                } else {
                    "Copy"
                };
                Self::plain(format!(
                    "{verb} {} from {} to {}",
                    clips(count()),
                    list(),
                    destination(snapshot, if target == "queue" { "" } else { target })
                ))
            }
            "move" => Self::plain(format!("Reorder {}", list())),
            "clear" => Self::plain(format!("Clear {}", list())),
            "undo" | "redo" => {
                let direction = if command["op"] == "undo" {
                    "Undo"
                } else {
                    "Redo"
                };
                let steps = command["steps"].as_u64().unwrap_or(1);
                Self::plain(format!(
                    "{direction} {steps} change{}",
                    if steps == 1 { "" } else { "s" }
                ))
            }
            "set_mute" => Self::plain(if command["muted"] == true {
                "Mute"
            } else {
                "Unmute"
            }),
            "playlist_play" => Self::plain(format!("Play {}", list())),
            "shuffle" => Self::plain(format!("Shuffle {}", list())),
            "playlist_options" => Self::plain(format!("Change playback rules for {}", list())),
            "reset_plays" => Self::plain(format!("Reset play count in {}", list())),
            "reset_position" => Self::plain(format!("Reset clip position in {}", list())),
            "undo_skip" => Self::plain("Undo SponsorBlock skip"),
            "playlist_import" => Self {
                text: "Import playlist".into(),
                detail: Detail::CreatedPlaylist("playlist_key"),
            },
            "playlist_create" => Self {
                text: "Create playlist".into(),
                detail: Detail::CreatedPlaylist("key"),
            },
            "stream_edit" => Self::plain("Edit live stream"),
            "stream_refresh" => Self::plain("Refresh camera snapshot"),
            "playlist_rename" => Self {
                text: format!("Rename {}", saved()).into(),
                detail: if valid_key(key) {
                    Detail::RenamedPlaylist(key.into())
                } else {
                    Detail::None
                },
            },
            "playlist_delete" => Self::plain(format!("Delete {}", saved())),
            "playlist_duplicate" => Self::plain(format!("Duplicate {}", saved())),
            "playlist_enqueue" => {
                let active = playlist_label(snapshot, snapshot.active_playlist());
                Self::plain(if command["replace"] == true {
                    format!("Replace {active} with {}", saved())
                } else {
                    format!("Queue {} in {active}", saved())
                })
            }
            "import" if command["confirm"] == true => Self {
                text: "Import playlist file".into(),
                detail: Detail::Imported,
            },
            "clear_cache" => Self::plain("Clear media cache"),
            "probe" => Self::plain("Check device outputs"),
            "benchmark" => Self::plain("Run playback tests"),
            "cancel_benchmark" => Self::plain("Cancel playback tests"),
            _ => return None,
        };
        Some(action)
    }

    pub(super) fn finish(
        self,
        result: Option<&Map<String, Value>>,
        snapshot: &Snapshot,
    ) -> Option<Label> {
        let Some(result) = result else {
            return Some(self.text);
        };
        Some(match self.detail {
            Detail::None => self.text,
            Detail::CreatedPlaylist(field) => {
                match result
                    .get(field)
                    .and_then(Value::as_str)
                    .and_then(|key| playlist_name(snapshot, key))
                {
                    Some(name) => format!("{}: “{name}”", self.text).into(),
                    None => self.text,
                }
            }
            Detail::RenamedPlaylist(key) => match playlist_name(snapshot, &key) {
                Some(name) => format!("{} to “{name}”", self.text).into(),
                None => self.text,
            },
            Detail::Imported => match (
                result.get("names").and_then(Value::as_array),
                result.get("valid").and_then(Value::as_u64),
            ) {
                (Some(names), Some(count)) => {
                    let noun = if names.len() == 1 {
                        "playlist"
                    } else {
                        "playlists"
                    };
                    format!("Import {} {noun} ({})", names.len(), clips(count)).into()
                }
                _ => self.text,
            },
            Detail::ResolvedRemote => {
                return Self::new(result.get("resolved_action")?, snapshot)
                    .map(|action| action.text);
            }
        })
    }
}

fn playlist_name<'a>(snapshot: &'a Snapshot, key: &str) -> Option<&'a str> {
    if !valid_key(key) {
        return None;
    }
    let playlist = snapshot
        .saved_playlists()
        .find(|playlist| playlist.key == key)?;
    let name = playlist.name.trim();
    // Use stored display titles, never a request field. Drop URL/query-like
    // strings and control/formatting characters instead of logging fragments.
    if name.is_empty()
        || name.len() > 480
        || name.contains(['/', '\\', ':', '@', '?', '=', '#', '%', '&'])
        || name.split_whitespace().any(|token| {
            token.get(..4).is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
                || token.eq_ignore_ascii_case("bearer")
        })
        || name.contains(|ch: char| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
    {
        None
    } else {
        Some(name)
    }
}

fn playlist_label(snapshot: &Snapshot, key: &str) -> Label {
    if let Some(name) = playlist_name(snapshot, key) {
        format!("“{name}”").into()
    } else {
        "playlist".into()
    }
}

fn destination(snapshot: &Snapshot, key: &str) -> Label {
    let key = if key.is_empty() {
        snapshot.active_playlist()
    } else {
        key
    };
    playlist_label(snapshot, key)
}

fn clips(count: u64) -> String {
    let noun = if count == 1 { "clip" } else { "clips" };
    format!("{count} {noun}")
}

fn seek_label(position: &Value) -> Label {
    let Some(seconds) = position
        .as_f64()
        .filter(|value| (0.0..=365.0 * 86_400.0).contains(value))
    else {
        return "Seek playback".into();
    };
    let seconds = seconds as u64;
    let (minutes, seconds) = (seconds / 60, seconds % 60);
    if minutes < 60 {
        format!("Seek to {minutes}:{seconds:02}").into()
    } else {
        format!("Seek to {}:{:02}:{seconds:02}", minutes / 60, minutes % 60).into()
    }
}

fn settings_label(patch: &Value) -> Option<Label> {
    const ROLES: &[(&str, &str)] = &[
        ("mode", "playback mode"),
        ("max_height", "video resolution"),
        ("hwdec", "hardware decoding"),
        ("volume", "volume"),
        ("categories", "SponsorBlock"),
        ("scenes", "scene previews"),
        ("tv_theme", "TV theme"),
        ("tv_language", "TV language"),
        ("cache_percent", "cache limit"),
        ("cache_gib", "cache size"),
        ("audio_device", "audio output"),
        ("audio_preferences", "audio languages"),
        ("subtitle_preferences", "subtitle languages"),
        ("subtitles_enabled", "subtitles"),
        ("autoplay", "autoplay"),
        ("wake_on_play", "TV wake on play"),
        ("dim_seconds", "TV dimming"),
        ("sleep_seconds", "TV standby timer"),
        ("remote_map", "remote buttons"),
    ];
    let mut fields = ROLES.iter().filter(|(key, _)| patch.get(*key).is_some());
    let &(key, role) = fields.next()?;
    if let Some(&(_, second)) = fields.next() {
        use std::fmt::Write as _;
        let mut label = format!("Change settings: {role}, {second}");
        for &(_, role) in fields {
            write!(label, ", {role}").unwrap();
        }
        return Some(label.into());
    }
    let value = &patch[key];
    if key == "volume"
        && let Some(volume) = value.as_u64()
        && volume <= 100
    {
        return Some(format!("Set volume to {volume}%").into());
    }
    let setting = match (key, value.as_str(), value.as_bool()) {
        ("mode", Some("auto"), _) => "Playback mode: automatic",
        ("mode", Some("audio"), _) => "Playback mode: audio only",
        ("mode", Some("video"), _) => "Playback mode: video",
        ("autoplay", _, Some(true)) => "Enable autoplay",
        ("autoplay", _, Some(false)) => "Disable autoplay",
        ("wake_on_play", _, Some(true)) => "Enable TV wake on play",
        ("wake_on_play", _, Some(false)) => "Disable TV wake on play",
        ("tv_theme", Some("dark"), _) => "TV theme: dark",
        ("tv_theme", Some("light"), _) => "TV theme: light",
        ("tv_language", Some(code), _) => {
            let language = crate::i18n::Language::parse(code)?;
            return Some(format!("TV language: {}", language.name()).into());
        }
        _ => return Some(format!("Change {role}").into()),
    };
    Some(setting.into())
}

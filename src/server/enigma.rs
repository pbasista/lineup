use std::borrow::Cow;
use std::fmt::{Display, Write};

use axum::extract::{Query, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::catalog::{Playlist, items, playlists, public_clip as is_service, saved_playlists};
use super::{RemoteLink, TvPowerAction, WebState, remote_command, valid_key};
use crate::{
    library::{number, text},
    snapshot::Snapshot,
};

const PROTOCOL: &str = "Enigma2";
const TV_POWER_UNAVAILABLE: &str = "HDMI-CEC TV power control is unavailable";
const BOUQUET_PREFIX: &str = "1:7:1:0:0:0:0:0:0:0:FROM BOUQUET \"userbouquet.lineup.";
const BOUQUET_SUFFIX: &str = ".tv\" ORDER BY bouquet";
const SERVICE_PREFIX: &str = "4097:0:1:0:0:0:0:0:0:0:lineup%3a//";
const SHORTCUTS_NAME: &str = "Playlist shortcuts";
const SHORTCUTS_TOKEN: &str = "playlists";
const TV_ROOT: &str = "1:7:1:0:0:0:0:0:0:0:FROM BOUQUET \"bouquets.tv\" ORDER BY bouquet";
const RADIO_ROOT: &str = "1:7:1:0:0:0:0:0:0:0:FROM BOUQUET \"bouquets.radio\" ORDER BY bouquet";
const LEGACY_RADIO_ROOT: &str =
    "1:7:2:0:0:0:0:0:0:0:FROM BOUQUET \"bouquets.radio\" ORDER BY bouquet";

#[derive(Clone, Copy)]
enum Endpoint {
    About,
    DeviceInfo,
    StatusInfo,
    PowerState,
    Current,
    Subservices,
    Bouquets,
    Services,
    AllServices,
    EpgNow,
    Zap,
    Remote,
    Volume,
    AudioTracks,
    SelectAudioTrack,
    Subtitles,
    SelectSubtitle,
    MediaCurrent,
    MediaList,
    MediaAdd,
    MediaPlay,
    MediaCommand,
    Seek,
}

const ENDPOINTS: &[(&str, Endpoint)] = {
    use Endpoint::*;
    &[
        ("about", About),
        ("deviceinfo", DeviceInfo),
        ("statusinfo", StatusInfo),
        ("powerstate", PowerState),
        ("getcurrent", Current),
        ("subservices", Subservices),
        ("bouquets", Bouquets),
        ("getservices", Services),
        ("getallservices", AllServices),
        ("epgnow", EpgNow),
        ("zap", Zap),
        ("remotecontrol", Remote),
        ("vol", Volume),
        ("getaudiotracks", AudioTracks),
        ("selectaudiotrack", SelectAudioTrack),
        ("getsubtitles", Subtitles),
        ("selectsubtitle", SelectSubtitle), // LineUp extension: id=-1 turns captions off.
        ("mediaplayercurrent", MediaCurrent),
        ("mediaplayerlist", MediaList),
        ("mediaplayeradd", MediaAdd),
        ("mediaplayerplay", MediaPlay),
        ("mediaplayercmd", MediaCommand),
        ("seek", Seek), // LineUp extension: position in seconds.
    ]
};

pub(super) fn allows_native_get(path: &str) -> bool {
    path.strip_prefix("/web/")
        .or_else(|| path.strip_prefix("/api/"))
        .is_some_and(|name| ENDPOINTS.iter().any(|&(candidate, _)| candidate == name))
}

pub(super) fn routes() -> Router<WebState> {
    let mut router = Router::new();
    for &(name, endpoint) in ENDPOINTS {
        for (prefix, format) in [("web", Format::Xml), ("api", Format::Json)] {
            let mut method = get(
                move |State(web): State<WebState>, Query(args): Query<Args>, method: Method| {
                    handle(web, format, endpoint, args, method)
                },
            );
            // Axum normally runs GET handlers for HEAD, too. Never press a
            // button or change playback when a client probes a legacy URL.
            if endpoint.mutates() {
                method = method.head(|| async { StatusCode::METHOD_NOT_ALLOWED });
            }
            router = router.route(&format!("/{prefix}/{name}"), method);
        }
    }
    router
}

impl Endpoint {
    fn mutates(self) -> bool {
        use Endpoint::*;
        matches!(
            self,
            Zap | Remote
                | Volume
                | SelectAudioTrack
                | SelectSubtitle
                | MediaAdd
                | MediaPlay
                | MediaCommand
                | Seek
        )
    }
}

#[derive(Default, Deserialize)]
struct Args {
    #[serde(rename = "sRef")]
    service: Option<String>,
    #[serde(rename = "bRef")]
    bouquet: Option<String>,
    stype: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    command: Option<String>,
    text: Option<String>,
    rcu: Option<String>,
    set: Option<String>,
    id: Option<String>,
    file: Option<String>,
    root: Option<String>,
    path: Option<String>,
    position: Option<String>,
    newstate: Option<String>,
}

#[derive(Clone, Copy)]
enum Format {
    Xml,
    Json,
}

impl Format {
    fn reply(self, json: impl FnOnce() -> Value, xml: impl FnOnce(&mut Xml)) -> Response {
        match self {
            Self::Json => Json(json()).into_response(),
            Self::Xml => xml_response(xml),
        }
    }
}

fn xml_response(write: impl FnOnce(&mut Xml)) -> Response {
    let mut doc = Xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>".into());
    write(&mut doc);
    ([(header::CONTENT_TYPE, "text/xml; charset=utf-8")], doc.0).into_response()
}

struct Xml(String);

impl Xml {
    fn node(&mut self, tag: &str, body: impl FnOnce(&mut Self)) {
        let _ = write!(self.0, "<{tag}>");
        body(self);
        let _ = write!(self.0, "</{tag}>");
    }

    fn text(&mut self, tag: &str, value: &str) {
        self.node(tag, |xml| {
            for ch in value.chars() {
                match ch {
                    '&' => xml.0.push_str("&amp;"),
                    '<' => xml.0.push_str("&lt;"),
                    '>' => xml.0.push_str("&gt;"),
                    '\'' => xml.0.push_str("&apos;"),
                    '"' => xml.0.push_str("&quot;"),
                    '\t'
                    | '\n'
                    | '\r'
                    | '\u{20}'..='\u{d7ff}'
                    | '\u{e000}'..='\u{fffd}'
                    | '\u{10000}'..='\u{10ffff}' => xml.0.push(ch),
                    _ => xml.0.push('\u{fffd}'),
                }
            }
        });
    }

    fn number(&mut self, tag: &str, value: impl Display) {
        self.node(tag, |xml| {
            let _ = write!(xml.0, "{value}");
        });
    }

    fn boolean(&mut self, tag: &str, value: bool) {
        self.text(tag, if value { "True" } else { "False" });
    }
}

// The saved playlist key "" is the standalone queue, not whichever list is
// currently playing. Keep it addressable even when a saved playlist is active.
fn playlist_token(key: &str) -> (&'static str, &str) {
    (if key.is_empty() { "queue" } else { "saved-" }, key)
}

fn playlist_key(token: &str) -> Option<&str> {
    if token == "queue" {
        Some("")
    } else {
        token.strip_prefix("saved-").filter(|key| valid_key(key))
    }
}

fn service_ref(playlist: &str, key: &str) -> String {
    let (prefix, playlist) = playlist_token(playlist);
    format!("{SERVICE_PREFIX}{prefix}{playlist}/{key}")
}

fn builtin_name<'a>(state: &Snapshot, name: &'a str) -> Cow<'a, str> {
    // openwebifpy indexes bouquets by name. Don't shadow an existing HA
    // selection just because its saved playlist uses a built-in label.
    let used = |candidate: &str| state.saved_playlists().any(|list| list.name == candidate);
    if !used(name) {
        return Cow::Borrowed(name);
    }
    let mut alias = format!("{name} (LineUp)");
    let mut suffix = 2;
    while used(&alias) {
        alias = format!("{name} (LineUp {suffix})");
        suffix += 1;
    }
    Cow::Owned(alias)
}

impl<'a> Playlist<'a> {
    fn name(self, state: &Snapshot) -> Cow<'a, str> {
        if self.key.is_empty() {
            builtin_name(state, self.name)
        } else {
            Cow::Borrowed(self.name)
        }
    }
}

#[derive(Clone, Copy)]
enum Bouquet<'a> {
    Clips(Playlist<'a>),
    Shortcuts,
}

impl<'a> Bouquet<'a> {
    fn service(self, state: &Snapshot) -> Service<'a> {
        let (prefix, key, name) = match self {
            Self::Clips(playlist) => {
                let (prefix, key) = playlist_token(playlist.key);
                (prefix, key, playlist.name(state))
            }
            Self::Shortcuts => (SHORTCUTS_TOKEN, "", builtin_name(state, SHORTCUTS_NAME)),
        };
        Service {
            reference: format!("{BOUQUET_PREFIX}{prefix}{key}{BOUQUET_SUFFIX}"),
            name,
            clip: None,
        }
    }

    fn services(self, state: &'a Snapshot) -> impl Iterator<Item = Service<'a>> {
        let (clips, shortcuts) = match self {
            Self::Clips(list) => (Some(list), None),
            Self::Shortcuts => (None, Some(state)),
        };
        clips
            .into_iter()
            .flat_map(|list| channels(list.key, list.items))
            .chain(
                shortcuts
                    .into_iter()
                    .flat_map(playlists)
                    .filter(|list| list.items.iter().any(is_service))
                    .map(move |list| Service::shortcut(list, state)),
            )
    }
}

fn bouquets(state: &Snapshot, radio: bool) -> impl Iterator<Item = Bouquet<'_>> {
    (!radio)
        .then(|| {
            let queue = Playlist::queue(state);
            let clips = Bouquet::Clips(queue);
            let shortcuts = Bouquet::Shortcuts;
            // openwebifpy uses the first bouquet by default. Keep a working
            // Queue selection, but prefer shortcuts if it has nothing to play.
            let first = if queue.items.iter().any(is_service) {
                [clips, shortcuts]
            } else {
                [shortcuts, clips]
            };
            first
                .into_iter()
                .chain(saved_playlists(state).map(Bouquet::Clips))
        })
        .into_iter()
        .flatten()
}

fn current_item(state: &Snapshot) -> Option<&Value> {
    let key = state["current"].as_str()?;
    items(state.queue()).iter().find(|item| item["key"] == key)
}

fn current_service(state: &Snapshot) -> Option<Service<'_>> {
    let item = current_item(state).filter(|item| is_service(item))?;
    (state["playback_active"] == true).then(|| Service::clip(state.active_playlist(), item))
}

struct Service<'a> {
    reference: String,
    name: Cow<'a, str>,
    clip: Option<&'a Value>,
}

impl<'a> Service<'a> {
    fn clip(playlist: &str, item: &'a Value) -> Self {
        Self {
            reference: service_ref(playlist, text(item, "key")),
            name: Cow::Borrowed(text(item, "title")),
            clip: Some(item),
        }
    }

    fn shortcut(playlist: Playlist<'a>, state: &Snapshot) -> Self {
        let (prefix, key) = playlist_token(playlist.key);
        Self {
            reference: format!("{SERVICE_PREFIX}playlist/{prefix}{key}"),
            name: playlist.name(state),
            clip: None,
        }
    }

    fn duration(&self) -> u64 {
        self.clip.map_or(0, |item| number(item, "duration") as u64)
    }

    fn json(&self) -> Value {
        json!({"servicereference": self.reference, "servicename": self.name})
    }

    fn xml_fields(&self, xml: &mut Xml) {
        xml.text("e2servicereference", &self.reference);
        xml.text("e2servicename", &self.name);
    }
}

fn channels<'a>(playlist: &'a str, items: &'a [Value]) -> impl Iterator<Item = Service<'a>> {
    items
        .iter()
        .filter(|item| is_service(item))
        .map(move |item| Service::clip(playlist, item))
}

fn service_list<'a>(format: Format, services: impl Iterator<Item = Service<'a>>) -> Response {
    match format {
        Format::Json => {
            Json(json!({"result":true,"services":services.map(|s| s.json()).collect::<Vec<_>>()}))
                .into_response()
        }
        Format::Xml => xml_response(|xml| {
            xml.node("e2servicelist", |xml| {
                for s in services {
                    xml.node("e2service", |xml| s.xml_fields(xml));
                }
            })
        }),
    }
}

fn all_services(format: Format, state: &Snapshot, radio: bool) -> Response {
    let lists = || bouquets(state, radio);
    format.reply(
        || {
            json!({"result":true,"services":lists().map(|b| {
            let mut value = b.service(state).json();
            value["subservices"] = Value::Array(b.services(state).map(|s| s.json()).collect());
            value
        }).collect::<Vec<_>>()})
        },
        |xml| {
            xml.node("e2servicelistrecursive", |xml| {
                for b in lists() {
                    xml.node("e2bouquet", |xml| {
                        b.service(state).xml_fields(xml);
                        xml.node("e2servicelist", |xml| {
                            for s in b.services(state) {
                                xml.node("e2service", |xml| s.xml_fields(xml));
                            }
                        });
                    });
                }
            })
        },
    )
}

fn services_in<'a>(state: &'a Snapshot, reference: &str) -> Option<Bouquet<'a>> {
    let token = reference
        .strip_prefix(BOUQUET_PREFIX)?
        .strip_suffix(BOUQUET_SUFFIX)?;
    if token == SHORTCUTS_TOKEN {
        return Some(Bouquet::Shortcuts);
    }
    let key = playlist_key(token)?;
    playlists(state)
        .find(|list| list.key == key)
        .map(Bouquet::Clips)
}

fn services(format: Format, state: &Snapshot, reference: &str) -> Response {
    match reference {
        "" | TV_ROOT => service_list(format, bouquets(state, false).map(|b| b.service(state))),
        RADIO_ROOT | LEGACY_RADIO_ROOT => service_list(format, std::iter::empty()),
        _ => match services_in(state, reference) {
            Some(b) => service_list(format, b.services(state)),
            None => ack(
                format,
                Endpoint::Services,
                false,
                "Unknown bouquet",
                state,
                StatusCode::OK,
            ),
        },
    }
}

fn bouquet_list(format: Format, state: &Snapshot, radio: bool) -> Response {
    let lists = bouquets(state, radio).map(|b| b.service(state));
    match format {
        Format::Json => Json(
            json!({"bouquets":lists.map(|b| json!([b.reference, b.name])).collect::<Vec<_>>()}),
        )
        .into_response(),
        Format::Xml => service_list(format, lists),
    }
}

// openwebifpy uses epgnow to discover a bouquet's sources rather than
// getservices. Advertise the on-demand title for each service, not a schedule.
fn epg_now(format: Format, state: &Snapshot, reference: &str) -> Response {
    let Some(b) = services_in(state, reference) else {
        return ack(
            format,
            Endpoint::EpgNow,
            false,
            "Unknown bouquet",
            state,
            StatusCode::OK,
        );
    };
    let events = || b.services(state);
    format.reply(
        || json!({"result":true,"events":events().map(|s| event_json(Some(&s), s.duration(), 0)).collect::<Vec<_>>()}),
        |xml| xml.node("e2eventlist", |xml| {
            for s in events() { event_xml(xml, &s, s.duration()); }
        }),
    )
}

fn event_json(service: Option<&Service<'_>>, duration: u64, position: u64) -> Value {
    let name = service.map_or("", |s| s.name.as_ref());
    json!({"id":0,"begin_timestamp":0,"now_timestamp":0,"sref":service.map_or("", |s| s.reference.as_str()),
        "sname":name,"title":name,"duration_sec":duration,"position":position,"remaining":duration.saturating_sub(position),
        "shortdesc":"","longdesc":"","provider":if service.is_some() { "YouTube" } else { "" }})
}

fn event_xml(xml: &mut Xml, service: &Service<'_>, duration: u64) {
    xml.node("e2event", |xml| {
        xml.text("e2eventservicereference", &service.reference);
        xml.text("e2eventservicename", &service.name);
        xml.text("e2eventname", &service.name);
        xml.text("e2eventtitle", &service.name);
        xml.number("e2eventid", 0);
        xml.number("e2eventstart", 0);
        xml.number("e2eventduration", duration);
    });
}

fn playback_status(state: &Snapshot) -> &str {
    text(&state["player"], "status")
}

fn clock(state: &Snapshot) -> (f64, f64) {
    (
        number(&state["player"], "position"),
        number(&state["player"], "duration"),
    )
}

fn service_info(state: &Snapshot, service: Option<&Service<'_>>) -> Value {
    let (width, height) = service.map_or((0, 0), |_| {
        (
            state["player"]["width"].as_u64().unwrap_or_default(),
            state["player"]["height"].as_u64().unwrap_or_default(),
        )
    });
    json!({"ref":service.map_or("", |s| s.reference.as_str()), "name":service.map_or("", |s| s.name.as_ref()),
        "provider": if service.is_some() { "YouTube" } else { "" }, "width":width,"height":height})
}

fn current(format: Format, state: &Snapshot) -> Response {
    let service = current_service(state);
    let (position, duration) = if service.is_some() {
        clock(state)
    } else {
        (0., 0.)
    };
    let rounded = (position as u64, duration as u64);
    format.reply(
        || json!({"info":service_info(state, service.as_ref()),"now":event_json(service.as_ref(), rounded.1, rounded.0),
            "next":event_json(None, 0, 0),"status":playback_status(state)}),
        |xml| xml.node("e2currentserviceinformation", |xml| {
            xml.node("e2service", |xml| {
                if let Some(s) = &service {
                    s.xml_fields(xml);
                    xml.text("e2providername", "YouTube");
                    xml.number("e2videowidth", state["player"]["width"].as_u64().unwrap_or_default());
                    xml.number("e2videoheight", state["player"]["height"].as_u64().unwrap_or_default());
                } else {
                    xml.text("e2servicereference", "");
                    xml.text("e2servicename", "");
                }
            });
            xml.node("e2eventlist", |xml| {
                if let Some(s) = &service { event_xml(xml, s, rounded.1); }
            });
            xml.text("e2playbackstatus", playback_status(state));
            xml.number("e2position", position);
            xml.number("e2duration", duration);
        }),
    )
}

fn connection_info(format: Format, state: &Snapshot, about: bool) -> Response {
    let version = env!("CARGO_PKG_VERSION");
    let service = about.then(|| current_service(state)).flatten();
    format.reply(
        || {
            // Home Assistant indexes ifaces[0].mac, but accepts absence of
            // a MAC-based device identity.
            let ifaces = if about { json!([{"mac":null}]) } else { json!([]) };
            let info = json!({"model":"LineUp","brand":"LineUp","boxtype":"lineup","imagever":version,
                "webifver":format!("LineUp {version}"),"ifaces":ifaces,"tuners":[],"hdd":[],"transcoding":false});
            if about { json!({"info":info,"service":service_info(state, service.as_ref())}) } else { info }
        },
        |xml| {
            let fields = |xml: &mut Xml| {
                xml.text("e2imageversion", version);
                xml.node("e2webifversion", |xml| { let _ = write!(xml.0, "LineUp {version}"); });
            };
            if about {
                xml.node("e2abouts", |xml| xml.node("e2about", |xml| {
                    fields(xml);
                    xml.text("e2model", "LineUp");
                    if let Some(s) = &service { s.xml_fields(xml); }
                }));
            } else {
                xml.node("e2deviceinfo", |xml| {
                    fields(xml);
                    xml.text("e2devicename", "LineUp");
                    xml.node("e2frontends", |_| {});
                    xml.node("e2network", |_| {});
                    xml.node("e2hdds", |_| {});
                });
            }
        },
    )
}

fn volume(state: &Snapshot) -> u64 {
    state["settings"]["volume"].as_u64().unwrap_or_default()
}

fn tv_power(state: &Snapshot) -> &str {
    match text(&state["tv"], "power") {
        power @ ("on" | "standby" | "sleeping" | "waking") => power,
        _ => "unavailable",
    }
}

fn in_standby(power: &str) -> bool {
    matches!(power, "standby" | "sleeping")
}

fn xml_power_fields(xml: &mut Xml, power: &str, power_error: Option<&str>) {
    xml.text(
        "e2instandby",
        if in_standby(power) { "true" } else { "false" },
    );
    xml.text("e2power", power);
    if let Some(error) = power_error {
        xml.text("e2powererror", error);
    }
}

fn power_command(state: &Snapshot, action: Option<TvPowerAction>) -> Result<Value, &'static str> {
    let power = tv_power(state);
    if power == "unavailable" {
        return Err(TV_POWER_UNAVAILABLE);
    }
    let action = action.unwrap_or_else(|| {
        if in_standby(power) {
            TvPowerAction::Wake
        } else {
            TvPowerAction::Standby
        }
    });
    Ok(json!({"op":"tv_power","action":action}))
}

fn status_info(format: Format, state: &Snapshot) -> Response {
    let service = current_service(state);
    let (position, duration) = if service.is_some() {
        clock(state)
    } else {
        (0., 0.)
    };
    let name = service.as_ref().map_or("", |s| s.name.as_ref());
    let reference = service.as_ref().map_or("", |s| s.reference.as_str());
    let volume = volume(state);
    let power = tv_power(state);
    let error = state["tv"]["power_error"].as_str();
    format.reply(
        || json!({"inStandby":if in_standby(power) {"true"} else {"false"},
            "power":power,"power_error":error,"isRecording":"false","muted":volume == 0,"volume":volume,
            "currservice_station":name,"currservice_name":name,"currservice_serviceref":reference,
            "currservice_begin":"","currservice_end":"","currservice_filename":"","currservice_description":"",
            "currservice_fulldescription":"","transcoding":false,"status":playback_status(state),
            "position":position,"duration":duration}),
        |xml| xml.node("e2statusinfo", |xml| {
            xml_power_fields(xml, power, error);
            xml.text("e2servicereference", reference);
            xml.text("e2servicename", name);
            xml.text("e2playbackstatus", playback_status(state));
            xml.number("e2volume", volume);
            xml.boolean("e2ismuted", volume == 0);
            xml.number("e2position", position);
            xml.number("e2duration", duration);
        }),
    )
}

fn media_current(format: Format, state: &Snapshot) -> Response {
    let Some(item) =
        current_item(state).filter(|item| is_service(item) && state["playback_active"] == true)
    else {
        return ack(
            format,
            Endpoint::MediaCurrent,
            false,
            "No current media",
            state,
            StatusCode::OK,
        );
    };
    let (title, artist) = (text(item, "title"), text(item, "channel"));
    let (position, duration) = clock(state);
    format.reply(
        || json!({"result":true,"title":title,"artist":artist,"album":"","year":"","genre":"","coverArt":"",
            "status":playback_status(state),"position":position,"duration":duration}),
        |xml| xml.node("e2mediaplayercurrent", |xml| xml.node("e2currenttrack", |xml| {
            xml.text("e2title", title);
            xml.text("e2artist", artist);
            xml.text("e2playbackstatus", playback_status(state));
            xml.number("e2position", position);
            xml.number("e2duration", duration);
        })),
    )
}

fn media_list(format: Format, state: &Snapshot, path: &str) -> Response {
    if !matches!(path, "" | "playlist") {
        return ack(
            format,
            Endpoint::MediaList,
            false,
            "Only the active playlist can be listed",
            state,
            StatusCode::OK,
        );
    }
    let services = || channels(state.active_playlist(), items(state.queue()));
    format.reply(
        || {
            json!({"result":true,"files":services().map(|s| json!({"servicereference":s.reference,
            "servicename":s.name,"isdirectory":false,"root":"playlist"})).collect::<Vec<_>>()})
        },
        |xml| {
            xml.node("e2filelist", |xml| {
                for s in services() {
                    xml.node("e2file", |xml| {
                        s.xml_fields(xml);
                        xml.boolean("e2isdirectory", false);
                        xml.text("e2root", "playlist");
                    });
                }
            })
        },
    )
}

#[derive(Clone, Copy)]
enum TrackKind {
    Audio,
    Subtitle,
}

struct Track<'a> {
    id: &'a str,
    label: &'a str,
}

fn track_rows(state: &Snapshot, kind: TrackKind) -> impl Iterator<Item = Track<'_>> {
    let tracks = &state["tracks"];
    let present = state["playback_active"] == true && current_item(state).is_some_and(is_service);
    let (group, available, default) = match kind {
        TrackKind::Audio => ("audio", present && tracks.is_object(), true),
        TrackKind::Subtitle => ("subtitles", present && tracks["video"] == true, false),
    };
    // An empty ID reinstates the application's default audio choice; the raw
    // catalog contains only explicit selections, so give Auto a stable index.
    (available && default)
        .then_some(Track {
            id: "",
            label: "Default audio",
        })
        .into_iter()
        .chain(items(&tracks[group]).iter().filter_map(move |track| {
            let id = track["id"].as_str().filter(|id| !id.is_empty())?;
            available.then(|| Track {
                id,
                label: text(track, "label"),
            })
        }))
}

fn track_status(format: Format, state: &Snapshot, kind: TrackKind) -> Response {
    let active = text(
        &state["tracks"],
        match kind {
            TrackKind::Audio => "audio_id",
            TrackKind::Subtitle => "subtitle_id",
        },
    );
    let rows = || track_rows(state, kind).enumerate();
    match kind {
        TrackKind::Audio => format.reply(
            || {
                let list: Vec<_> = rows().map(|(index, track)| json!({"index":index,"description":track.label,"active":track.id == active,"pid":-1})).collect();
                json!({"result":!list.is_empty(),"tracklist":list})
            },
            |xml| xml.node("e2audiotracklist", |xml| {
                for (index, track) in rows() {
                    xml.node("e2audiotrack", |xml| {
                        xml.text("e2audiotrackdescription", track.label);
                        xml.number("e2audiotrackid", index);
                        xml.number("e2audiotrackpid", -1);
                        xml.boolean("e2audiotrackactive", track.id == active);
                    });
                }
            }),
        ),
        TrackKind::Subtitle => format.reply(
            || {
                let list: Vec<_> = rows().map(|(index, track)| {
                    let lang = track.id.splitn(3, '_').nth(2).unwrap_or("und");
                    json!({"index":index,"description":track.label,"active":track.id == active,"lang":lang})
                }).collect();
                json!({"result":!list.is_empty(),"subtitlelist":list})
            },
            |xml| xml.node("e2subtitlelist", |xml| {
                for (index, track) in rows() {
                    xml.node("e2subtitle", |xml| {
                        xml.number("e2subtitleid", index);
                        xml.text("e2subtitledescription", track.label);
                        xml.boolean("e2subtitleactive", track.id == active);
                    });
                }
            }),
        ),
    }
}

fn select_track(state: &Snapshot, kind: TrackKind, id: &str) -> Result<Value, &'static str> {
    let item = current_item(state)
        .filter(|item| is_service(item) && state["playback_active"] == true)
        .ok_or("No current YouTube service")?;
    let (op, track_id) = match kind {
        TrackKind::Subtitle if id == "-1" && state["tracks"]["video"] == true => ("subtitle", ""),
        _ => {
            let index = id.parse::<usize>().map_err(|_| "Invalid track index")?;
            let track = track_rows(state, kind)
                .nth(index)
                .ok_or("Unknown track index")?;
            (
                match kind {
                    TrackKind::Audio => "audio_track",
                    TrackKind::Subtitle => "subtitle",
                },
                track.id,
            )
        }
    };
    Ok(json!({"op":op,"key":item["key"],"id":track_id}))
}

fn remote_key(key: &str) -> Value {
    json!({"op":"remote","key":key})
}

fn seek(state: &Snapshot, position: f64) -> Result<Value, &'static str> {
    let item = current_item(state).ok_or("No service selected")?;
    if !position.is_finite() || position < 0. {
        return Err("Invalid seek position");
    }
    Ok(json!({"op":"seek","position":position,"key":item["key"]}))
}

fn remote_button(state: &Snapshot, args: &Args) -> Result<Value, &'static str> {
    if !matches!(args.kind.as_deref(), None | Some(""))
        || args.text.as_deref().is_some_and(|s| !s.is_empty())
        || !matches!(
            args.rcu.as_deref(),
            None | Some("" | "standard" | "advanced" | "keyboard")
        )
    {
        return Err("Only ordinary remote button presses are supported");
    }
    let code = args
        .command
        .as_deref()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("Invalid remote key code")?;
    // Linux input-event codes, as sent by Enigma2 remotes. KEY_PLAY (207)
    // is play/pause on the Enigma2 Infobar and in OpenWebif clients.
    let op = match code {
        103 => return Ok(remote_key("up")),
        108 => return Ok(remote_key("down")),
        105 => return Ok(remote_key("left")),
        106 => return Ok(remote_key("right")),
        28 | 352 => return Ok(remote_key("ok")),
        1 | 158 | 174 => return Ok(remote_key("back")),
        139 => return Ok(remote_key("menu")),
        113 => return Ok(remote_key("mute")),
        114 => return Ok(remote_key("volume_down")),
        115 => return Ok(remote_key("volume_up")),
        116 => return power_command(state, None), // KEY_POWER, short press.
        82 => return power_command(state, Some(TvPowerAction::Standby)), // KEY_KP0, Enigma2 discrete off.
        168 => return seek(state, (clock(state).0 - 10.).max(0.)),
        208 => return seek(state, clock(state).0 + 10.),
        200 => "play",
        119 | 201 => "pause",
        164 | 207 => "toggle",
        128 | 166 => "stop",
        402 => return Ok(remote_key("channel_up")),
        403 => return Ok(remote_key("channel_down")),
        163 | 407 => "next",
        165 | 412 => "previous",
        _ => return Err("Unsupported remote key code"),
    };
    Ok(json!({"op":op}))
}

fn volume_command(set: &str) -> Result<Value, &'static str> {
    match set {
        "up" => Ok(remote_key("volume_up")),
        "down" => Ok(remote_key("volume_down")),
        "mute" => Ok(remote_key("mute")),
        _ => {
            let level = set
                .strip_prefix("set")
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|&n| n <= 100)
                .ok_or("Use set=state, up, down, mute, or setNN (0–100)")?;
            Ok(json!({"op":"settings","patch":{"volume":level}}))
        }
    }
}

// HTTP query decoding removes the outer escapes. Enigma2 service references
// have their own encoding for the path (including any literal % in a URL).
// Unlike form decoding, this layer must preserve literal plus signs.
fn decode_reference_path(path: &str) -> Option<Cow<'_, str>> {
    if !path.contains('%') {
        return Some(Cow::Borrowed(path));
    }
    let mut source = path.bytes();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(b) = source.next() {
        let b = if b == b'%' {
            let hi = char::from(source.next()?).to_digit(16)?;
            let lo = char::from(source.next()?).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            b
        };
        decoded.push(b);
    }
    String::from_utf8(decoded).ok().map(Cow::Owned)
}

fn stream_path(reference: &str) -> Option<&str> {
    let mut fields = reference.splitn(11, ':');
    if !matches!(fields.next()?, "1" | "4097" | "5001" | "5002" | "8193") || fields.next()? != "0" {
        return None;
    }
    for _ in 0..8 {
        u32::from_str_radix(fields.next()?, 16).ok()?;
    }
    fields.next().filter(|path| !path.is_empty())
}

fn link_command(input: &str, target: &str) -> Option<Value> {
    Some(RemoteLink::parse(input)?.into_add(target))
}

fn playback_target(
    state: &Snapshot,
    input: &str,
    target: &str,
    allow_link: bool,
) -> Result<Value, &'static str> {
    const INVALID: &str = "Expected a LineUp service reference or a YouTube link";
    if input.len() > 8192 || input.contains(char::is_control) {
        return Err(INVALID);
    }
    let Some(path) = stream_path(input) else {
        return allow_link
            .then(|| link_command(input, target))
            .flatten()
            .ok_or(INVALID);
    };
    let path = if ["http://", "https://", "plugin://", "lineup://"]
        .into_iter()
        .any(|prefix| path.starts_with(prefix))
    {
        // Real service references can also carry a raw URL and a space-delimited name.
        Cow::Borrowed(path.split_once(' ').map_or(path, |(url, _)| url))
    } else {
        let encoded = path.split_once(':').map_or(path, |(url, _)| url);
        decode_reference_path(encoded).ok_or(INVALID)?
    };
    if let Some(locator) = path.strip_prefix("lineup://") {
        if target != "now" {
            return Err("Use a YouTube link to add media");
        }
        if let Some(token) = locator.strip_prefix("playlist/") {
            let playlist = playlist_key(token).ok_or(INVALID)?;
            let list = playlists(state)
                .find(|list| list.key == playlist)
                .ok_or("Unknown playlist")?;
            let key = list
                .resume(state, is_service)
                .map(|item| text(item, "key"))
                .ok_or("Playlist has no playable public clips")?;
            return Ok(json!({"op":"playlist_play","playlist":playlist,"key":key}));
        }
        let (token, key) = locator.split_once('/').ok_or(INVALID)?;
        let playlist = playlist_key(token).ok_or(INVALID)?;
        let found = valid_key(key)
            && playlists(state)
                .find(|list| list.key == playlist)
                .is_some_and(|list| {
                    list.items
                        .iter()
                        .any(|item| item["key"] == key && is_service(item))
                });
        if !found {
            return Err("Unknown service reference");
        }
        // Carry the playlist key even when active, so concurrent zaps cannot
        // reinterpret the selected channel in a different playlist.
        return Ok(json!({"op":"playlist_play","playlist":playlist,"key":key}));
    }
    if path.contains(char::is_control) {
        return Err(INVALID);
    }
    allow_link
        .then(|| link_command(&path, target))
        .flatten()
        .ok_or(INVALID)
}

fn ack(
    format: Format,
    endpoint: Endpoint,
    success: bool,
    message: &str,
    state: &Snapshot,
    status: StatusCode,
) -> Response {
    if matches!(endpoint, Endpoint::PowerState) {
        let power = tv_power(state);
        let error = state["tv"]["power_error"].as_str();
        let reply = format.reply(
            || json!({"result":success,"instandby":in_standby(power),"power":power,"power_error":error,"message":message}),
            |xml| xml.node("e2powerstate", |xml| {
                xml_power_fields(xml, power, error);
                xml.boolean("e2result", success);
                xml.text("e2resulttext", message);
            }),
        );
        return (status, reply).into_response();
    }
    let reply = format.reply(
        || match endpoint {
            Endpoint::Volume => json!({"result":success,"message":message,"current":volume(state),"ismute":volume(state) == 0}),
            Endpoint::MediaList => json!({"result":success,"message":message,"files":[]}),
            Endpoint::EpgNow => json!({"result":success,"message":message,"events":[]}),
            Endpoint::Services => json!({"result":success,"message":message,"services":[]}),
            Endpoint::SelectAudioTrack => json!({"result":success}),
            _ => json!({"result":success,"message":message}),
        },
        |xml| match endpoint {
            Endpoint::Volume => xml.node("e2volume", |xml| {
                xml.boolean("e2result", success);
                xml.text("e2resulttext", message);
                xml.number("e2current", volume(state));
                xml.boolean("e2ismuted", volume(state) == 0);
            }),
            Endpoint::Remote => xml.node("e2remotecontrol", |xml| {
                xml.boolean("e2result", success);
                xml.text("e2resulttext", message);
            }),
            Endpoint::SelectAudioTrack => xml.text("e2result", if success { "Success" } else { "Error" }),
            _ => xml.node("e2simplexmlresult", |xml| {
                xml.boolean("e2state", success);
                xml.text("e2statetext", message);
            }),
        },
    );
    (status, reply).into_response()
}

async fn handle(
    web: WebState,
    format: Format,
    endpoint: Endpoint,
    args: Args,
    method: Method,
) -> Response {
    use Endpoint::*;
    let state = web.snapshot();
    let service = args.service.as_deref().unwrap_or_default();
    let file = args.file.as_deref().unwrap_or_default();
    let id = args.id.as_deref().unwrap_or_default();
    let set = args.set.as_deref().unwrap_or("state");
    let command = match endpoint {
        About => return connection_info(format, &state, true),
        DeviceInfo => return connection_info(format, &state, false),
        Current => return current(format, &state),
        StatusInfo => return status_info(format, &state),
        PowerState => match args
            .newstate
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::parse::<i8>)
        {
            // The original Enigma2 WebInterface also accepts -1 to read.
            None | Some(Ok(-1)) => {
                let available = tv_power(&state) != "unavailable";
                let message = if available {
                    "Status"
                } else {
                    TV_POWER_UNAVAILABLE
                };
                return ack(format, endpoint, available, message, &state, StatusCode::OK);
            }
            _ if method == Method::HEAD => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
            Some(Ok(0)) => power_command(&state, None),
            Some(Ok(4)) => power_command(&state, Some(TvPowerAction::Wake)),
            Some(Ok(5)) => power_command(&state, Some(TvPowerAction::Standby)),
            _ => Err("Unsupported power state; use 0 (toggle), 4 (wake), or 5 (standby)"),
        },
        Subservices => return service_list(format, current_service(&state).into_iter()),
        Bouquets => return bouquet_list(format, &state, args.stype.as_deref() == Some("radio")),
        Services => return services(format, &state, service),
        AllServices => {
            return all_services(
                format,
                &state,
                matches!(args.kind.as_deref(), Some("radio" | "1")),
            );
        }
        EpgNow => return epg_now(format, &state, args.bouquet.as_deref().unwrap_or_default()),
        AudioTracks => return track_status(format, &state, TrackKind::Audio),
        Subtitles => return track_status(format, &state, TrackKind::Subtitle),
        MediaCurrent => return media_current(format, &state),
        MediaList => return media_list(format, &state, args.path.as_deref().unwrap_or_default()),
        Volume if set == "state" => {
            return ack(format, endpoint, true, "Status", &state, StatusCode::OK);
        }
        Volume => volume_command(set),
        Zap => playback_target(&state, service, "now", true),
        MediaPlay if matches!(args.root.as_deref(), None | Some("" | "playlist")) => {
            playback_target(
                &state,
                file,
                "now",
                args.root.as_deref() != Some("playlist"),
            )
        }
        MediaPlay => Err("Unsupported media player root"),
        MediaAdd => playback_target(&state, file, "queue", true),
        MediaCommand => match args.command.as_deref() {
            Some(op @ ("play" | "pause" | "stop" | "next" | "previous")) => Ok(json!({"op":op})),
            Some("shuffle") => Ok(
                json!({"op":"shuffle","playlist":state["active_playlist"].as_str().unwrap_or_default()}),
            ),
            _ => Err("Unsupported media player command"),
        },
        Remote => remote_button(&state, &args),
        SelectAudioTrack => select_track(&state, TrackKind::Audio, id),
        SelectSubtitle => select_track(&state, TrackKind::Subtitle, id),
        Seek => args
            .position
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .ok_or("Invalid seek position")
            .and_then(|position| seek(&state, position)),
    };
    let command = match command {
        Ok(command) => command,
        Err(message) => return ack(format, endpoint, false, message, &state, StatusCode::OK),
    };
    drop(state);
    let failure = if command["op"] == "tv_power" {
        "TV power command failed"
    } else {
        "Playback command failed"
    };
    let (success, message, status) = match remote_command(&web, PROTOCOL, command).await {
        Ok(_) => (true, "Command accepted", StatusCode::OK),
        // Never send raw controller diagnostics through an unauthenticated
        // protocol reply. The snapshot carries user-facing TV power errors.
        Err(error) => (
            false,
            failure,
            if error.0 == StatusCode::BAD_REQUEST {
                StatusCode::OK
            } else {
                error.0
            },
        ),
    };
    let state = web.snapshot();
    ack(format, endpoint, success, message, &state, status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_zap_the_correct_list_when_saved_playlist_is_active() {
        let clip = || json!({"key":"same","title":"Public"});
        let state = Snapshot::from_json(
            json!({"active_playlist":"saved-a", "queue":[clip()],"standalone":[clip()],
            "playlists":[{"key":"saved-a","items":[]},{"key":"other","items":[clip()]}]}),
        );
        for list in ["", "saved-a", "other"] {
            let playlist = playlists(&state).find(|p| p.key == list).unwrap();
            let bouquet = Bouquet::Clips(playlist).service(&state);
            let b = services_in(&state, &bouquet.reference).unwrap();
            let reference = b.services(&state).next().unwrap().reference;
            assert_eq!(
                playback_target(&state, &reference, "now", true).unwrap(),
                json!({"op":"playlist_play","playlist":list,"key":"same"})
            );
        }
        assert!(playback_target(&state, &service_ref("unknown", "same"), "now", true).is_err());
    }

    #[tokio::test]
    async fn native_bouquets_discover_and_zap_shortcuts_without_replacing_clip_services() {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use tokio::{
            net::TcpListener,
            sync::{mpsc, watch},
        };

        use super::super::{Activity, AllowedHosts, KodiListeners, router};

        let mut state = json!({
            "active_playlist":"active", "current":"now", "playback_active":true,
            "player":{"status":"playing","position":45,"duration":90}, "tv":{"power":"on"},
            "queue":[{"key":"other","title":"Other clip"},{"key":"now","title":"Current clip","duration":90}],
            "standalone":[{"key":"queued","title":"Queued clip"}],
            "playback":{"active":{"current":"other"},"later":{"current":"remembered"}},
            "playlists":[
                {"key":"active","name":"A & B","items":[]},
                {"key":"later","name":"Later","items":[
                    {"key":"photo","provider":"immich","title":"Private asset","thumbnail":"/api/photos/image/private"},
                    {"key":"first","title":"First clip","url":"https://private.example/playback"},
                    {"key":"deleted","title":"Removed clip","status":"deleted"},
                    {"key":"remembered","title":"Saved clip"}
                ]},
                {"key":"empty","name":"Empty","items":[]},
                {"key":"local-only","name":"Local list","items":[{"key":"local","local":true,"title":"/private/media.mov"}]},
                {"key":"name-collision","name":"Playlist shortcuts","items":[]},
                {"key":"suffix-collision","name":"Playlist shortcuts (LineUp)","items":[]}
            ]
        });
        let (snapshots, rx) = watch::channel(Arc::new(Snapshot::from_json(state.clone())));
        let (tx, mut commands) = mpsc::channel(1);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(
                    hosts,
                    tx,
                    rx,
                    mpsc::channel(1).0,
                    Activity::default(),
                    Arc::default(),
                    crate::immich::Photos::default(),
                    KodiListeners::default(),
                )
                .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let get = |path| http.get(format!("{origin}{path}"));
        let read = |request: reqwest::RequestBuilder| async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        };

        let about = read(get("/api/about")).await;
        assert_eq!(about["info"]["ifaces"], json!([{"mac":null}]));
        assert_eq!(about["info"]["model"], "LineUp");
        assert_eq!(about["info"]["brand"], "LineUp");

        // openwebifpy 4.3.1 loads TV and radio bouquet pairs, then maps each
        // selected bouquet's epgnow sname to sref for zap.
        let tv = read(get("/api/bouquets").query(&[("stype", "tv")])).await;
        let radio = read(get("/api/bouquets").query(&[("stype", "radio")])).await;
        assert_eq!(radio["bouquets"], json!([]));
        assert_eq!(tv["bouquets"][0][1], "Queue");
        assert_eq!(tv["bouquets"][1][1], "Playlist shortcuts (LineUp 2)");
        assert_eq!(tv["bouquets"][6][1], "Playlist shortcuts");
        let queue_bref = tv["bouquets"][0][0].as_str().unwrap();
        let shortcuts_bref = tv["bouquets"][1][0].as_str().unwrap();
        let later_bref = tv["bouquets"][3][0].as_str().unwrap();

        let sources = read(get("/api/epgnow").query(&[("bRef", shortcuts_bref)])).await;
        let sources = sources["events"].as_array().unwrap();
        let names = |value: &Value| value["sname"].as_str().unwrap().to_owned();
        assert_eq!(
            sources.iter().map(names).collect::<Vec<_>>(),
            ["Queue", "A & B", "Later"]
        );
        let queue = sources[0]["sref"].as_str().unwrap();
        let active = sources[1]["sref"].as_str().unwrap();
        let later = sources[2]["sref"].as_str().unwrap();
        assert_eq!(
            later,
            "4097:0:1:0:0:0:0:0:0:0:lineup%3a//playlist/saved-later"
        );

        let default = read(get("/api/epgnow").query(&[("bRef", queue_bref)])).await;
        assert_eq!(default["events"][0]["sname"], "Queued clip");
        let recursive = read(get("/api/getallservices")).await;
        assert_eq!(
            recursive["services"][1]["subservices"][2]["servicereference"],
            later
        );
        let clips = read(get("/api/getservices").query(&[("sRef", later_bref)])).await;
        assert_eq!(
            clips["services"],
            json!([
                {"servicename":"First clip","servicereference":service_ref("later","first")},
                {"servicename":"Saved clip","servicereference":service_ref("later","remembered")}
            ])
        );
        let clip = clips["services"][0]["servicereference"].as_str().unwrap();

        let body = get("/web/epgnow")
            .query(&[("bRef", shortcuts_bref)])
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let xml = roxmltree::Document::parse(&body).unwrap();
        assert!(xml.root_element().has_tag_name("e2eventlist"));
        assert!(xml.descendants().any(|node| node.has_tag_name("e2eventservicename") && node.text() == Some("A & B")));
        assert!(
            xml.descendants()
                .any(|node| node.has_tag_name("e2eventservicereference")
                    && node.text() == Some(later))
        );

        let status = read(get("/api/statusinfo")).await;
        assert_eq!(status["currservice_station"], "Current clip");
        assert_eq!(
            status["currservice_serviceref"],
            service_ref("active", "now")
        );
        assert_eq!(status["position"], 45.0);
        assert_eq!(status["inStandby"], "false");

        for (path, reference, playlist, key) in [
            ("/api/zap", active, "active", "now"),
            ("/api/zap", later, "later", "remembered"),
            ("/api/zap", queue, "", "queued"),
            ("/web/zap", clip, "later", "first"),
        ] {
            let (response, ()) = tokio::join!(
                get(path).query(&[("sRef", reference)]).send(),
                async {
                    let (command, reply) =
                        tokio::time::timeout(Duration::from_secs(2), commands.recv())
                            .await
                            .unwrap()
                            .unwrap();
                    assert_eq!(
                        command,
                        crate::controller::Request::Command(
                            json!({"op":"playlist_play","playlist":playlist,"key":key,"_client":"Enigma2"})
                        )
                    );
                    reply.send(Ok(json!({}))).unwrap();
                }
            );
            let response = response.unwrap().error_for_status().unwrap();
            if path.starts_with("/web/") {
                assert!(
                    response
                        .text()
                        .await
                        .unwrap()
                        .contains("<e2state>True</e2state>")
                );
            } else {
                assert_eq!(response.json::<Value>().await.unwrap()["result"], true);
            }
        }

        // A stored shortcut points to the list, not the previously advertised
        // order or cursor. A private stored cursor falls back to a public clip.
        state["standalone"] = json!([]);
        state["playback"]["later"]["current"] = json!("photo");
        snapshots.send_replace(Arc::new(Snapshot::from_json(state.clone())));
        let (response, ()) = tokio::join!(read(get("/api/zap").query(&[("sRef", later)])), async {
            let (command, reply) = tokio::time::timeout(Duration::from_secs(2), commands.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                command,
                crate::controller::Request::Command(
                    json!({"op":"playlist_play","playlist":"later","key":"first","_client":"Enigma2"})
                )
            );
            reply.send(Ok(json!({}))).unwrap();
        });
        assert_eq!(response["result"], true);
        let tv = read(get("/api/bouquets").query(&[("stype", "tv")])).await;
        assert_eq!(tv["bouquets"][0][0], shortcuts_bref);
        assert_eq!(tv["bouquets"][1][0], queue_bref);

        state["playlists"].as_array_mut().unwrap().remove(1);
        snapshots.send_replace(Arc::new(Snapshot::from_json(state)));
        let forged = service_ref("local-only", "local");
        let bad_reference = format!("{SERVICE_PREFIX}playlist/saved-%2Fetc%2Fpasswd");
        for reference in [queue, later, clip, forged.as_str(), bad_reference.as_str()] {
            let ack = read(get("/api/zap").query(&[("sRef", reference)])).await;
            assert_eq!(ack["result"], false);
        }
        let stale = read(get("/api/epgnow").query(&[("bRef", later_bref)])).await;
        assert_eq!(stale["events"], json!([]));
        assert!(commands.try_recv().is_err());
        server.abort();
    }

    #[test]
    fn an_iptv_reference_unwraps_only_a_validated_youtube_link() {
        let state = Snapshot::default();
        let input = "4097:0:1:0:0:0:0:0:0:0:https%3a//www.youtube.com/watch?v=abcdefghijk&t=42:Friendly name";
        assert_eq!(
            playback_target(&state, input, "now", true).unwrap(),
            json!({"op":"add","url":"https://www.youtube.com/watch?v=abcdefghijk&t=42","playlist":false,"target":"now"})
        );
        assert_eq!(
            decode_reference_path("https%3A//youtu.be/abcdefghijk?q=a+b%2520").as_deref(),
            Some("https://youtu.be/abcdefghijk?q=a+b%20"),
        );
        let playlist =
            "5002:0:1:0:0:0:0:0:0:0:plugin%3a//plugin.video.youtube/play/?playlist_id=PLabcdefghij";
        assert_eq!(
            playback_target(&state, playlist, "queue", true).unwrap(),
            json!({"op":"add","url":"https://www.youtube.com/playlist?list=PLabcdefghij","playlist":true,"target":"queue"})
        );
        for bad in [
            "4097:0:1:0:0:0:0:0:0:0:file%3a///etc/passwd:Local",
            "4097:0:1:0:0:0:0:0:0:0:https%3a//www.youtube.com@127.0.0.1/watch?v=abcdefghijk",
            "4097:0:1:0:0:0:0:0:0:0:https%3a//youtu.be/abcdefghijk%00",
            "4097:0:1:0:0:0:0:0:0:0:%FF",
        ] {
            assert!(
                playback_target(&state, bad, "now", true).is_err(),
                "accepted {bad}"
            );
        }
    }

    #[test]
    fn private_and_local_entries_do_not_have_remote_service_references() {
        let state = Snapshot::from_json(
            json!({"queue":[{"key":"local","local":true,"title":"private.mov"},
            {"key":"photo","provider":"immich","title":"Photo"}],"playback_active":true,"current":"photo"}),
        );
        assert!(current_service(&state).is_none());
        assert!(channels("", items(&state["queue"])).next().is_none());
        assert!(playback_target(&state, &service_ref("", "local"), "now", true).is_err());
        assert!(playback_target(&state, &service_ref("", "photo"), "now", true).is_err());
    }

    #[test]
    fn xml_metadata_cannot_insert_elements_or_invalid_code_points() {
        let mut xml = Xml(String::new());
        xml.text("e2servicename", "a </e2servicename> & \"'📺\0\u{ffff}");
        assert_eq!(
            xml.0,
            "<e2servicename>a &lt;/e2servicename&gt; &amp; &quot;&apos;📺��</e2servicename>"
        );
    }

    #[test]
    fn rewind_targets_the_selected_clip_and_clamps_at_zero() {
        let state = Snapshot::from_json(
            json!({"current":"clip","queue":[{"key":"clip"}],"player":{"position":3}}),
        );
        let args = Args {
            command: Some("168".into()),
            ..Args::default()
        };
        assert_eq!(
            remote_button(&state, &args).unwrap(),
            json!({"op":"seek","position":0.0,"key":"clip"})
        );
    }

    #[tokio::test]
    async fn power_routes_only_control_tv_and_report_native_standby_state() {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use tokio::{
            net::TcpListener,
            sync::{mpsc, watch},
        };

        use super::super::{Activity, AllowedHosts, KodiListeners, router};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let origin = hosts.base_url();
        let (tx, mut commands) = mpsc::channel(1);
        let snapshot = |power, error: Option<&str>| {
            Arc::new(Snapshot::from_json(
                json!({"tv":{"power":power,"power_error":error}}),
            ))
        };
        let (snapshots, rx) = watch::channel(snapshot("on", None));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                router(
                    hosts,
                    tx,
                    rx,
                    mpsc::channel(1).0,
                    Activity::default(),
                    Arc::default(),
                    crate::immich::Photos::default(),
                    KodiListeners::default(),
                )
                .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let url = |path| format!("{origin}{path}");
        for (power, standby, error) in [
            ("on", false, None),
            ("sleeping", true, None),
            ("standby", true, None),
            ("waking", false, None),
            ("unavailable", false, Some("CEC <unavailable>")),
        ] {
            snapshots.send_replace(snapshot(power, error));
            let read = http.get(url("/api/powerstate")).send().await.unwrap();
            let status = http.get(url("/api/statusinfo")).send().await.unwrap();
            let read: Value = read.json().await.unwrap();
            let status: Value = status.json().await.unwrap();
            assert_eq!(read["result"], power != "unavailable");
            assert_eq!(read["instandby"], standby);
            assert_eq!(status["inStandby"], standby.to_string());
            for value in [read, status] {
                assert_eq!(value["power"], power);
                assert_eq!(value["power_error"], json!(error));
            }
            for (endpoint, tag) in [
                ("powerstate?newstate=-1", "e2powerstate"),
                ("statusinfo", "e2statusinfo"),
            ] {
                let body = http
                    .get(format!("{origin}/web/{endpoint}"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                let xml = roxmltree::Document::parse(&body).unwrap();
                let root = xml.root_element();
                assert!(root.has_tag_name(tag));
                let field = |tag| {
                    root.children()
                        .find(|node| node.has_tag_name(tag))
                        .and_then(|node| node.text())
                };
                assert_eq!(
                    field("e2instandby"),
                    Some(if standby { "true" } else { "false" })
                );
                assert_eq!(field("e2power"), Some(power));
                assert_eq!(field("e2powererror"), error);
            }
        }

        let unavailable = http
            .get(url("/api/powerstate?newstate=4"))
            .send()
            .await
            .unwrap();
        assert_eq!(unavailable.json::<Value>().await.unwrap()["result"], false);
        snapshots.send_replace(snapshot("on", None));
        for value in ["1", "2", "3", "6", "reboot"] {
            let refused = http
                .get(format!("{origin}/api/powerstate?newstate={value}"))
                .send()
                .await
                .unwrap();
            assert_eq!(refused.json::<Value>().await.unwrap()["result"], false);
        }
        let cross_site = http
            .get(url("/api/powerstate?newstate=5"))
            .header("sec-fetch-site", "cross-site")
            .send()
            .await
            .unwrap();
        assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
        for path in [
            "/api/powerstate?newstate=5",
            "/web/powerstate?newstate=0",
            "/api/remotecontrol?command=116",
        ] {
            assert_eq!(
                http.head(url(path)).send().await.unwrap().status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
        assert_eq!(
            http.head(url("/web/powerstate"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let long = http
            .get(url("/api/remotecontrol?command=116&type=long"))
            .send()
            .await
            .unwrap();
        assert_eq!(long.json::<Value>().await.unwrap()["result"], false);
        assert!(commands.try_recv().is_err());

        for (path, before, target, power, success) in [
            (
                "/api/powerstate?newstate=5",
                "on",
                "standby",
                "sleeping",
                true,
            ),
            (
                "/api/remotecontrol?command=116",
                "standby",
                "wake",
                "waking",
                true,
            ),
            (
                "/api/powerstate?newstate=0",
                "on",
                "standby",
                "sleeping",
                true,
            ),
            (
                "/api/powerstate?newstate=0",
                "standby",
                "wake",
                "waking",
                true,
            ),
            (
                "/api/remotecontrol?command=82",
                "on",
                "standby",
                "sleeping",
                true,
            ),
            (
                "/web/powerstate?newstate=4",
                "standby",
                "wake",
                "waking",
                true,
            ),
            (
                "/api/powerstate?newstate=4",
                "standby",
                "wake",
                "standby",
                false,
            ),
        ] {
            snapshots.send_replace(snapshot(before, None));
            let (response, ()) = tokio::join!(http.get(url(path)).send(), async {
                let (command, reply) =
                    tokio::time::timeout(Duration::from_secs(2), commands.recv())
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(
                    command,
                    crate::controller::Request::Command(
                        json!({"op":"tv_power","action":target,"_client":"Enigma2"})
                    )
                );
                snapshots.send_replace(snapshot(power, None));
                let result = if success {
                    Ok(json!({}))
                } else {
                    Err(anyhow::anyhow!("private diagnostic"))
                };
                reply.send(result).unwrap();
            });
            let response = response.unwrap().error_for_status().unwrap();
            if path.starts_with("/web/") {
                let body = response.text().await.unwrap();
                assert!(body.contains("<e2instandby>false</e2instandby>"));
                assert!(body.contains("<e2result>True</e2result>"));
                continue;
            }
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["result"], success);
            if path.starts_with("/api/powerstate") {
                assert_eq!(body["power"], power);
                assert_eq!(body["instandby"], target == "standby" || !success);
            }
            if !success {
                assert_eq!(body["message"], "TV power command failed");
            }
        }
        server.abort();
    }

    #[test]
    fn track_selectors_are_indices_scoped_to_the_current_catalog() {
        let state = Snapshot::from_json(
            json!({"current":"clip","queue":[{"key":"clip"}],"playback_active":true,
            "tracks":{"video":true,"audio":[{"id":"audio_explicit","label":"French"}],
                "subtitles":[{"id":"sub_manual_en","label":"English","url":"https://private"}]}}),
        );
        assert_eq!(
            select_track(&state, TrackKind::Audio, "0").unwrap(),
            json!({"op":"audio_track","key":"clip","id":""})
        );
        assert_eq!(
            select_track(&state, TrackKind::Audio, "1").unwrap()["id"],
            "audio_explicit"
        );
        assert_eq!(
            select_track(&state, TrackKind::Subtitle, "0").unwrap()["id"],
            "sub_manual_en"
        );
        assert_eq!(
            select_track(&state, TrackKind::Subtitle, "-1").unwrap()["id"],
            ""
        );
        assert!(select_track(&state, TrackKind::Subtitle, "1").is_err());
    }
}

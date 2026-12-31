use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use super::{
    Access, RpcError, RpcResult,
    backend::{
        self, ApiError, KodiEdit, KodiPlaylistEdit, KodiPosition, KodiRepeat, MAX_KODI_ADD,
        POWER_CONTROL, RemoteLink, TvPowerAction, WebState, linux_only, remote_command,
        remote_kodi_playlist, snapshot, youtube,
    },
    view::{self, Subscriptions, Track, VIDEO, View},
};

#[path = "methods/files.rs"]
mod files;
#[path = "methods/music.rs"]
mod music;

const ADDON: &str = "plugin.video.youtube";
const CEC_ADDON: &str = "script.json-cec";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Permission {
    ReadData,
    ControlPlayback,
    ControlPower,
    ControlNotify,
    Navigate,
    ExecuteAddon,
}

impl Permission {
    fn name(self) -> &'static str {
        match self {
            Self::ReadData => "ReadData",
            Self::ControlPlayback => "ControlPlayback",
            Self::ControlPower => "ControlPower",
            Self::ControlNotify => "ControlNotify",
            Self::Navigate => "Navigate",
            Self::ExecuteAddon => "ExecuteAddon",
        }
    }
}

struct Method {
    name: &'static str,
    permission: Permission,
    transport: &'static str,
    params: &'static [(&'static str, bool, &'static str)],
    returns: &'static str,
    description: &'static str,
}

macro_rules! methods {
    ($($name:literal $auth:ident $transport:literal [$($key:literal $required:literal $ty:literal),*] $returns:literal $description:literal;)*) => {
        static METHODS: &[Method] = &[$(Method { name:$name, permission:Permission::$auth,
            transport:$transport, params:&[$(($key, $required, $ty)),*], returns:$returns, description:$description }),*];
    };
}

methods! {
    "JSONRPC.Ping" ReadData "Response" [] "string" "Test the connection.";
    "JSONRPC.Version" ReadData "Response" [] "object" "Report the supported Kodi JSON-RPC API family.";
    "JSONRPC.Permission" ReadData "Response" [] "object" "Report the available permission classes.";
    "JSONRPC.Introspect" ReadData "Response" ["getdescriptions" false "boolean", "getmetadata" false "boolean", "filterbytransport" false "boolean", "filter" false "object"] "object" "Describe supported methods.";
    "JSONRPC.GetConfiguration" ReadData "Announcing" [] "object" "Read this connection's notification subscriptions.";
    "JSONRPC.SetConfiguration" ControlNotify "Announcing" ["notifications" false "object"] "object" "Change this connection's notification subscriptions.";
    "Application.GetProperties" ReadData "Response" ["properties" true "array"] "object" "Read volume, mute and application identity.";
    "Application.SetVolume" ControlPlayback "Response" ["volume" true "any"] "integer" "Set or step the volume.";
    "Application.SetMute" ControlPlayback "Response" ["mute" true "any"] "boolean" "Mute or restore the volume.";
    "System.GetProperties" ReadData "Response" ["properties" true "array"] "object" "Read TV standby capabilities; LineUp does not control host power.";
    "System.Suspend" ControlPower "Response" [] "string" "Put the HDMI-CEC TV in standby without suspending the host.";
    "System.Shutdown" ControlPower "Response" [] "string" "Put the HDMI-CEC TV in standby without shutting down the host.";
    "LineUp.GetTVPower" ReadData "Response" [] "object" "Read TV power (on, standby, sleeping, waking or unavailable) and nullable power_error.";
    "LineUp.SetTVPower" ControlPower "Response" ["action" true "string"] "string" "Request TV power explicitly: standby or wake.";
    "Files.GetSources" ReadData "Response" ["media" true "string", "limits" false "object", "sort" false "object"] "object" "Find the LineUp video playlist source.";
    "Files.GetDirectory" ReadData "Response" ["directory" true "string", "media" false "string", "properties" false "array", "sort" false "object", "limits" false "object"] "object" "Browse the LineUp source or a playlist.";
    "AudioLibrary.GetAlbums" ReadData "Response" ["properties" false "array", "limits" false "object", "sort" false "object", "filter" false "object"] "object" "Browse LineUp playlists as Kodi albums.";
    "AudioLibrary.GetAlbumDetails" ReadData "Response" ["albumid" true "integer", "properties" false "array"] "object" "Read metadata for a LineUp playlist.";
    "AudioLibrary.GetSongs" ReadData "Response" ["properties" false "array", "limits" false "object", "sort" false "object", "filter" false "object"] "object" "Browse public clips, optionally in one album.";
    "AudioLibrary.GetSongDetails" ReadData "Response" ["songid" true "integer", "properties" false "array"] "object" "Read metadata for a public LineUp clip.";
    "Player.GetActivePlayers" ReadData "Response" [] "array" "Find the active LineUp player.";
    "Player.GetPlayers" ReadData "Response" ["media" false "string"] "array" "Find the LineUp player.";
    "Player.GetProperties" ReadData "Response" ["playerid" true "integer", "properties" true "array"] "object" "Read playback position, queue options and media tracks.";
    "Player.GetItem" ReadData "Response" ["playerid" true "integer", "properties" false "array"] "object" "Read metadata for the active media item.";
    "Player.Open" ControlPlayback "Response" ["item" true "object", "options" false "object"] "string" "Play a browsed LineUp playlist or clip, a YouTube link, or an active queue item.";
    "Player.PlayPause" ControlPlayback "Response" ["playerid" true "integer", "play" false "any"] "object" "Play, pause or toggle playback.";
    "Player.Stop" ControlPlayback "Response" ["playerid" true "integer"] "string" "Stop playback.";
    "Player.SetSpeed" ControlPlayback "Response" ["playerid" true "integer", "speed" true "integer"] "object" "Pause (0) or play at normal speed (1).";
    "Player.Seek" ControlPlayback "Response" ["playerid" true "integer", "value" true "any"] "object" "Seek by time, percentage, step or relative seconds.";
    "Player.GoTo" ControlPlayback "Response" ["playerid" true "integer", "to" true "any"] "string" "Play the next, previous or indexed queue item.";
    "Player.SetRepeat" ControlPlayback "Response" ["playerid" true "integer", "repeat" true "string"] "string" "Set or cycle the active playlist's repeat mode.";
    "Player.SetShuffle" ControlPlayback "Response" ["playerid" true "integer", "shuffle" true "any"] "string" "Shuffle the active playlist once.";
    "Player.SetAudioStream" ControlPlayback "Response" ["playerid" true "integer", "stream" true "any"] "string" "Select or cycle an available audio track.";
    "Player.SetSubtitle" ControlPlayback "Response" ["playerid" true "integer", "subtitle" true "any", "enable" false "boolean"] "string" "Select, cycle or disable an available subtitle track.";
    "Playlist.GetPlaylists" ReadData "Response" [] "array" "Discover the active LineUp queue.";
    "Playlist.GetProperties" ReadData "Response" ["playlistid" true "integer", "properties" true "array"] "object" "Read the active queue's type and size.";
    "Playlist.GetItems" ReadData "Response" ["playlistid" true "integer", "properties" false "array", "limits" false "object", "sort" false "object"] "object" "Read a page of active queue items.";
    "Playlist.Add" ControlPlayback "Response" ["playlistid" true "integer", "item" true "any"] "string" "Append YouTube media to the active queue, or stage an album or song in Kodi music playlist 0.";
    "Playlist.Insert" ControlPlayback "Response" ["playlistid" true "integer", "position" true "integer", "item" true "any"] "string" "Insert YouTube videos at a queue position.";
    "Playlist.Remove" ControlPlayback "Response" ["playlistid" true "integer", "position" true "integer"] "string" "Remove a queue item by position.";
    "Playlist.Swap" ControlPlayback "Response" ["playlistid" true "integer", "position1" true "integer", "position2" true "integer"] "string" "Swap two queue positions.";
    "Playlist.Clear" ControlPlayback "Response" ["playlistid" true "integer"] "string" "Clear the active queue or Kodi music selection.";
    "Addons.GetAddons" ReadData "Response" ["type" false "string", "content" false "string", "enabled" false "any", "properties" false "array", "limits" false "object"] "object" "Discover the supported YouTube link handler.";
    "Addons.GetAddonDetails" ReadData "Response" ["addonid" true "string", "properties" false "array"] "object" "Read the supported YouTube link handler's capabilities.";
    "Addons.ExecuteAddon" ExecuteAddon "Response" ["addonid" true "string", "params" true "any", "wait" false "boolean"] "string" "Play a YouTube link or handle script.json-cec with command activate, standby or toggle. Does not launch add-ons.";
    "Input.Up" Navigate "Response" [] "string" "Move LineUp's TV focus up.";
    "Input.Down" Navigate "Response" [] "string" "Move LineUp's TV focus down.";
    "Input.Left" Navigate "Response" [] "string" "Move LineUp's TV focus left.";
    "Input.Right" Navigate "Response" [] "string" "Move LineUp's TV focus right.";
    "Input.Select" Navigate "Response" [] "string" "Activate the focused TV control.";
    "Input.Back" Navigate "Response" [] "string" "Go back on the TV screen.";
    "Input.ContextMenu" Navigate "Response" [] "string" "Open the LineUp TV overlay.";
    "Input.ShowOSD" Navigate "Response" [] "string" "Open the LineUp TV overlay.";
    "Input.ExecuteAction" Navigate "Response" ["action" true "string"] "string" "Send a supported navigation, media or TV power action.";
}

struct Params<'a> {
    method: &'a Method,
    value: &'a Value,
}

impl<'a> Params<'a> {
    fn new(method: &'a Method, value: &'a Value) -> RpcResult<Self> {
        match value {
            Value::Object(object)
                if object.keys().any(|key| {
                    !method
                        .params
                        .iter()
                        .any(|(param, _, _)| key.as_str() == *param)
                }) =>
            {
                return Err(RpcError::Params);
            }
            Value::Array(values) if values.len() > method.params.len() => {
                return Err(RpcError::Params);
            }
            _ => {}
        }
        let params = Self { method, value };
        for (name, required, kind) in method.params {
            if let Some(value) = params.get(name) {
                let correct = match *kind {
                    "any" => true,
                    "string" => value.is_string(),
                    "integer" => value.is_i64() || value.is_u64(),
                    "object" => value.is_object(),
                    "array" => value.is_array(),
                    "boolean" => value.is_boolean(),
                    _ => unreachable!(),
                };
                if !correct {
                    return Err(RpcError::Params);
                }
            } else if *required {
                return Err(RpcError::Params);
            }
        }
        Ok(params)
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        if self.value.is_array() {
            let index = self
                .method
                .params
                .iter()
                .position(|(key, _, _)| *key == name)?;
            self.value.get(index)
        } else {
            self.value.get(name)
        }
    }

    fn value(&self, name: &str) -> &'a Value {
        self.get(name).unwrap_or(&Value::Null)
    }

    fn fields(&self) -> RpcResult<Vec<&'a str>> {
        let Some(values) = self.get("properties").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        if values.len() > 96 {
            return Err(RpcError::Params);
        }
        let mut fields = Vec::with_capacity(values.len());
        for field in values {
            let field = field
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .ok_or(RpcError::Params)?;
            if fields.contains(&field) {
                return Err(RpcError::Params);
            }
            fields.push(field);
        }
        Ok(fields)
    }

    fn index(&self, name: &str) -> RpcResult<usize> {
        index(self.value(name))
    }

    fn check_id(&self, name: &str) -> RpcResult<()> {
        (self.value(name).as_u64() == Some(VIDEO))
            .then_some(())
            .ok_or(RpcError::Params)
    }
}

fn index(value: &Value) -> RpcResult<usize> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(RpcError::Params)
}

fn toggle(value: &Value, current: bool) -> RpcResult<bool> {
    if value == "toggle" {
        Ok(!current)
    } else {
        value.as_bool().ok_or(RpcError::Params)
    }
}

fn api_error(error: ApiError) -> RpcError {
    match error.0 {
        StatusCode::TOO_MANY_REQUESTS
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::GATEWAY_TIMEOUT => RpcError::Unavailable,
        _ => RpcError::Failed,
    }
}

async fn command(web: &WebState, value: Value) -> RpcResult<Value> {
    remote_command(web, "Kodi", value).await.map_err(api_error)
}

async fn ack(web: &WebState, value: Value) -> RpcResult<Value> {
    command(web, value).await?;
    Ok(json!("OK"))
}

fn key(entry: Option<&Value>) -> RpcResult<&str> {
    entry
        .and_then(|entry| entry["key"].as_str())
        .ok_or(RpcError::Params)
}

fn active(view: View<'_>) -> RpcResult<&str> {
    view.active_key().ok_or(RpcError::Failed)
}

pub(super) async fn invoke(
    web: &WebState,
    name: &str,
    value: Value,
    access: Access,
    config: &mut Option<Subscriptions>,
) -> RpcResult<Value> {
    let method = METHODS
        .iter()
        .find(|method| method.name.eq_ignore_ascii_case(name))
        .ok_or(RpcError::Method)?;
    if !available(method, access, config.is_some()) {
        return Err(RpcError::Method);
    }
    let params = Params::new(method, &value)?;
    match method.name {
        "JSONRPC.Ping" => return Ok(json!("pong")),
        "JSONRPC.Version" => return Ok(json!({"version":{"major":6,"minor":32,"patch":5}})),
        "JSONRPC.Permission" => return Ok(permissions(access, config.is_some())),
        "JSONRPC.Introspect" => return introspect(&params, access, config.is_some()),
        "Files.GetSources" => return files::sources(&params),
        "JSONRPC.GetConfiguration" => return Ok(config.as_ref().ok_or(RpcError::Method)?.value()),
        "JSONRPC.SetConfiguration" => {
            let config = config.as_mut().ok_or(RpcError::Method)?;
            if let Some(notifications) = params.get("notifications") {
                config.set(notifications)?;
            }
            return Ok(config.value());
        }
        _ => {}
    }

    let state = snapshot(web);
    let view = View(&state);
    if params.value("playlistid").as_u64() == Some(0) {
        match method.name {
            // Home Assistant stages album/song playback in Kodi's music
            // playlist, not the real LineUp video queue.
            "Playlist.Clear" => {
                *backend::music(web).lock().unwrap() = None;
                return Ok(json!("OK"));
            }
            "Playlist.Add" => return music::stage(web, view, params.value("item")),
            _ => {}
        }
    }
    if params.get("playerid").is_some() {
        params.check_id("playerid")?;
        active(view)?;
    }
    if params.get("playlistid").is_some() {
        params.check_id("playlistid")?;
    }
    match method.name {
        "Files.GetDirectory" => files::directory(view, &params),
        "AudioLibrary.GetAlbums"
        | "AudioLibrary.GetAlbumDetails"
        | "AudioLibrary.GetSongs"
        | "AudioLibrary.GetSongDetails" => music::browse(view, &params),
        "Application.GetProperties" => view::project(&params.fields()?, |field| {
            Some(match field {
                "volume" => json!(view.volume()),
                "muted" => json!(view.muted()),
                "name" => json!("LineUp"),
                "version" => {
                    json!({"major":16,"minor":1,"revision":concat!("LineUp ", env!("CARGO_PKG_VERSION")),"tag":"stable"})
                }
                _ => return None,
            })
        }),
        "Application.SetVolume" => {
            let volume = params.value("volume");
            let op = match volume.as_str() {
                Some("increment") => json!({"op":"remote","key":"volume_up"}),
                Some("decrement") => json!({"op":"remote","key":"volume_down"}),
                _ => {
                    json!({"op":"settings","patch":{"volume":volume.as_u64().filter(|v| *v <= 100).ok_or(RpcError::Params)?}})
                }
            };
            command(web, op).await?;
            Ok(json!(View(&snapshot(web)).volume()))
        }
        "Application.SetMute" => {
            let mute = params.value("mute");
            command(
                web,
                if mute == "toggle" {
                    json!({"op":"remote","key":"mute"})
                } else {
                    json!({"op":"set_mute","muted":toggle(mute, view.muted())?})
                },
            )
            .await?;
            Ok(json!(View(&snapshot(web)).muted()))
        }
        "System.GetProperties" => view::project(&params.fields()?, |field| match field {
            "canshutdown" | "cansuspend" => {
                Some(json!(POWER_CONTROL && tv_power(view) != "unavailable"))
            }
            "canhibernate" | "canreboot" => Some(json!(false)),
            _ => None,
        }),
        "System.Suspend" | "System.Shutdown" => set_tv_power(web, TvPowerAction::Standby).await,
        "LineUp.GetTVPower" => Ok(json!({
            "power": tv_power(view),
            "power_error": view.0["tv"]["power_error"].as_str(),
        })),
        "LineUp.SetTVPower" => {
            let action = match params.value("action").as_str() {
                Some("standby") => TvPowerAction::Standby,
                Some("wake") => TvPowerAction::Wake,
                _ => return Err(RpcError::Params),
            };
            set_tv_power(web, action).await
        }
        "Player.GetActivePlayers" => Ok(if view.active_key().is_some() {
            json!([{"playerid":VIDEO,"type":"video"}])
        } else {
            json!([])
        }),
        "Player.GetPlayers" => match params.get("media").and_then(Value::as_str).unwrap_or("all") {
            "all" | "video" | "audio" => Ok(
                json!([{"playercoreid":1,"name":"LineUp","type":"internal","playsvideo":true,"playsaudio":true}]),
            ),
            _ => Err(RpcError::Params),
        },
        "Player.GetProperties" => view.player_properties(&params.fields()?),
        "Player.GetItem" => {
            let fields = params.fields()?;
            let mut item = view::item(view.item()?, &fields);
            if view.0["device"]["display"] == true
                && (fields.contains(&"thumbnail") || fields.contains(&"art"))
            {
                let seconds = std::time::SystemTime::UNIX_EPOCH
                    .elapsed()
                    .unwrap_or_default()
                    .as_secs();
                let image = super::screen_art(view, seconds);
                if fields.contains(&"art") {
                    item["art"] = json!({"thumb":image});
                }
                if fields.contains(&"thumbnail") {
                    item["thumbnail"] = Value::String(image);
                }
            }
            Ok(json!({"item":item}))
        }
        "Player.Open" => open(web, view, params.value("item"), params.value("options")).await,
        "Player.PlayPause" => {
            let play = params.get("play").map_or(Ok(None), |value| {
                if value == "toggle" {
                    Ok(None)
                } else {
                    value.as_bool().map(Some).ok_or(RpcError::Params)
                }
            })?;
            play_pause(web, view, play).await
        }
        "Player.SetSpeed" => match params.value("speed").as_i64() {
            Some(0) => play_pause(web, view, Some(false)).await,
            Some(1) => play_pause(web, view, Some(true)).await,
            _ => Err(RpcError::Params),
        },
        "Player.Stop" => ack(web, json!({"op":"stop"})).await,
        "Player.Seek" => {
            seek(web, view, params.value("value")).await?;
            Ok(View(&snapshot(web)).progress())
        }
        "Player.GoTo" => match params.value("to").as_str() {
            Some(op @ ("next" | "previous")) => ack(web, json!({"op":op})).await,
            _ => play_entry(web, view, index(params.value("to"))?).await,
        },
        "Player.SetRepeat" => {
            let value = params.value("repeat");
            let mode = if value == "cycle" {
                None
            } else {
                Some(repeat(value)?)
            };
            playlist_edit(web, view, KodiEdit::Repeat { mode }).await
        }
        "Player.SetShuffle" => {
            if toggle(params.value("shuffle"), false)? {
                playlist_edit(web, view, KodiEdit::Shuffle).await
            } else {
                Ok(json!("OK")) // There is no persistent shuffle setting to turn off.
            }
        }
        "Player.SetAudioStream" => {
            select_track(web, view, Track::Audio, params.value("stream"), true).await
        }
        "Player.SetSubtitle" => {
            select_track(
                web,
                view,
                Track::Subtitle,
                params.value("subtitle"),
                params.value("enable") == true,
            )
            .await
        }
        "Playlist.GetPlaylists" => Ok(json!([{"playlistid":VIDEO,"type":"video"}])),
        "Playlist.GetProperties" => view::project(&params.fields()?, |field| match field {
            "type" => Some(json!("video")),
            "size" => Some(json!(view.queue().len())),
            _ => None,
        }),
        "Playlist.GetItems" => view::playlist_items(
            view,
            &params.fields()?,
            params.value("limits"),
            params.value("sort"),
        ),
        "Playlist.Add" => add_items(web, view, params.value("item"), KodiPosition::Append).await,
        "Playlist.Insert" => {
            let index = params.index("position")?;
            if index > view.queue().len() {
                return Err(RpcError::Params);
            }
            let before = view
                .queue()
                .get(index)
                .map(|entry| key(Some(entry)).map(str::to_owned))
                .transpose()?;
            add_items(
                web,
                view,
                params.value("item"),
                KodiPosition::Insert { before },
            )
            .await
        }
        "Playlist.Remove" => {
            let key = key(view.queue().get(params.index("position")?))?;
            playlist_edit(web, view, KodiEdit::Remove { key: key.into() }).await
        }
        "Playlist.Clear" => playlist_edit(web, view, KodiEdit::Clear).await,
        "Playlist.Swap" => {
            swap(
                web,
                view,
                params.index("position1")?,
                params.index("position2")?,
            )
            .await
        }
        "Addons.GetAddons" => addons(&params),
        "Addons.GetAddonDetails" => {
            if params.value("addonid") != ADDON {
                return Err(RpcError::Params);
            }
            Ok(
                json!({"addon":addon_details(&params.fields()?),"limits":{"start":0,"end":1,"total":1}}),
            )
        }
        "Addons.ExecuteAddon" => {
            let args = params.value("params");
            match params.value("addonid").as_str() {
                Some(ADDON) => ack(web, addon_link(args)?.into_add("now")).await,
                Some(CEC_ADDON) if POWER_CONTROL => {
                    let args = args
                        .as_object()
                        .filter(|args| args.len() == 1)
                        .ok_or(RpcError::Params)?;
                    let action = match args.get("command").and_then(Value::as_str) {
                        Some("standby") => TvPowerAction::Standby,
                        Some("activate") => TvPowerAction::Wake,
                        Some("toggle") => toggle_tv_power(view)?,
                        _ => return Err(RpcError::Params),
                    };
                    set_tv_power(web, action).await
                }
                _ => Err(RpcError::Params),
            }
        }
        "Input.ExecuteAction" => {
            input(
                web,
                view,
                params.value("action").as_str().ok_or(RpcError::Params)?,
            )
            .await
        }
        "Input.Up" => remote(web, "up").await,
        "Input.Down" => remote(web, "down").await,
        "Input.Left" => remote(web, "left").await,
        "Input.Right" => remote(web, "right").await,
        "Input.Select" => remote(web, "ok").await,
        "Input.Back" => remote(web, "back").await,
        "Input.ContextMenu" | "Input.ShowOSD" => remote(web, "menu").await,
        _ => unreachable!("registered Kodi method not implemented"),
    }
}

fn supported(method: &Method) -> bool {
    POWER_CONTROL || method.permission != Permission::ControlPower
}

fn available(method: &Method, access: Access, announcing: bool) -> bool {
    supported(method)
        && (method.permission == Permission::ReadData || matches!(access, Access::Write))
        && (method.transport != "Announcing" || announcing)
}

fn permissions(access: Access, announcing: bool) -> Value {
    json!({"ReadData":true,"ControlPlayback":true,"ControlNotify":announcing,"Navigate":true,
        "ControlPower":POWER_CONTROL && matches!(access, Access::Write),"UpdateData":false,"RemoveData":false,"WriteFile":false,"ControlSystem":false,
        "ControlGUI":false,"ManageAddon":false,"ExecuteAddon":true,"ControlPVR":false,"WriteSetting":false})
}

fn introspect(params: &Params<'_>, access: Access, announcing: bool) -> RpcResult<Value> {
    let mut filter = None;
    if let Some(options) = params.get("filter") {
        let id = options["id"].as_str().ok_or(RpcError::Params)?;
        let kind = options["type"].as_str().ok_or(RpcError::Params)?;
        if !matches!(
            kind,
            "method" | "namespace" | "type" | "notification" | "error"
        ) {
            return Err(RpcError::Params);
        }
        filter = Some((id, kind));
    }
    let metadata = params.value("getmetadata") == true;
    let descriptions = params.value("getdescriptions") != false;
    let filter_transport = params.value("filterbytransport") != false;
    let mut methods = Map::new();
    for method in METHODS {
        if !supported(method) || filter_transport && !available(method, access, announcing) {
            continue;
        }
        if let Some((id, kind)) = filter {
            let candidate = match kind {
                "method" => method.name,
                "namespace" => method
                    .name
                    .split_once('.')
                    .map_or(method.name, |(namespace, _)| namespace),
                _ => continue,
            };
            if !candidate.eq_ignore_ascii_case(id) {
                continue;
            }
        }
        let params: Vec<_> = method
            .params
            .iter()
            .map(|(name, required, ty)| json!({"name":name,"type":ty,"required":required}))
            .collect();
        let returns = match method.name {
            "Files.GetSources" | "Files.GetDirectory" => files::return_schema(method.name),
            _ => json!({"type":method.returns}),
        };
        let mut schema = json!({"type":"method","params":params,"returns":returns});
        if metadata {
            schema["permission"] = json!(method.permission.name());
            schema["transport"] = json!(method.transport);
        }
        if descriptions {
            schema["description"] = json!(match method.name {
                "Addons.ExecuteAddon" if !POWER_CONTROL =>
                    "Play a YouTube link. Does not launch add-ons.",
                "Input.ExecuteAction" if !POWER_CONTROL =>
                    "Send a supported navigation or media action.",
                _ => method.description,
            });
        }
        methods.insert(method.name.into(), schema);
    }
    let mut notifications = Map::new();
    if announcing || !filter_transport {
        for name in [
            "Player.OnPlay",
            "Player.OnAVStart",
            "Player.OnAVChange",
            "Player.OnPause",
            "Player.OnStop",
            "Player.OnSeek",
            "Player.OnPropertyChanged",
            "Playlist.OnAdd",
            "Playlist.OnRemove",
            "Playlist.OnClear",
            "Application.OnVolumeChanged",
        ] {
            if filter.is_none_or(|(id, kind)| {
                (kind == "notification" && id.eq_ignore_ascii_case(name))
                    || (kind == "namespace"
                        && name
                            .split_once('.')
                            .is_some_and(|(namespace, _)| namespace.eq_ignore_ascii_case(id)))
            }) {
                notifications.insert(name.into(), json!({"type":"notification","params":[{"name":"sender","type":"string"},{"name":"data","type":"object"}]}));
            }
        }
    }
    Ok(
        json!({"id":"http://xbmc.org/jsonrpc/ServiceDescription.json","description":"LineUp Kodi-compatible remote control","version":"6.32.5",
        "types":{},"methods":methods,"notifications":notifications}),
    )
}

async fn play_pause(web: &WebState, view: View<'_>, play: Option<bool>) -> RpcResult<Value> {
    if let Some(play) = play {
        if play != (view.speed() != 0) {
            command(
                web,
                if play {
                    json!({"op":"play","key":active(view)?})
                } else {
                    json!({"op":"pause"})
                },
            )
            .await?;
        }
    } else {
        command(web, json!({"op":"toggle"})).await?;
    }
    Ok(json!({"speed":View(&snapshot(web)).speed()}))
}

async fn play_entry(web: &WebState, view: View<'_>, position: usize) -> RpcResult<Value> {
    let key = key(view.queue().get(position))?;
    open_playlist(web, view, view.playlist(), key, false, false, None).await
}

fn repeat(value: &Value) -> RpcResult<KodiRepeat> {
    match value.as_str() {
        Some("off") => Ok(KodiRepeat::Off),
        Some("one") => Ok(KodiRepeat::One),
        Some("all") => Ok(KodiRepeat::All),
        _ => Err(RpcError::Params),
    }
}

async fn open(web: &WebState, view: View<'_>, item: &Value, options: &Value) -> RpcResult<Value> {
    let item = item.as_object().ok_or(RpcError::Params)?;
    let mut resume = None;
    let mut shuffle = false;
    let mut repeat_mode = None;
    if !options.is_null() {
        for (key, value) in options.as_object().ok_or(RpcError::Params)? {
            match key.as_str() {
                "resume" => resume = Some(value.as_bool().ok_or(RpcError::Params)?),
                "shuffled" if value.is_null() => {}
                "shuffled" => shuffle = value.as_bool().ok_or(RpcError::Params)?,
                "repeat" if value.is_null() => {}
                "repeat" => repeat_mode = Some(repeat(value)?),
                "playername" if value.is_null() || value == "default" || value == "LineUp" => {}
                "playercoreid"
                    if value.is_null() || value == "default" || value.as_u64() == Some(1) => {}
                _ => return Err(RpcError::Params),
            }
        }
    }
    let target = if item.get("playlistid").and_then(Value::as_u64) == Some(0) {
        if item
            .keys()
            .any(|name| !matches!(name.as_str(), "playlistid" | "position"))
            || item.get("position").map(index).transpose()?.unwrap_or(0) != 0
        {
            return Err(RpcError::Params);
        }
        Some(music::staged_target(web, view)?)
    } else if let Some(target) = music::target(view, item)? {
        Some(target)
    } else {
        files::target(view, item)?
    };
    if let Some(target) = target {
        return open_playlist(
            web,
            view,
            target.playlist,
            target.key,
            !resume.unwrap_or(target.resume),
            shuffle,
            repeat_mode,
        )
        .await;
    }
    let restart = !resume.unwrap_or(false);
    if item.contains_key("file") {
        let link = item_link(item)?;
        if shuffle || repeat_mode.is_some() {
            return Err(RpcError::Params);
        }
        if !restart
            && let Some(id) = link.url.strip_prefix("https://www.youtube.com/watch?v=")
            && view::youtube_id(id)
            && let Some(position) = view
                .queue()
                .iter()
                .position(|item| youtube(item) && item["id"] == id)
        {
            return play_entry(web, view, position).await;
        }
        return ack(web, link.into_add("now")).await;
    }
    if item.get("playlistid").and_then(Value::as_u64) != Some(VIDEO)
        || item
            .keys()
            .any(|name| !matches!(name.as_str(), "playlistid" | "position"))
    {
        return Err(RpcError::Params);
    }
    let position = item.get("position").map(index).transpose()?.unwrap_or(0);
    let key = key(view.queue().get(position))?;
    open_playlist(
        web,
        view,
        view.playlist(),
        key,
        restart,
        shuffle,
        repeat_mode,
    )
    .await
}

async fn open_playlist(
    web: &WebState,
    view: View<'_>,
    playlist: &str,
    key: &str,
    restart: bool,
    shuffle: bool,
    repeat: Option<KodiRepeat>,
) -> RpcResult<Value> {
    playlist_edit(
        web,
        view,
        KodiEdit::Open {
            playlist: playlist.into(),
            key: key.into(),
            restart,
            shuffle,
            repeat,
        },
    )
    .await
}

fn seek_position(view: View<'_>, value: &Value) -> RpcResult<f64> {
    fn percentage(view: View<'_>, value: &Value) -> RpcResult<f64> {
        let percent = value
            .as_f64()
            .filter(|n| (0.0..=100.0).contains(n))
            .ok_or(RpcError::Params)?;
        if view.duration() == 0.0 {
            return Err(RpcError::Failed);
        }
        Ok(view.duration() * (percent / 100.0))
    }
    fn step(view: View<'_>, value: &Value) -> RpcResult<f64> {
        let offset = match value.as_str() {
            Some("smallforward") => 10.0,
            Some("smallbackward") => -10.0,
            Some("bigforward") => 60.0,
            Some("bigbackward") => -60.0,
            _ => return Err(RpcError::Params),
        };
        Ok(view.position() + offset)
    }
    let target = match value {
        Value::Number(_) => percentage(view, value)?,
        Value::String(_) => step(view, value)?,
        Value::Object(fields) if fields.len() == 1 && fields.contains_key("percentage") => {
            percentage(view, &value["percentage"])?
        }
        Value::Object(fields) if fields.len() == 1 && fields.contains_key("time") => {
            view::from_time(&value["time"])?
        }
        Value::Object(fields) if fields.len() == 1 && fields.contains_key("step") => {
            step(view, &value["step"])?
        }
        Value::Object(fields)
            if fields.len() == 1
                && fields.contains_key("seconds")
                && value["seconds"].as_i64().is_some() =>
        {
            // v6 defines this wrapper as relative: a bare seconds field is
            // ambiguous, while {time:{seconds:...}} is explicitly absolute.
            view.position() + value["seconds"].as_i64().ok_or(RpcError::Params)? as f64
        }
        Value::Object(_) => view::from_time(value)?,
        _ => return Err(RpcError::Params),
    };
    Ok(target.max(0.0).min(if view.duration() > 0.0 {
        view.duration()
    } else {
        f64::MAX
    }))
}

async fn seek(web: &WebState, view: View<'_>, value: &Value) -> RpcResult<Value> {
    let key = active(view)?;
    let position = seek_position(view, value)?;
    ack(web, json!({"op":"seek","position":position,"key":key})).await
}

async fn select_track(
    web: &WebState,
    view: View<'_>,
    kind: Track,
    target: &Value,
    enable: bool,
) -> RpcResult<Value> {
    let current = view.track_index(kind);
    let selected = if kind == Track::Subtitle {
        view.subtitle_selection()
    } else {
        current
    };
    let options = view.options(kind);
    let default_audio = kind == Track::Audio && view.has_default_audio();
    let op = if kind == Track::Audio {
        "audio_track"
    } else {
        "subtitle"
    };
    let option_id = |index| {
        if default_audio && index == options.len() {
            return Ok("");
        }
        options
            .get(index)
            .and_then(|track: &Value| track["id"].as_str())
            .ok_or(RpcError::Params)
    };
    let id = match (kind, target.as_str()) {
        (Track::Subtitle, Some("off")) => "",
        (Track::Subtitle, Some("on")) if current.is_some() => return Ok(json!("OK")),
        (Track::Subtitle, Some("on")) => {
            return ack(
                web,
                json!({"op":op,"key":active(view)?,"id":"","enable":true}),
            )
            .await;
        }
        (_, Some(direction @ ("next" | "previous"))) => {
            if options.is_empty() {
                // A cached play may not have extracted a catalogue yet.
                let mut command = json!({
                    "op":op, "key":active(view)?, "id":"", "cycle":true, "previous":direction == "previous"
                });
                if kind == Track::Subtitle {
                    command["enable"] = json!(enable || current.is_some());
                }
                return ack(web, command).await;
            }
            let len = options.len() + usize::from(default_audio);
            let selected = selected.or(default_audio.then_some(options.len()));
            let next = if direction == "next" {
                selected.map_or(0, |i| (i + 1) % len)
            } else {
                selected.map_or(len - 1, |i| i.checked_sub(1).unwrap_or(len - 1))
            };
            option_id(next)?
        }
        (_, _) => option_id(index(target)?)?,
    };
    let mut command = json!({"op":op,"key":active(view)?,"id":id});
    if kind == Track::Subtitle && !id.is_empty() {
        // Kodi can choose a subtitle without showing it. Stage that choice in
        // shared history; Off remains in force until a separate enable.
        command["enable"] = json!(enable || current.is_some());
    }
    ack(web, command).await
}

fn item_link(item: &Map<String, Value>) -> RpcResult<RemoteLink> {
    if item.len() != 1 {
        return Err(RpcError::Params);
    }
    let input = item
        .get("file")
        .and_then(Value::as_str)
        .ok_or(RpcError::Params)?;
    RemoteLink::parse(input).ok_or(RpcError::Params)
}

fn links(value: &Value) -> RpcResult<Vec<RemoteLink>> {
    let items = value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(value));
    if items.is_empty() || items.len() > MAX_KODI_ADD {
        return Err(RpcError::Params);
    }
    items
        .iter()
        .map(|item| item_link(item.as_object().ok_or(RpcError::Params)?))
        .collect()
}

async fn playlist_edit(web: &WebState, view: View<'_>, edit: KodiEdit) -> RpcResult<Value> {
    let request = KodiPlaylistEdit {
        active: view.playlist().into(),
        revision: view.0["revision"].as_u64().ok_or(RpcError::Failed)?,
        edit,
    };
    remote_kodi_playlist(web, request)
        .await
        .map_err(api_error)?;
    Ok(json!("OK"))
}

async fn add_items(
    web: &WebState,
    view: View<'_>,
    value: &Value,
    position: KodiPosition,
) -> RpcResult<Value> {
    let links = links(value)?;
    if matches!(position, KodiPosition::Insert { .. }) && links.iter().any(|link| link.playlist) {
        return Err(RpcError::Params);
    }
    let urls = links.into_iter().map(|link| link.url).collect();
    playlist_edit(web, view, KodiEdit::Add { urls, position }).await
}

async fn swap(web: &WebState, view: View<'_>, first: usize, second: usize) -> RpcResult<Value> {
    let queue = view.queue();
    let first_key = key(queue.get(first))?;
    let second_key = key(queue.get(second))?;
    if first == second {
        return Ok(json!("OK"));
    }
    playlist_edit(
        web,
        view,
        KodiEdit::Swap {
            first: first_key.into(),
            second: second_key.into(),
        },
    )
    .await
}

fn addon_details(fields: &[&str]) -> Value {
    let mut addon = json!({"addonid":ADDON,"type":"xbmc.python.pluginsource"});
    for &field in fields {
        addon[field] = match field {
            "name" => json!("YouTube"),
            "enabled" => json!(true),
            "summary" | "description" => json!("YouTube playback through LineUp"),
            _ => continue,
        };
    }
    addon
}

fn addons(params: &Params<'_>) -> RpcResult<Value> {
    let enabled = params
        .get("enabled")
        .is_none_or(|v| v == true || v == "all");
    let kind = params
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let offered = enabled
        && matches!(kind, "unknown" | "xbmc.python.pluginsource")
        && matches!(content, "unknown" | "video");
    let total = usize::from(offered);
    let (start, end) = view::limits(params.value("limits"), total)?;
    let addons = if end > start {
        vec![addon_details(&params.fields()?)]
    } else {
        Vec::new()
    };
    Ok(json!({"limits":{"start":start,"end":end,"total":total},"addons":addons}))
}

fn addon_link(params: &Value) -> RpcResult<RemoteLink> {
    if let Some(path) = params.as_str() {
        let link = if path.starts_with('/') || path.starts_with('?') {
            RemoteLink::parse(&format!("plugin://{ADDON}{path}"))
        } else {
            RemoteLink::parse(path)
        };
        return link.ok_or(RpcError::Params);
    }
    let mut fields = url::form_urlencoded::Serializer::new(String::new());
    if let Some(object) = params.as_object() {
        for (field, value) in object {
            fields.append_pair(field, value.as_str().ok_or(RpcError::Params)?);
        }
    } else if let Some(array) = params.as_array() {
        if let [value] = array.as_slice()
            && let Some(s) = value.as_str()
            && (s.starts_with('/') || s.contains("://"))
        {
            return addon_link(value);
        }
        for field in array {
            let input = field
                .as_str()
                .ok_or(RpcError::Params)?
                .trim_start_matches(['?', '&']);
            if !input.contains('=') {
                return Err(RpcError::Params);
            }
            for (key, val) in url::form_urlencoded::parse(input.as_bytes()) {
                fields.append_pair(&key, &val);
            }
        }
    } else {
        return Err(RpcError::Params);
    }
    RemoteLink::parse(&format!("plugin://{ADDON}/play/?{}", fields.finish()))
        .ok_or(RpcError::Params)
}

async fn remote(web: &WebState, key: &str) -> RpcResult<Value> {
    ack(web, json!({"op":"remote","key":key})).await
}

fn tv_power(view: View<'_>) -> &str {
    match view.0["tv"]["power"].as_str() {
        Some(state @ ("on" | "standby" | "sleeping" | "waking")) => state,
        _ => "unavailable",
    }
}

fn toggle_tv_power(view: View<'_>) -> RpcResult<TvPowerAction> {
    match tv_power(view) {
        "standby" | "sleeping" => Ok(TvPowerAction::Wake),
        "on" | "waking" => Ok(TvPowerAction::Standby),
        _ => Err(RpcError::Unavailable),
    }
}

async fn set_tv_power(web: &WebState, action: TvPowerAction) -> RpcResult<Value> {
    if !POWER_CONTROL {
        return Err(RpcError::Unavailable);
    }
    ack(web, json!({"op":"tv_power","action":action})).await
}

async fn input(web: &WebState, view: View<'_>, action: &str) -> RpcResult<Value> {
    let op = match action {
        key @ ("up" | "down" | "left" | "right" | "back") => return remote(web, key).await,
        "select" => return remote(web, "ok").await,
        "contextmenu" | "osd" | "menu" => return remote(web, "menu").await,
        "volumeup" => return remote(web, "volume_up").await,
        "volumedown" => return remote(web, "volume_down").await,
        "mute" => return remote(web, "mute").await,
        "play" | "playpause" => "toggle",
        "pause" | "stop" => action,
        "playerplay" => "play",
        "channelup" => return remote(web, "channel_up").await,
        "channeldown" => return remote(web, "channel_down").await,
        "nextitem" | "skipnext" => "next",
        "previousitem" | "skipprevious" => "previous",
        "stepforward" | "stepback" | "bigstepforward" | "bigstepback" | "fastforward"
        | "rewind" => {
            let step = match action {
                "stepforward" | "fastforward" => "smallforward",
                "stepback" | "rewind" => "smallbackward",
                "bigstepforward" => "bigforward",
                _ => "bigbackward",
            };
            return seek(web, view, &json!(step)).await;
        }
        _ => {
            let matches = |aliases: &[&str]| aliases.iter().any(|s| action.eq_ignore_ascii_case(s));
            let power = if matches(&["standby", "cecstandby"]) {
                TvPowerAction::Standby
            } else if matches(&["wake", "activate", "cecactivatesource"]) {
                TvPowerAction::Wake
            } else if matches(&["power", "toggle", "cectogglestate"]) {
                toggle_tv_power(view)?
            } else {
                return Err(RpcError::Params);
            };
            return set_tv_power(web, power).await;
        }
    };
    ack(web, json!({"op":op})).await
}

linux_only! {
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addon_share_forms_are_canonicalized_but_other_media_never_passes() {
        for params in [
            json!({"video_id":"abcdefghijk","action":"play"}),
            json!(["?action=play_video", "videoid=abcdefghijk"]),
            json!("/play/?video_id=abcdefghijk"),
        ] {
            let link = addon_link(&params).unwrap();
            assert_eq!(link.url, "https://www.youtube.com/watch?v=abcdefghijk");
            assert!(!link.playlist);
        }
        let list = addon_link(&json!({"playlist_id":"PLabcdefghij"})).unwrap();
        assert!(list.playlist);
        assert_eq!(
            list.into_add("queue"),
            json!({"op":"add","url":"https://www.youtube.com/playlist?list=PLabcdefghij","playlist":true,"target":"queue"})
        );
        for params in [
            json!("/play/?video_id=abcdefghijk&action=search"),
            json!("http://192.168.0.5:8080/stream"),
            json!("file:///etc/passwd"),
            json!("plugin://service.binary/play/?video_id=abcdefghijk"),
        ] {
            assert_eq!(addon_link(&params).err(), Some(RpcError::Params));
        }
    }

    #[test]
    fn seek_units_and_limits_match_the_remote_contract() {
        let snapshot = crate::snapshot::Snapshot::from_json(
            json!({"player":{"position":25.5,"duration":100}}),
        );
        let view = View(&snapshot);
        assert_eq!(seek_position(view, &json!(12.5)).unwrap(), 12.5);
        assert_eq!(
            seek_position(view, &json!({"time":{"seconds":14,"milliseconds":500}})).unwrap(),
            14.5
        );
        assert_eq!(seek_position(view, &json!({"seconds":-5})).unwrap(), 20.5);
        assert_eq!(seek_position(view, &json!({"seconds":-90})).unwrap(), 0.0);
        assert_eq!(seek_position(view, &json!({"seconds":90})).unwrap(), 100.0);
        assert_eq!(
            seek_position(view, &json!({"step":"smallforward","percentage":2})),
            Err(RpcError::Params)
        );
    }

    #[test]
    fn get_does_not_expose_writes_and_position_arrays_bind_to_schema() {
        let method = METHODS
            .iter()
            .find(|m| m.name == "Playlist.Insert")
            .unwrap();
        assert!(!available(method, Access::Read, false));
        let positional = json!([1,4,{"file":"https://youtu.be/abcdefghijk"}]);
        let params = Params::new(method, &positional).unwrap();
        assert_eq!(params.index("position").unwrap(), 4);
        assert_eq!(params.value("item")["file"], "https://youtu.be/abcdefghijk");
        assert!(Params::new(method, &json!({"playlistid":1,"position":4})).is_err());
    }
}
}

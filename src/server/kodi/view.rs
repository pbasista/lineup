use serde_json::{Map, Value, json};

use super::{
    RpcError, RpcResult,
    backend::{
        Snapshot, linux_only, live_playback, number, preferred_subtitle, queue, same_tracks, text,
        youtube,
    },
};

pub(super) const VIDEO: u64 = 1;
const PAGE: usize = 512;
const NOTIFICATION_EDITS: usize = 12;
const GROUPS: [&str; 14] = [
    "Player",
    "Playlist",
    "Application",
    "GUI",
    "System",
    "AudioLibrary",
    "VideoLibrary",
    "Input",
    "PVR",
    "Other",
    "Info",
    "Sources",
    "Files",
    "Settings",
];

pub(super) struct Subscriptions([bool; 3]);

impl Default for Subscriptions {
    fn default() -> Self {
        Self([true; 3])
    }
}

impl Subscriptions {
    pub(super) fn set(&mut self, value: &Value) -> RpcResult<()> {
        let fields = value.as_object().ok_or(RpcError::Params)?;
        let mut flags = self.0;
        for (name, value) in fields {
            let index = GROUPS
                .iter()
                .position(|&group| group == name)
                .ok_or(RpcError::Params)?;
            if !value.is_null() {
                let enabled = value.as_bool().ok_or(RpcError::Params)?;
                if index < flags.len() {
                    flags[index] = enabled;
                }
            }
        }
        self.0 = flags;
        Ok(())
    }

    pub(super) fn value(&self) -> Value {
        let options: Map<String, Value> = GROUPS
            .into_iter()
            .enumerate()
            .map(|(index, group)| {
                (
                    group.into(),
                    json!(self.0.get(index).copied().unwrap_or(false)),
                )
            })
            .collect();
        json!({"notifications":options})
    }
}

#[derive(Clone, Copy)]
pub(super) struct View<'a>(pub(super) &'a Snapshot);

impl<'a> View<'a> {
    pub(super) fn queue(self) -> &'a [Value] {
        list(queue(self.0))
    }

    pub(super) fn playlist(self) -> &'a str {
        self.0.active_playlist()
    }

    pub(super) fn key(self) -> Option<&'a str> {
        self.0["current"].as_str()
    }

    pub(super) fn active_key(self) -> Option<&'a str> {
        self.key().filter(|_| self.0["playback_active"] == true)
    }

    fn index(self) -> Option<usize> {
        let key = self.key()?;
        self.queue().iter().position(|item| item["key"] == key)
    }

    pub(super) fn item(self) -> RpcResult<&'a Value> {
        self.index()
            .map(|index| &self.queue()[index])
            .ok_or(RpcError::Failed)
    }

    pub(super) fn position(self) -> f64 {
        number(&self.0["player"], "position").max(0.0)
    }

    pub(super) fn duration(self) -> f64 {
        number(&self.0["player"], "duration").max(0.0)
    }

    pub(super) fn seeking(self) -> bool {
        self.0["player"]["seeking"] == true
    }

    pub(super) fn speed(self) -> i32 {
        if self.active_key().is_some() && self.0["player"]["status"] != "paused" {
            1
        } else {
            0
        }
    }

    pub(super) fn repeat(self) -> &'a str {
        match self.0["playback"][self.playlist()]["repeat"].as_str() {
            Some(setting @ ("off" | "one" | "all")) => setting,
            _ => "off",
        }
    }

    pub(super) fn volume(self) -> u64 {
        self.0["settings"]["volume"].as_u64().unwrap_or(55).min(100)
    }

    pub(super) fn muted(self) -> bool {
        self.volume() == 0
    }

    pub(super) fn progress(self) -> Value {
        json!({"time":time(self.position()), "totaltime":time(self.duration()), "percentage":self.percentage()})
    }

    fn percentage(self) -> f64 {
        if self.duration() > 0.0 {
            (100.0 * self.position() / self.duration()).clamp(0.0, 100.0)
        } else {
            0.0
        }
    }

    pub(super) fn player_properties(self, names: &[&str]) -> RpcResult<Value> {
        project(names, |name| {
            Some(match name {
                "type" => json!("video"),
                "speed" => json!(self.speed()),
                "time" => time(self.position()),
                "totaltime" => time(self.duration()),
                "percentage" => json!(self.percentage()),
                "playlistid" => json!(VIDEO),
                "position" => json!(self.index().map_or(-1, |index| index as i32)),
                "repeat" => json!(self.repeat()),
                // LineUp shuffles the queue once, not as a persistent virtual order.
                "partymode" | "shuffled" | "canchangespeed" | "canmove" | "canzoom"
                | "canrotate" => json!(false),
                "live" => json!(self.item().is_ok_and(live_playback)),
                "canseek" => json!(self.duration() > 0.0 && !self.item().is_ok_and(live_playback)),
                "canshuffle" => json!(self.queue().len() >= 2),
                "canrepeat" => json!(true),
                "currentaudiostream" => self.current_track(Track::Audio),
                "audiostreams" => self.tracks(Track::Audio),
                "currentsubtitle" => self.current_track(Track::Subtitle),
                "subtitles" => self.tracks(Track::Subtitle),
                "subtitleenabled" => json!(!self.track_id(Track::Subtitle).is_empty()),
                "currentvideostream" => self.video_stream(),
                "videostreams" => {
                    if self.0["tracks"]["video"] == true {
                        json!([self.video_stream()])
                    } else {
                        json!([])
                    }
                }
                _ => return None,
            })
        })
    }

    pub(super) fn options(self, kind: Track) -> &'a [Value] {
        list(&self.0["tracks"][kind.list()])
    }

    fn track_id(self, kind: Track) -> &'a str {
        text(&self.0["tracks"], kind.id())
    }

    pub(super) fn track_index(self, kind: Track) -> Option<usize> {
        let id = self.track_id(kind);
        self.options(kind)
            .iter()
            .position(|track| track["id"] == id)
    }

    pub(super) fn subtitle_selection(self) -> Option<usize> {
        let tracks = self.options(Track::Subtitle);
        self.track_index(Track::Subtitle)
            .or_else(|| {
                let staged = self.0["tracks"]["subtitle_selected"].as_str()?;
                tracks.iter().position(|track| track["id"] == staged)
            })
            .or_else(|| {
                let (_, preferred) =
                    preferred_subtitle(&self.0["settings"]["subtitle_preferences"], tracks.iter())?;
                tracks
                    .iter()
                    .position(|track| std::ptr::eq(track, preferred))
            })
    }

    fn track(self, kind: Track, index: usize, track: &Value, current: bool) -> Value {
        // Linux IDs are audio_<language>_<role> or sub_<kind>_<language>.
        // Android can also report native track IDs without that structure.
        let language = match text(track, "language") {
            "" => text(track, "id")
                .split('_')
                .nth(if kind == Track::Audio { 1 } else { 2 })
                .unwrap_or(""),
            language => language,
        };
        let mut info =
            json!({"index":index,"name":label(text(track, "label")),"language":language});
        if kind == Track::Audio {
            info["codec"] = json!(if current {
                text(&self.0["player"], "audio_codec")
            } else {
                ""
            });
            info["channels"] = json!(if current {
                self.0["player"]["audio_channels"]
                    .as_u64()
                    .unwrap_or_default()
            } else {
                0
            });
            info["bitrate"] = json!(0);
        }
        info
    }

    fn tracks(self, kind: Track) -> Value {
        let selected = self.track_index(kind);
        let options = self.options(kind);
        let default = kind == Track::Audio && self.has_default_audio();
        let mut tracks = Vec::with_capacity(options.len() + usize::from(default));
        for (index, track) in options.iter().enumerate() {
            tracks.push(self.track(kind, index, track, selected == Some(index)));
        }
        if default {
            tracks.push(self.default_audio());
        }
        Value::Array(tracks)
    }

    pub(super) fn has_default_audio(self) -> bool {
        self.0["player"]["audio_codec"].is_string() || !self.options(Track::Audio).is_empty()
    }

    fn default_audio(self) -> Value {
        let player = &self.0["player"];
        let current = self.track_id(Track::Audio).is_empty();
        json!({"index":self.options(Track::Audio).len(), "name":"Default", "language":"",
            "codec":if current { text(player, "audio_codec") } else { "" },
            "channels":if current { player["audio_channels"].as_u64().unwrap_or_default() } else { 0 }, "bitrate":0})
    }

    fn current_track(self, kind: Track) -> Value {
        let index = if kind == Track::Subtitle {
            self.subtitle_selection()
        } else {
            self.track_index(kind)
        };
        if let Some(index) = index {
            return self.track(kind, index, &self.options(kind)[index], true);
        }
        if kind == Track::Audio && self.has_default_audio() {
            return self.default_audio();
        }
        Value::Null
    }

    fn video_stream(self) -> Value {
        if self.0["tracks"]["video"] != true {
            return Value::Null;
        }
        let player = &self.0["player"];
        json!({"index":0,"name":"","language":"","codec":text(player, "codec"),
            "width":player["width"].as_u64().unwrap_or_default(),"height":player["height"].as_u64().unwrap_or_default()})
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Track {
    Audio,
    Subtitle,
}

impl Track {
    fn list(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Subtitle => "subtitles",
        }
    }
    fn id(self) -> &'static str {
        match self {
            Self::Audio => "audio_id",
            Self::Subtitle => "subtitle_id",
        }
    }
}

pub(super) fn project(
    names: &[&str],
    mut get: impl FnMut(&str) -> Option<Value>,
) -> RpcResult<Value> {
    let mut fields = Map::new();
    for &name in names {
        let value = get(name).ok_or(RpcError::Params)?;
        fields.insert(name.into(), value);
    }
    Ok(Value::Object(fields))
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn time(seconds: f64) -> Value {
    let ms = (seconds * 1000.0).round() as i64;
    json!({"hours":ms / 3_600_000,"minutes":ms / 60_000 % 60,"seconds":ms / 1000 % 60,"milliseconds":ms % 1000})
}

pub(super) fn from_time(value: &Value) -> RpcResult<f64> {
    let object = value.as_object().ok_or(RpcError::Params)?;
    let mut total = 0;
    for (field, value) in object {
        let (max, units) = match field.as_str() {
            "hours" => (23, 3_600_000),
            "minutes" => (59, 60_000),
            "seconds" => (59, 1000),
            "milliseconds" => (999, 1),
            _ => return Err(RpcError::Params),
        };
        total += value
            .as_u64()
            .filter(|n| *n <= max)
            .ok_or(RpcError::Params)?
            * units;
    }
    Ok(total as f64 / 1000.0)
}

pub(super) fn youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

fn public_item(item: &Value) -> Option<&str> {
    let id = text(item, "id");
    (youtube(item)
        && youtube_id(id)
        && !matches!(text(item, "status"), "private" | "deleted" | "unavailable"))
    .then_some(id)
}

fn label(input: &str) -> String {
    input
        .chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect()
}

fn item_label(item: &Value) -> String {
    public_item(item).map_or_else(
        || "Private video".into(),
        |id| {
            let title = text(item, "title");
            label(if title.is_empty() { id } else { title })
        },
    )
}

pub(super) fn item(item: &Value, properties: &[&str]) -> Value {
    let mut result = json!({"label":item_label(item),"type":"unknown"});
    let Some(id) = public_item(item) else {
        return result;
    };
    for &field in properties {
        let value = match field {
            "title" => result["label"].clone(),
            "file" => json!(format!("https://www.youtube.com/watch?v={id}")),
            "thumbnail" => json!(format!("image://lineup-youtube-{id}/")),
            "art" => json!({"thumb":format!("image://lineup-youtube-{id}/")}),
            "duration" | "runtime" => json!(number(item, "duration") as u64),
            "artist" | "studio" => {
                let channel = text(item, "channel");
                if channel.is_empty() {
                    json!([])
                } else {
                    json!([label(channel)])
                }
            }
            "displayartist" => json!(label(text(item, "channel"))),
            // Video-library fields (cast, plot, library IDs, etc.) do not exist.
            _ => continue,
        };
        result[field] = value;
    }
    result
}

pub(super) fn limits(params: &Value, total: usize) -> RpcResult<(usize, usize)> {
    if params.is_null() {
        return Ok((0, total.min(PAGE)));
    }
    let fields = params.as_object().ok_or(RpcError::Params)?;
    let mut start = 0;
    let mut end = total;
    for (field, value) in fields {
        let n = value.as_u64().ok_or(RpcError::Params)?;
        match field.as_str() {
            "start" => start = n.min(total as u64) as usize,
            // Kodi clients often explicitly pass end:0 for an unbounded page.
            "end" if n > 0 => end = n.min(total as u64) as usize,
            "end" => {}
            _ => return Err(RpcError::Params),
        }
    }
    Ok((start, end.clamp(start, total).min(start + PAGE)))
}

pub(super) fn playlist_items(
    view: View<'_>,
    names: &[&str],
    bounds: &Value,
    sort: &Value,
) -> RpcResult<Value> {
    let queue = view.queue();
    let (start, end) = limits(bounds, queue.len())?;
    let mut method = "none";
    let mut descending = false;
    if !sort.is_null() {
        for (field, value) in sort.as_object().ok_or(RpcError::Params)? {
            match field.as_str() {
                "method" => {
                    method = value
                        .as_str()
                        .filter(|s| matches!(*s, "none" | "playlist" | "label" | "title" | "time"))
                        .ok_or(RpcError::Params)?
                }
                "order" => {
                    descending = match value.as_str() {
                        Some("descending") => true,
                        Some("ascending") => false,
                        _ => return Err(RpcError::Params),
                    }
                }
                "ignorearticle" if value == false => {}
                _ => return Err(RpcError::Params),
            }
        }
    }
    let items = if method == "none" || method == "playlist" {
        if descending {
            queue[queue.len() - end..queue.len() - start]
                .iter()
                .rev()
                .map(|entry| item(entry, names))
                .collect::<Vec<_>>()
        } else {
            queue[start..end]
                .iter()
                .map(|entry| item(entry, names))
                .collect()
        }
    } else {
        let mut entries: Vec<_> = queue.iter().collect();
        if method == "time" {
            entries.sort_by(|a, b| {
                let duration =
                    |entry| public_item(entry).map_or(0.0, |_| number(entry, "duration"));
                duration(a).total_cmp(&duration(b))
            });
        } else {
            entries.sort_by_cached_key(|entry| item_label(entry).to_lowercase());
        }
        if descending {
            entries.reverse();
        }
        entries[start..end]
            .iter()
            .map(|entry| item(entry, names))
            .collect()
    };
    Ok(Value::Object(
        [
            (
                "limits".into(),
                json!({"start":start,"end":end,"total":queue.len()}),
            ),
            ("items".into(), Value::Array(items)),
        ]
        .into_iter()
        .collect(),
    ))
}

fn announce(method: &str, data: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":{"sender":"LineUp","data":data}})
}

fn notice_item(view: View<'_>) -> Value {
    view.item().map_or_else(
        |_| json!({"type":"unknown"}),
        |entry| json!({"type":"unknown","title":item_label(entry)}),
    )
}

pub(super) fn notifications(
    old: &Snapshot,
    new: &Snapshot,
    elapsed: f64,
    subscriptions: &Subscriptions,
    awaiting_av: &mut bool,
) -> Vec<Value> {
    let old = View(old);
    let new = View(new);
    // OnPlay can precede a usable picture. Remember a new load across
    // buffering, but don't announce another start after every seek or stall.
    if new.active_key() != old.active_key() || new.0["player"]["status"] == "loading" {
        *awaiting_av = new.active_key().is_some();
    }
    let started = *awaiting_av && new.0["player"]["status"] == "playing";
    if started {
        *awaiting_av = false;
    }
    let mut events = Vec::new();
    if subscriptions.0[0] {
        let player = || json!({"playerid":VIDEO,"speed":new.speed()});
        match (old.active_key(), new.active_key()) {
            (Some(_), None) => events.push(announce(
                "Player.OnStop",
                json!({"item":notice_item(old),
                "end":old.duration() > 0.0 && old.duration() - old.position() <= 1.0}),
            )),
            (old_key, Some(new_key)) => {
                let changed = old_key != Some(new_key);
                if changed || old.speed() != new.speed() {
                    let method = if new.speed() == 0 {
                        "Player.OnPause"
                    } else {
                        "Player.OnPlay"
                    };
                    events.push(announce(
                        method,
                        json!({"item":notice_item(new),"player":player()}),
                    ));
                }
                if started {
                    events.push(announce(
                        "Player.OnAVStart",
                        json!({"item":notice_item(new),"player":player()}),
                    ));
                } else if !changed
                    && !*awaiting_av
                    && (old.0["device"]["display"] != new.0["device"]["display"]
                        || old.0["settings"]["mode"] != new.0["settings"]["mode"]
                        || old.track_id(Track::Audio) != new.track_id(Track::Audio)
                        || old.track_id(Track::Subtitle) != new.track_id(Track::Subtitle))
                {
                    events.push(announce(
                        "Player.OnAVChange",
                        json!({"item":notice_item(new),"player":player()}),
                    ));
                }
                if !changed {
                    let delta = new.position() - old.position();
                    if (new.seeking() && (!old.seeking() || delta.abs() >= 2.0))
                        || delta < -2.0
                        || delta > elapsed + 2.0
                    {
                        events.push(announce("Player.OnSeek", json!({"item":notice_item(new),"player":{
                            "playerid":VIDEO,"speed":new.speed(),"time":time(new.position()),"seekoffset":time(delta)}})));
                    }
                    let mut props = Map::new();
                    if old.repeat() != new.repeat() {
                        props.insert("repeat".into(), json!(new.repeat()));
                    }
                    let fields = [
                        "currentaudiostream",
                        "audiostreams",
                        "currentsubtitle",
                        "subtitles",
                        "subtitleenabled",
                    ];
                    if !same_tracks(old.0, new.0) {
                        for field in fields {
                            let props_before = old
                                .player_properties(&[field])
                                .expect("known player property");
                            let mut props_after = new
                                .player_properties(&[field])
                                .expect("known player property");
                            if props_before != props_after {
                                props.insert(field.into(), props_after[field].take());
                            }
                        }
                    }
                    if !props.is_empty() {
                        events.push(announce(
                            "Player.OnPropertyChanged",
                            json!({"player":player(),"property":props}),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    if subscriptions.0[2] && old.volume() != new.volume() {
        events.push(announce(
            "Application.OnVolumeChanged",
            json!({"volume":new.volume(),"muted":new.muted()}),
        ));
    }
    if subscriptions.0[1]
        && !std::ptr::eq(queue(old.0), queue(new.0))
        && (old.0["revision"] != new.0["revision"] || old.playlist() != new.playlist())
    {
        playlist_notifications(old.queue(), new.queue(), &mut events);
    }
    events
}

fn playlist_notifications(old: &[Value], new: &[Value], out: &mut Vec<Value>) {
    if new.is_empty() {
        if !old.is_empty() {
            out.push(announce("Playlist.OnClear", json!({"playlistid":VIDEO})));
        }
        return;
    }
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(a, b)| a["key"] == b["key"])
        .count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a["key"] == b["key"])
        .count();
    // Snapshot updates can coalesce. Announce a bounded number of changed slots;
    // the full, authoritative order is always available through GetItems.
    for index in (prefix..old.len() - suffix).rev().take(NOTIFICATION_EDITS) {
        out.push(announce(
            "Playlist.OnRemove",
            json!({"playlistid":VIDEO,"position":index}),
        ));
    }
    for (index, entry) in new
        .iter()
        .enumerate()
        .take(new.len() - suffix)
        .skip(prefix)
        .take(NOTIFICATION_EDITS)
    {
        out.push(announce(
            "Playlist.OnAdd",
            json!({"playlistid":VIDEO,"position":index,"item":{
            "type":"unknown","title":item_label(entry)}}),
        ));
    }
}

linux_only! {
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_window_is_not_a_seekable_recording() {
        let state = Snapshot::from_json(json!({
            "current":"clip", "playback_active":true,
            "queue":[{"key":"clip", "youtube_live":true}],
            "player":{"status":"playing", "duration":30}
        }));
        let props = View(&state).player_properties(&["live", "canseek"]).unwrap();
        assert_eq!(props, json!({"live":true,"canseek":false}));
    }

    #[test]
    fn translated_captions_keep_their_language_and_index_in_large_catalogs() {
        let mut subtitles: Vec<_> = (0..155)
            .map(|n| json!({"id":format!("sub_translated_{n}")}))
            .collect();
        subtitles.push(json!({"id":"sub_translated_zu","label":"Zulu"}));
        let state = json!({"tracks":{
            "subtitles":subtitles, "subtitle_id":"sub_translated_zu",
            "audio":[{"id":"audio_pt-br_dub","label":"Portuguese"}]
        }});
        let props = View(&Snapshot::from_json(state))
            .player_properties(&["subtitles", "currentsubtitle", "audiostreams"])
            .unwrap();
        assert_eq!(props["subtitles"][155]["language"], "zu");
        assert_eq!(props["currentsubtitle"]["index"], 155);
        assert_eq!(props["audiostreams"][0]["language"], "pt-br");
    }

    #[test]
    fn disabled_subtitles_project_the_shared_language_without_showing_it() {
        let state = json!({
            "current":"new-clip",
            "settings":{"subtitle_preferences":["sub_manual_fr-ca", "sub_manual_en"], "subtitles_enabled":false},
            "tracks":{"subtitles":[
                {"id":"sub_manual_en","label":"English"},
                {"id":"sub_auto_fr","label":"French (automatic)"}
            ], "subtitle_id":""}
        });
        let props = View(&Snapshot::from_json(state))
            .player_properties(&["currentsubtitle", "subtitleenabled"])
            .unwrap();
        assert_eq!(props["currentsubtitle"]["index"], 1);
        assert_eq!(props["currentsubtitle"]["language"], "fr");
        assert_eq!(props["subtitleenabled"], false);
    }

    #[test]
    fn queue_paging_projects_public_urls_without_private_source_metadata() {
        let snapshot = Snapshot::from_json(json!({"queue":[
            {"id":"abcdefghijk","title":"A public clip","key":"internal","file":"/home/app/signed","thumbnail":"http://192.168.1.1/private"},
            {"provider":"immich","id":"ImM1chAsseT","title":"Private holiday","album":"hidden-album","thumbnail":"/api/photos/image/private"}
        ]}));
        let view = View(&snapshot);
        let page = playlist_items(
            view,
            &["file", "title", "thumbnail"],
            &json!({"start":1,"end":0}),
            &Value::Null,
        )
        .unwrap();
        assert_eq!(
            page,
            json!({"items":[{"label":"Private video","type":"unknown"}],"limits":{"start":1,"end":2,"total":2}})
        );
        let page = playlist_items(
            view,
            &["file", "title", "thumbnail"],
            &json!({"end":1}),
            &Value::Null,
        )
        .unwrap();
        assert_eq!(
            page["items"][0],
            json!({
                "label":"A public clip","title":"A public clip","type":"unknown",
                "file":"https://www.youtube.com/watch?v=abcdefghijk","thumbnail":"image://lineup-youtube-abcdefghijk/"
            })
        );
    }

    #[test]
    fn artwork_clients_get_one_av_start_after_buffering_then_track_changes() {
        let subscriptions = Subscriptions::default();
        let mut pending = false;
        let mut old = Snapshot::default();
        let mut transition = |status: &str, audio: &str| {
            let new = Snapshot::from_json(json!({"current":"clip","playback_active":true,
                "player":{"status":status},"tracks":{"audio_id":audio}}));
            let events = notifications(&old, &new, 0.25, &subscriptions, &mut pending);
            old = new;
            events
        };
        assert_eq!(transition("loading", "")[0]["method"], "Player.OnPlay");
        assert!(transition("buffering", "").is_empty());
        let events = transition("playing", "");
        assert_eq!(events[0]["method"], "Player.OnAVStart");
        assert_eq!(events[0]["params"]["data"]["player"]["speed"], 1);
        assert!(transition("buffering", "").is_empty());
        assert!(transition("playing", "").is_empty());
        assert_eq!(
            transition("playing", "audio_en")[0]["method"],
            "Player.OnAVChange"
        );
    }

    #[test]
    fn playback_notifications_distinguish_clock_ticks_from_user_seek_and_pause() {
        let snapshot = |status, position| {
            Snapshot::from_json(json!({"current":"clip","playback_active":true,
                "player":{"status":status,"position":position,"duration":120}}))
        };
        let subscriptions = Subscriptions::default();
        let old = snapshot("playing", 20.25);
        assert!(
            notifications(
                &snapshot("playing", 20.0),
                &old,
                0.25,
                &subscriptions,
                &mut false
            )
            .is_empty()
        );

        let new = snapshot("paused", 10.0);
        let events = notifications(&old, &new, 0.25, &subscriptions, &mut false);
        assert_eq!(events[0]["method"], "Player.OnPause");
        assert_eq!(events[1]["method"], "Player.OnSeek");
        assert_eq!(
            events[1]["params"]["data"]["player"]["seekoffset"],
            time(-10.25)
        );

        let mut subscriptions = subscriptions;
        subscriptions.set(&json!({"Player":false})).unwrap();
        assert!(notifications(&old, &new, 0.25, &subscriptions, &mut false).is_empty());
    }
}
}

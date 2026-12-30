use serde_json::{Value, json};

use super::{Params, RpcError, RpcResult, View, view};
use super::super::backend::{
    catalog::{self, Playlist},
    linux_only, number, text, valid_key,
};

const ROOT: &str = "lineup://playlists";
const SOURCE: &str = "LineUp Playlists";
const RESUME: &str = "Play / Resume playlist";

fn public_clip(item: &Value) -> bool {
    catalog::public_clip(item) && view::youtube_id(text(item, "id"))
}

impl<'a> Playlist<'a> {
    pub(super) fn clips(&self) -> impl Iterator<Item = &'a Value> + use<'a> {
        self.items.iter().filter(|item| public_clip(item))
    }

    pub(super) fn select(self, view: View<'a>, clip_key: Option<&str>) -> RpcResult<Target<'a>> {
        let clip = if let Some(key) = clip_key {
            self.clips()
                .find(|item| item["key"] == key)
                .ok_or(RpcError::Params)?
        } else {
            self.resume(view.0, public_clip).ok_or(RpcError::Failed)?
        };
        Ok(Target {
            playlist: self.key,
            key: text(clip, "key"),
            resume: clip_key.is_none(),
        })
    }
}

#[derive(Clone, Copy)]
enum Leaf<'a> {
    Resume,
    Clip(&'a str),
}

enum Locator<'a> {
    Root,
    Playlist(&'a str, Option<Leaf<'a>>),
}

impl<'a> Locator<'a> {
    fn parse(path: &'a str) -> RpcResult<Self> {
        let path = path.strip_prefix(ROOT).ok_or(RpcError::Params)?;
        if matches!(path, "" | "/") {
            return Ok(Self::Root);
        }
        let path = path.strip_prefix('/').ok_or(RpcError::Params)?;
        let (token, leaf) = path.split_once('/').unwrap_or((path, ""));
        let playlist = token
            .strip_prefix("saved-")
            .filter(|key| valid_key(key))
            .ok_or(RpcError::Params)?;
        let leaf = match leaf {
            "" => None,
            "resume" => Some(Leaf::Resume),
            _ => Some(Leaf::Clip(
                leaf.strip_prefix("clip-")
                    .filter(|key| valid_key(key))
                    .ok_or(RpcError::Params)?,
            )),
        };
        Ok(Self::Playlist(playlist, leaf))
    }
}

fn playlist_path(key: &str, prefix: &str, leaf: &str) -> String {
    format!("{ROOT}/saved-{key}/{prefix}{leaf}")
}

fn video(media: &str) -> RpcResult<bool> {
    match media {
        "video" | "files" => Ok(true),
        "music" | "pictures" | "programs" | "games" => Ok(false),
        _ => Err(RpcError::Params),
    }
}

pub(super) fn sources(params: &Params<'_>) -> RpcResult<Value> {
    let offered = video(params.value("media").as_str().ok_or(RpcError::Params)?)?;
    Sort::parse(params.value("sort"))?;
    let total = usize::from(offered);
    let (start, end) = view::limits(params.value("limits"), total)?;
    let sources = if start < end {
        json!([{"label":SOURCE,"file":format!("{ROOT}/")}])
    } else {
        json!([])
    };
    Ok(json!({"limits":{"start":start,"end":end,"total":total},"sources":sources}))
}

pub(super) fn directory(view: View<'_>, params: &Params<'_>) -> RpcResult<Value> {
    let path = params.value("directory").as_str().ok_or(RpcError::Params)?;
    let offered = video(params.value("media").as_str().unwrap_or("files"))?;
    let mut fields = params.fields()?;
    // The normal item view's `file` is a share link. Files must always return
    // our virtual locator instead, whether or not a client requests `file`.
    fields.retain(|&field| field != "file");
    let sort = Sort::parse(params.value("sort"))?;
    let (mut rows, resume) = match Locator::parse(path)? {
        Locator::Root => (
            catalog::playlists(view.0)
                .filter(|_| offered)
                .map(|playlist| Row::Folder(playlist.key, playlist.name))
                .collect::<Vec<_>>(),
            None,
        ),
        Locator::Playlist(key, None) => {
            let playlist = catalog::playlists(view.0)
                .find(|playlist| playlist.key == key)
                .ok_or(RpcError::Params)?;
            let rows = playlist
                .clips()
                .filter(|_| offered)
                .map(|item| Row::Clip(playlist.key, item))
                .collect::<Vec<_>>();
            let resume = (!rows.is_empty()).then_some(Row::Resume(playlist.key));
            (rows, resume)
        }
        Locator::Playlist(_, Some(_)) => return Err(RpcError::Params),
    };
    let total = rows.len() + usize::from(resume.is_some());
    let (start, end) = view::limits(params.value("limits"), total)?;
    let files = if start < end {
        sort.apply(
            &mut rows,
            |row| row.label(),
            |row| row.file_key(),
            |row| row.duration(),
        );
        resume
            .into_iter()
            .chain(rows)
            .skip(start)
            .take(end - start)
            .map(|row| row.render(&fields))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    Ok(json!({"limits":{"start":start,"end":end,"total":total},"files":files}))
}

pub(super) struct Target<'a> {
    pub(super) playlist: &'a str,
    pub(super) key: &'a str,
    pub(super) resume: bool,
}

pub(super) fn target<'a>(
    view: View<'a>,
    item: &serde_json::Map<String, Value>,
) -> RpcResult<Option<Target<'a>>> {
    let path = if let Some(path) = item.get("path") {
        if !item.iter().all(|(name, value)| {
            name == "path"
                || (matches!(name.as_str(), "random" | "recursive") && value.is_boolean())
        }) {
            return Err(RpcError::Params);
        }
        path
    } else if let Some(directory) = item.get("directory") {
        for (name, value) in item {
            match name.as_str() {
                "directory" => {}
                "recursive" if value.is_boolean() => {}
                "media" if video(value.as_str().ok_or(RpcError::Params)?)? => {}
                _ => return Err(RpcError::Params),
            }
        }
        directory
    } else if let Some(file) = item.get("file") {
        if !file.as_str().is_some_and(|path| path.starts_with(ROOT)) {
            return Ok(None);
        }
        if item.len() != 1 {
            return Err(RpcError::Params);
        }
        file
    } else {
        return Ok(None);
    };
    let Locator::Playlist(key, leaf) = Locator::parse(path.as_str().ok_or(RpcError::Params)?)?
    else {
        return Err(RpcError::Params);
    };
    if leaf.is_some() && !item.contains_key("file") {
        return Err(RpcError::Params);
    }
    let playlist = catalog::playlists(view.0)
        .find(|playlist| playlist.key == key)
        .ok_or(RpcError::Params)?;
    let clip = match leaf {
        Some(Leaf::Clip(key)) => Some(key),
        None | Some(Leaf::Resume) => None,
    };
    playlist.select(view, clip).map(Some)
}

#[derive(Clone, Copy)]
enum Row<'a> {
    Folder(&'a str, &'a str),
    Resume(&'a str),
    Clip(&'a str, &'a Value),
}

impl<'a> Row<'a> {
    fn label(self) -> &'a str {
        match self {
            Self::Folder(_, "") => "Playlist",
            Self::Folder(_, label) => label,
            Self::Resume(_) => RESUME,
            Self::Clip(_, item) => match text(item, "title") {
                "" => text(item, "id"),
                title => title,
            },
        }
    }

    fn file_key(self) -> &'a str {
        match self {
            Self::Folder(key, _) | Self::Resume(key) => key,
            Self::Clip(_, item) => text(item, "key"),
        }
    }

    fn duration(self) -> f64 {
        match self {
            Self::Clip(_, item) => number(item, "duration"),
            _ => 0.0,
        }
    }

    fn render(self, fields: &[&str]) -> Value {
        let (mut result, path, kind) = match self {
            Self::Folder(key, _) | Self::Resume(key) => {
                let label = clean_label(self.label());
                let mut result = json!({"label":label,"type":"unknown"});
                if fields.contains(&"title") {
                    result["title"] = Value::String(label);
                }
                if matches!(self, Self::Resume(_)) {
                    (result, playlist_path(key, "", "resume"), "file")
                } else {
                    (result, playlist_path(key, "", ""), "directory")
                }
            }
            Self::Clip(playlist, item) => {
                let mut result = view::item(item, fields);
                if fields.contains(&"resume") {
                    result["resume"] =
                        json!({"position":number(item,"resume"),"total":self.duration()});
                }
                if fields.contains(&"playcount") {
                    result["playcount"] = json!(item["plays"].as_u64().unwrap_or_default());
                }
                (
                    result,
                    playlist_path(playlist, "clip-", text(item, "key")),
                    "file",
                )
            }
        };
        result["file"] = Value::String(path);
        result["filetype"] = json!(kind);
        result
    }
}

#[derive(Default)]
enum Order {
    #[default]
    Playlist,
    Label,
    File,
    Time,
}

#[derive(Default)]
pub(super) struct Sort {
    order: Order,
    descending: bool,
    ignore_article: bool,
}

impl Sort {
    pub(super) fn parse(value: &Value) -> RpcResult<Self> {
        let mut sort = Self::default();
        if let Some(options) = value.as_object() {
            for (field, value) in options {
                match field.as_str() {
                    "method" => {
                        sort.order = match value.as_str() {
                            // Siblings share the same parent path, so path sorting
                            // keeps their playlist order (used by Kore).
                            Some("none" | "playlist" | "path" | "track") => Order::Playlist,
                            Some("label" | "title" | "sorttitle") => Order::Label,
                            Some("file") => Order::File,
                            Some("time") => Order::Time,
                            _ => return Err(RpcError::Params),
                        }
                    }
                    "order" => {
                        sort.descending = match value.as_str() {
                            Some("ascending") => false,
                            Some("descending") => true,
                            _ => return Err(RpcError::Params),
                        }
                    }
                    "ignorearticle" => {
                        sort.ignore_article = value.as_bool().ok_or(RpcError::Params)?
                    }
                    "useartistsortname" if value.is_boolean() => {}
                    _ => return Err(RpcError::Params),
                }
            }
        }
        Ok(sort)
    }

    pub(super) fn apply<T>(
        self,
        rows: &mut [T],
        label: impl Fn(&T) -> &str,
        file: impl Fn(&T) -> &str,
        duration: impl Fn(&T) -> f64,
    ) {
        match self.order {
            Order::Playlist => {}
            Order::Label => rows.sort_by_cached_key(|row| {
                let mut label = label(row).to_lowercase();
                if self.ignore_article
                    && let Some(prefix) = ["the ", "an ", "a "]
                        .into_iter()
                        .find(|prefix| label.starts_with(prefix))
                {
                    label.drain(..prefix.len());
                }
                label
            }),
            Order::File => rows.sort_by(|a, b| file(a).cmp(file(b))),
            Order::Time => rows.sort_by(|a, b| duration(a).total_cmp(&duration(b))),
        }
        if self.descending {
            rows.reverse();
        }
    }
}

pub(super) fn clean_label(label: &str) -> String {
    label
        .chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect()
}

pub(super) fn return_schema(method: &str) -> Value {
    let mut entry = json!({
        "type":"object",
        "properties":{"label":{"type":"string"},"file":{"type":"string"}},
        "required":["label","file"]
    });
    let field = if method == "Files.GetSources" {
        "sources"
    } else {
        entry["properties"]["filetype"] = json!({"type":"string","enum":["directory","file"]});
        entry["properties"]["type"] = json!({"type":"string","enum":["unknown"]});
        entry["required"] = json!(["label", "file", "filetype", "type"]);
        "files"
    };
    json!({
        "type":"object",
        "properties":{
            "limits":{
                "type":"object",
                "properties":{"start":{"type":"integer"},"end":{"type":"integer"},"total":{"type":"integer"}},
                "required":["start","end","total"]
            },
            (field):{"type":"array","items":entry}
        },
        "required":["limits",field]
    })
}

linux_only! {
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        controller::{KodiEdit, KodiRepeat, Request},
        server::{Activity, AllowedHosts, KodiListeners, router},
        snapshot::Snapshot,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::{
        net::TcpListener,
        sync::{mpsc, watch},
    };

    #[tokio::test]
    async fn kodi_browses_and_opens_stable_playlist_targets() {
        let saved = json!([
            {"key":"first","id":"abcdefghijk","title":"The First"},
            {"key":"private","id":"privatepath","provider":"immich","title":"Secret photo","path":"/private/photo"},
            {"key":"second","id":"abcdefghijk","title":"Last","resume":37.0,"duration":512},
            {"key":"deleted","id":"abcdefghijk","status":"deleted","title":"Deleted clip"}
        ]);
        let queue = json!([{"key":"queued","id":"bcdefghijkl","title":"Queued clip"}]);
        let mut state = json!({
            "queue":queue, "current":"queued", "active_playlist":"initial", "revision":7,
            "playlists":[
                {"key":"initial","name":"Restored","items":queue},
                {"key":"saved","name":"Travel","items":saved},
                {"key":"empty","name":"Empty","items":[]}
            ],
            "playback":{"saved":{"current":"second"}}
        });
        let (snapshots, rx) = watch::channel(Arc::new(Snapshot::from_json(state.clone())));
        let (tx, mut commands) = mpsc::channel(1);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hosts = AllowedHosts::new(listener.local_addr().unwrap(), None).unwrap();
        let url = format!("{}/jsonrpc", hosts.base_url());
        let (app, _) = router(
            hosts,
            tx,
            rx,
            mpsc::channel(1).0,
            Activity::default(),
            Arc::default(),
            crate::immich::Photos::default(),
            KodiListeners::default(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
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
        let call =
            |method, params: Value| json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let get = |request: Value| client.get(&url).query(&[("request", request.to_string())]);
        let post = |request: Value| client.post(&url).json(&request);
        let directory = |params| call("Files.GetDirectory", params);
        let open = |item, options| call("Player.Open", json!({"item":item,"options":options}));

        let discovery = response(get(json!([
            call(
                "JSONRPC.Introspect",
                json!({"filter":{"type":"namespace","id":"Files"},"getmetadata":true})
            ),
            call("Files.GetSources", json!(["video"])),
            call("Files.GetSources", json!({"media":"music"}))
        ])))
        .await;
        let methods = &discovery[0]["result"]["methods"];
        assert_eq!(methods["Files.GetSources"]["permission"], "ReadData");
        assert_eq!(
            methods["Files.GetDirectory"]["returns"]["properties"]["files"]["items"]["required"],
            json!(["label", "file", "filetype", "type"])
        );
        let source = &discovery[1]["result"]["sources"][0]["file"];
        assert_eq!(discovery[2]["result"]["sources"], json!([]));
        let root = response(get(directory(json!({"directory":source,"media":"video"})))).await;
        let folders = root["result"]["files"].as_array().unwrap();
        assert_eq!(
            folders
                .iter()
                .map(|row| row["label"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["Restored", "Travel", "Empty"]
        );
        assert!(folders.iter().all(|row| row["filetype"] == "directory"));
        let queue_path = &folders[0]["file"];
        assert_eq!(*queue_path, format!("{ROOT}/saved-initial/"));
        let saved_path = &folders[1]["file"];
        let empty_path = &folders[2]["file"];

        // Kore passes a path sort with ignorearticle, follows directories and
        // sends the exact file value back via Player.Open.
        let listing = response(get(directory(json!([
            saved_path, "video", ["file","title","resume","thumbnail"],
            {"method":"path","order":"ascending","ignorearticle":true}
        ]))))
        .await;
        let files = listing["result"]["files"].as_array().unwrap();
        assert_eq!(
            files
                .iter()
                .map(|row| row["label"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [RESUME, "The First", "Last"]
        );
        assert!(files.iter().all(|row| row["filetype"] == "file"));
        assert_eq!(files[1]["thumbnail"], "image://lineup-youtube-abcdefghijk/");
        assert!(
            files
                .iter()
                .all(|row| !row["file"].as_str().unwrap().contains("abcdefghijk"))
        );
        assert!(!listing.to_string().contains("/private/photo"));
        assert_eq!(files[2]["resume"]["position"], 37.0);
        let resume = &files[0]["file"];
        let first = &files[1]["file"];
        let page = response(get(directory(json!({
            "directory":saved_path,
            "sort":{"method":"label","order":"descending","ignorearticle":true},
            "limits":{"start":1,"end":2}
        }))))
        .await;
        assert_eq!(
            page["result"]["limits"],
            json!({"start":1,"end":2,"total":3})
        );
        assert_eq!(page["result"]["files"][0]["label"], "Last");

        // HA uses Albums -> Songs, then stages the chosen media in Kodi's
        // music playlist before opening it.
        let art = json!(["thumbnail", "art"]);
        let albums = response(get(call(
            "AudioLibrary.GetAlbums",
            json!({"properties":art}),
        )))
        .await;
        assert_eq!(albums["result"]["albums"][0]["label"], "Restored");
        assert_eq!(albums["result"]["albums"][1]["label"], "Travel");
        let album = &albums["result"]["albums"][1]["albumid"];
        let browse_songs = || {
            call(
                "AudioLibrary.GetSongs",
                json!({
                    "filter":{"albumid":album},
                    "properties":["albumid","artist","duration","album","thumbnail","track","art","file"]
                }),
            )
        };
        let music = response(get(json!([
            call(
                "AudioLibrary.GetAlbumDetails",
                json!({"albumid":album,"properties":art})
            ),
            browse_songs()
        ])))
        .await;
        assert_eq!(music[0]["result"]["albumdetails"]["label"], "Travel");
        assert!(music[0]["result"]["albumdetails"]["art"].is_object());
        let songs = music[1]["result"]["songs"].as_array().unwrap();
        assert_eq!(songs.len(), 2);
        assert_eq!(songs[0]["label"], "The First");
        assert!(songs[0].get("file").is_none());
        let first_song = &songs[0]["songid"];
        assert_ne!(*first_song, songs[1]["songid"]);
        let song_details = || {
            call(
                "AudioLibrary.GetSongDetails",
                json!({"songid":first_song,"properties":art}),
            )
        };
        let details = response(get(song_details())).await;
        assert_eq!(details["result"]["songdetails"]["label"], "The First");
        let add_song = || {
            call(
                "Playlist.Add",
                json!({"playlistid":0,"item":{"songid":first_song}}),
            )
        };
        let staged = response(post(json!([
            call("Playlist.Clear", json!({"playlistid":0})),
            add_song(),
            add_song()
        ])))
        .await;
        assert_eq!(staged[0]["result"], "OK");
        assert_eq!(staged[1]["result"], "OK");
        assert_eq!(staged[2]["error"]["code"], -32100);
        assert!(commands.try_recv().is_err());

        // A saved playlist can become active and change order after browsing.
        // The previously returned handles still identify the same clips.
        state["active_playlist"] = json!("saved");
        state["current"] = json!("second");
        state["queue"] = json!([saved[2], saved[0], saved[1]]);
        state["playlists"][1]["items"] = state["queue"].clone();
        state["playlists"][0]["name"] = json!("Former active");
        state["playlists"][1]["name"] = json!("Renamed");
        snapshots.send_replace(Arc::new(Snapshot::from_json(state.clone())));
        let views = response(get(json!([
            directory(json!({"directory":saved_path})),
            directory(json!({"directory":queue_path})),
            directory(json!({"directory":empty_path})),
            call("Playlist.GetItems", json!({"playlistid":1})),
            browse_songs()
        ])))
        .await;
        assert_eq!(views[0]["result"]["files"][2]["file"], *first);
        assert_eq!(views[1]["result"]["files"][1]["label"], "Queued clip");
        assert_eq!(views[2]["result"]["files"], json!([]));
        assert_eq!(views[3]["result"]["items"][0]["label"], "Last");
        assert_eq!(views[4]["result"]["songs"][1]["songid"], *first_song);
        assert_eq!(views[4]["result"]["songs"][1]["album"], "Renamed");

        let plays = [
            (json!({"playlistid":0}), json!({}), "saved", "first", true),
            (
                json!({"songid":first_song}),
                json!({}),
                "saved",
                "first",
                true,
            ),
            (
                json!({"albumid":album}),
                json!({}),
                "saved",
                "second",
                false,
            ),
            (
                json!({"path":saved_path,"recursive":false}),
                json!({}),
                "saved",
                "second",
                false,
            ),
            (json!({"file":resume}), json!({}), "saved", "second", false),
            (json!({"file":first}), json!({}), "saved", "first", true),
            (
                json!({"file":first}),
                json!({"resume":true,"shuffled":true,"repeat":"all"}),
                "saved",
                "first",
                false,
            ),
            (
                json!({"directory":queue_path,"media":"video"}),
                json!({}),
                "initial",
                "queued",
                false,
            ),
        ];
        for (item, options, playlist, key, restart) in plays {
            let combined = options["shuffled"] == true;
            let (result, ()) = tokio::join!(response(post(open(item, options))), async {
                let (request, reply) =
                    tokio::time::timeout(Duration::from_secs(2), commands.recv())
                        .await
                        .unwrap()
                        .unwrap();
                let Request::KodiPlaylist(request) = request else {
                    panic!("expected one Kodi playlist transaction");
                };
                assert_eq!(request.active, "saved");
                assert_eq!(request.revision, 7);
                assert_eq!(
                    request.edit,
                    KodiEdit::Open {
                        playlist: playlist.into(),
                        key: key.into(),
                        restart,
                        shuffle: combined,
                        repeat: combined.then_some(KodiRepeat::All),
                    }
                );
                reply.send(Ok(json!({}))).unwrap();
            });
            assert_eq!(result["result"], "OK");
        }
        state["queue"] = json!([saved[2], saved[1]]);
        state["playlists"][1]["items"] = state["queue"].clone();
        snapshots.send_replace(Arc::new(Snapshot::from_json(state)));
        let rejected = response(post(json!([
            song_details(),
            open(
                json!({"songid":first_song}),
                json!({"shuffled":true,"repeat":"all"})
            ),
            open(
                json!({"playlistid":1,"position":0}),
                json!({"shuffled":true,"repeat":"cycle"})
            ),
            open(json!({"playlistid":0}), json!({})),
            directory(json!({"directory":"file:///var/lib/lineup"})),
            directory(json!({"directory":format!("{ROOT}/queue/")})),
            directory(json!({"directory":format!("{ROOT}/saved-initial/../saved-saved/")})),
            directory(json!({"directory":first})),
            directory(json!({"directory":saved_path,"sort":{"ignorearticle":"true"}})),
            open(json!({"path":source}), json!({})),
            open(json!({"directory":"smb://user:pass@host/share"}), json!({})),
            open(
                json!({"file":format!("{ROOT}/saved-initial/clip-first")}),
                json!({})
            ),
            open(
                json!({"file":format!("{ROOT}/saved-saved/clip-private")}),
                json!({})
            ),
            open(
                json!({"file":format!("{ROOT}/saved-saved/clip-%2e%2e")}),
                json!({})
            ),
            open(json!({"file":first,"path":saved_path}), json!({}))
        ])))
        .await;
        assert!(
            rejected
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["error"]["code"] == -32602)
        );
        assert!(matches!(
            commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[test]
    fn playlist_entry_point_uses_saved_public_position_or_first_available() {
        let mut state = json!({
            "active_playlist":"other",
            "queue":[],
            "playlists":[
                {"key":"other","name":"Other","items":[]},
                {"key":"saved","name":"Saved","items":[
                    {"key":"private","id":"abcdefghijk","local":true},
                    {"key":"removed","id":"bcdefghijkl","status":"unavailable"},
                    {"key":"first","id":"bcdefghijkl"},
                    {"key":"saved","id":"abcdefghijk"}
                ]}
            ],
            "playback":{"saved":{"current":"saved"}}
        });
        let item = json!({"file":playlist_path("saved", "", "resume")});
        let item = item.as_object().unwrap();
        let assert_entry_point = |state, key| {
            let state = Snapshot::from_json(state);
            assert_eq!(target(View(&state), item).unwrap().unwrap().key, key);
        };
        assert_entry_point(state.clone(), "saved");
        state["playback"]["saved"]["current"] = json!("private");
        assert_entry_point(state.clone(), "first");
        state["playback"]["saved"]["current"] = json!("removed");
        assert_entry_point(state, "first");
    }
}
}

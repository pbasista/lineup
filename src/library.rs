mod model;

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path, time::Duration};

use crate::{
    immich::{Photos, api::valid_id},
    settings::Platform,
};

pub use model::{Clips, LIMIT, Library, Playback, Playlist, entry, key, number, text};
use model::{DEFAULT_PLAYLIST, portability};
pub(crate) use model::{
    MAX_PLAYLISTS, PublicItem, available, history, live, live_playback, operations, order, resume,
    set_resume,
};

pub(crate) fn defaults() -> Value {
    Platform::Linux.defaults()
}

impl Default for Library {
    fn default() -> Self {
        Self::new(defaults())
    }
}

#[derive(Deserialize)]
struct StoredLibrary {
    #[serde(flatten)]
    library: Library,
    standalone: Option<Clips>,
}

pub struct Store(Connection);
impl Store {
    pub fn open(path: &Path) -> Result<(Self, Library, f64)> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY CHECK(id=1), body TEXT NOT NULL, position REAL NOT NULL DEFAULT 0)")?;
        let saved = db
            .query_row("SELECT body,position FROM state WHERE id=1", [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })
            .optional()?;
        let store = Self(db);
        let Some((body, pos)) = saved else {
            let lib = Library::default();
            store.save(&lib, 0.)?;
            return Ok((store, lib, 0.));
        };
        let StoredLibrary {
            library: mut lib,
            standalone,
        } = serde_json::from_str(&body).context("Read saved library")?;
        ensure!(lib.settings.is_object(), "Invalid saved playback settings");
        let playlists_migrated = lib.migrate_playlists(standalone)?;
        lib.restore_playback(pos);
        let settings_migrated = Platform::Linux.normalize(&mut lib.settings);
        if playlists_migrated || settings_migrated {
            store.save(&lib, pos)?;
        }
        Ok((store, lib, pos))
    }
    pub fn save(&self, lib: &Library, position: f64) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO state(id,body,position) VALUES(1,?,?)",
            rusqlite::params![serde_json::to_string(lib)?, position],
        )?;
        Ok(())
    }
    pub fn checkpoint(&self, position: f64) -> Result<()> {
        self.0.execute(
            "UPDATE state SET position=?1 WHERE id=1 AND position<>?1",
            [position],
        )?;
        Ok(())
    }
}
pub(crate) fn immich(item: &Value) -> bool {
    item["provider"] == "immich"
}

pub(crate) fn youtube(item: &Value) -> bool {
    item["local"] != true && (item["provider"].is_null() || item["provider"] == "youtube")
}

pub(crate) fn media_permitted(item: &Value, photos: &Photos) -> bool {
    !immich(item) || photos.permits(text(item, "scope"), text(item, "album"))
}

pub(crate) fn immich_item(asset: &Value, scope: &str) -> Value {
    let (album, id) = (text(asset, "album"), text(asset, "id"));
    let title = asset["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("Immich video");
    json!({"provider":"immich","key":key(),"album":album,"id":id,"scope":scope,
        "title":title,"channel":"Immich","duration":number(asset,"duration"),"start":0,
        "status":"queued","thumbnail":format!("/api/photos/image/{album}/{id}")})
}

fn immich_reference(item: &Value) -> Option<(&str, &str)> {
    let (album, id) = (text(item, "album"), text(item, "id"));
    (immich(item) && valid_id(album) && valid_id(id)).then_some((album, id))
}

// Run album lookups in the HTTP request, not the playback event loop. Only the
// server can attach this result; uploaded Immich entries supply only the IDs.
pub(crate) async fn prepare_playlist_import(command: &mut Value, photos: &Photos) -> Result<()> {
    if command["op"] != "import" {
        return Ok(());
    }
    let data = portability::import_text(
        command["text"]
            .as_str()
            .context("Supply a JSON or M3U playlist document")?,
    );
    if !data.starts_with('{') {
        return Ok(());
    }
    let doc = portability::import_document(data)?;
    let epoch = photos.epoch();
    let scope = photos.scope();
    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    for playlist in doc["playlists"].as_array().context("Missing playlists")? {
        for item in playlist["items"].as_array().context("Missing items")? {
            if let Some((album, id)) = immich_reference(item)
                && photos.permits(&scope, album)
                && seen.insert((album, id))
            {
                ensure!(refs.len() < LIMIT, "Import too large");
                refs.push(json!({"album":album,"id":id}));
            }
        }
    }
    if !refs.is_empty() {
        let assets = tokio::time::timeout(Duration::from_secs(8), photos.resolve_available(&refs))
            .await
            .context("Timed out checking Immich playlist videos")??;
        ensure!(
            photos.epoch() == epoch,
            "Immich settings changed. Try importing again."
        );
        command["immich_import"] = json!({"epoch":epoch,"scope":scope,"assets":assets});
    }
    Ok(())
}
impl Library {
    fn migrate_playlists(&mut self, standalone: Option<Clips>) -> Result<bool> {
        let legacy_queue_active = self.active_playlist.is_empty();
        let settings = self.settings.as_object_mut().unwrap();
        let repeat = settings.remove("repeat");
        let shuffle = settings.remove("shuffle");
        let playback = self.playback.remove("");
        let migrated = legacy_queue_active
            || standalone.is_some()
            || playback.is_some()
            || repeat.is_some()
            || shuffle.is_some();
        let playback = playback.or_else(|| {
            if !legacy_queue_active {
                return None;
            }
            let repeat = match repeat.as_ref().and_then(Value::as_str) {
                Some("all") => "all",
                Some("one") => "one",
                _ => "off",
            };
            let reshuffle = shuffle.is_some_and(|value| value == true);
            (repeat != "off" || reshuffle).then(|| Playback {
                repeat: repeat.into(),
                reshuffle,
                ..Playback::default()
            })
        });
        let items = standalone.unwrap_or_default();
        let has_playback = playback.as_ref().is_some_and(|state| {
            state.current.is_some()
                || state.repeat != "off"
                || state.repeat_limit != 0
                || state.repeats != 0
                || state.reshuffle
        });
        if legacy_queue_active || !items.is_empty() || has_playback {
            let name = self.unique_name(DEFAULT_PLAYLIST, None)?;
            let key = key();
            if legacy_queue_active {
                self.active_playlist.clone_from(&key);
            }
            if let Some(playback) = playback {
                self.playback.insert(key.clone(), playback);
            }
            self.playlists.insert(0, Playlist { key, name, items });
        }
        ensure!(
            self.playlists.iter().any(|p| p.key == self.active_playlist),
            "Active playlist not found"
        );
        Ok(migrated)
    }

    fn restore_playback(&mut self, position: f64) {
        // Older versions only saved the active clip's position, in the SQL row.
        // That column also carries the most recent checkpoint of a current clip.
        if let Some(index) = self.index() {
            set_resume(&mut self.queue[index], position);
            let current = self.current.clone();
            self.active_playback_mut().current = current;
        }
    }

    pub(crate) fn prune_photos(&mut self, photos: &Photos) -> bool {
        fn prune(items: &mut Clips, playback: Option<&mut Playback>, photos: &Photos) {
            let mut lost_cursor = false;
            items.retain(|item| {
                let allowed = media_permitted(item, photos);
                if !allowed {
                    lost_cursor |= playback.as_ref().and_then(|p| p.current.as_deref())
                        == item["key"].as_str();
                }
                allowed
            });
            if lost_cursor && let Some(playback) = playback {
                playback.current = None;
                playback.repeats = 0;
            }
        }

        let size = self.size();
        prune(
            &mut self.queue,
            self.playback.get_mut(&self.active_playlist),
            photos,
        );
        for list in &mut self.playlists {
            if list.key != self.active_playlist {
                prune(&mut list.items, self.playback.get_mut(&list.key), photos);
            }
        }
        self.size() != size
    }
    pub(crate) fn reset_position(&mut self, selector: &str, key: &str) -> Result<bool> {
        self.reset_clip_position(selector, key, "Clip is currently selected")
    }

    pub fn edit(&mut self, c: &Value) -> Result<Value> {
        let k = text(c, "key");
        match text(c, "op") {
            "playlist_create" => {
                let id = self.add_list(text(c, "name"), vec![])?;
                return Ok(json!({"key":id}));
            }
            "playlist_rename" => self.rename_list(k, text(c, "name"))?,
            _ => bail!("Unknown command"),
        };
        Ok(json!({}))
    }
    pub fn configure(&mut self, patch: &Value) -> Result<()> {
        let fields = Platform::Linux.validate_patch(patch)?;
        let settings = self.settings.as_object_mut().unwrap();
        for (key, value) in fields {
            if settings.get(key) != Some(value) {
                settings.insert(key.clone(), value.clone());
            }
        }
        Ok(())
    }
    pub fn export(&self, k: &str, m3u: bool) -> Result<String> {
        portability::export(
            self,
            k,
            m3u,
            youtube,
            crate::source::video_id,
            immich_reference,
        )
    }

    pub fn import(&mut self, data: &str, confirm: bool, trusted_photos: &Value) -> Result<Value> {
        portability::import(
            self,
            data,
            confirm,
            trusted_photos,
            portability::ImportReaders {
                youtube: |item, start| {
                    let id = text(item, "id");
                    if !crate::source::video_id(id)
                        || !(item["provider"].is_null() || item["provider"] == "youtube")
                    {
                        return None;
                    }
                    let mut clip = entry(id, start);
                    let title = text(item, "title");
                    if !title.is_empty() {
                        clip["title"] = json!(title.chars().take(400).collect::<String>());
                    }
                    Some(clip)
                },
                link: |line| {
                    let parsed = crate::source::parse(line, false)?;
                    Ok((parsed["list"] != true)
                        .then(|| entry(text(&parsed, "id"), number(&parsed, "start"))))
                },
                immich_reference,
                immich: |asset, trusted, start| {
                    let mut item = immich_item(asset, text(trusted, "scope"));
                    item["start"] = json!(start);
                    item
                },
                preserve_still_seconds: |_, seconds| seconds != crate::live::DEFAULT_STILL_SECONDS,
                limit_to_capacity: false,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn broadcasts_ignore_saved_offsets_without_losing_youtube_identity() {
        let mut clip = json!({"id":"abcdefghijk","start":12,"resume":34,"youtube_live":true});
        assert!(youtube(&clip));
        assert!(!live(&clip));
        assert_eq!(resume(&clip), 0.);
        assert!(set_resume(&mut clip, 90.));
        assert!(clip.get("resume").is_none());
        clip["youtube_live"] = false.into();
        assert_eq!(resume(&clip), 12.);
        assert!(set_resume(&mut clip, 42.));
        assert_eq!(resume(&clip), 42.);
    }

    #[test]
    fn live_credentials_are_redacted_from_public_views_and_playback_never_resumes() {
        let url = "rtsp://user:private@camera.test:554/main?token=secret";
        let item = crate::live::item(crate::live::parse(url).unwrap().unwrap(), "").unwrap();
        assert_eq!(item["title"], "camera.test:554");
        assert!(!youtube(&item));
        let mut library = Library::default();
        library.add_list("Cameras", vec![item.clone()]).unwrap();
        library.queue.push(item);
        assert!(!set_resume(&mut library.queue[0], 91.));
        assert!(library.queue[0].get("resume").is_none());
        for public in [
            library.queue.public().to_string(),
            library
                .saved_items(&library.playlists[1])
                .public()
                .to_string(),
        ] {
            assert!(
                !public.contains("private")
                    && !public.contains("secret")
                    && !public.contains("stream_url")
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let (store, _, _) = Store::open(&path).unwrap();
        store.save(&library, 0.).unwrap();
        let saved: String = store
            .0
            .query_row("SELECT body FROM state", [], |row| row.get(0))
            .unwrap();
        let body: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(body["queue"][0]["stream_url"], url);
        assert_eq!(body["playlists"][1]["items"][0]["stream_url"], url);
        assert!(body.get("standalone").is_none());
        let (_, restored, _) = Store::open(&path).unwrap();
        assert_eq!(restored.queue[0]["stream_url"], url);
        assert_eq!(restored.playlists[1].items[0]["stream_url"], url);
    }

    #[test]
    fn public_lists_follow_swaps_and_only_changed_lists_drop_their_projection() {
        let mut library = Library::default();
        let initial = library.active_playlist.clone();
        library.queue.push(json!({"key":"queue","id":"shared"}));
        let saved = library
            .add_list(
                "Saved",
                vec![
                    json!({"key":"video","id":"shared","title":"Original"}),
                    json!({"key":"live","provider":"live","stream_url":"rtsp://user:secret@camera.test/main"}),
                ],
            )
            .unwrap();
        library
            .add_list("Other", vec![json!({"key":"other"})])
            .unwrap();
        let queue = library.queue.public();
        let old_saved = library.saved_items(&library.playlists[1]).public();
        let other = library.saved_items(&library.playlists[2]).public();
        assert!(Arc::ptr_eq(&queue, &library.queue.public()));

        library.switch_playlist(&saved).unwrap();
        assert!(Arc::ptr_eq(&queue, &library.playlists[0].items.public()));
        assert!(Arc::ptr_eq(&old_saved, &library.queue.public()));
        assert!(Arc::ptr_eq(
            &old_saved,
            &library.saved_items(&library.playlists[1]).public()
        ));

        for video in library.matching_items_mut(|item| item["key"] == "video") {
            video["title"] = json!("Edited");
        }
        let retitled = library.queue.public();
        assert_eq!(old_saved[0]["title"], "Original");
        assert_eq!(retitled[0]["title"], "Edited");

        let stream = &mut library.items(&saved).unwrap()[1];
        let new_url = "rtsp://user:new-secret@camera.test/main";
        stream["stream_url"] = json!(new_url);
        stream["still_seconds"] = json!(60);

        let edited = library.queue.public();
        assert!(retitled[1].get("still_seconds").is_none());
        assert_eq!(edited[1]["still_seconds"], 60);
        assert!(edited[1].get("stream_url").is_none());
        assert_eq!(library.queue[1]["stream_url"], new_url);

        library.prune_photos(&Photos::default());
        library.switch_playlist(&initial).unwrap();
        assert!(Arc::ptr_eq(&queue, &library.queue.public()));
        assert!(Arc::ptr_eq(
            &edited,
            &library.saved_items(&library.playlists[1]).public()
        ));
        assert!(Arc::ptr_eq(
            &other,
            &library.saved_items(&library.playlists[2]).public()
        ));

        library.items(&saved).unwrap().retain(|item| !live(item));
        assert_eq!(edited[1]["provider"], "live");
        let retained = library.saved_items(&library.playlists[1]).public();
        assert_eq!(
            retained.as_array().unwrap().as_slice(),
            &edited.as_array().unwrap()[..1]
        );
    }

    #[test]
    fn exchange_live_entries_in_both_formats() {
        let urls = [
            (
                "rtsp://viewer:p%40ss@camera.test:554/main%20feed?token=abc%26def",
                "Front gate, 日本",
            ),
            (
                "https://user:pass@feed.test:8443/hls/live.m3u8?channel=2&token=a%2Bb",
                "Side door",
            ),
            ("http://feed.test:8080/mjpeg?camera=3", "Garage"),
            ("htsp://tuner.test:9982/channel/42", "News"),
        ];
        let intervals = [5, 300, 15, 60];
        let mut items: Vec<_> = urls
            .iter()
            .zip(intervals)
            .map(|((url, title), seconds)| {
                let mut item =
                    crate::live::item(crate::live::parse(url).unwrap().unwrap(), title).unwrap();
                if seconds != 15 {
                    item["still_seconds"] = json!(seconds);
                }
                item["status"] = json!("playing");
                item["resume"] = json!(17.);
                item
            })
            .collect();
        items.insert(1, entry("abcd1234ABC", 42.));
        let mut original = Library::default();
        let k = original.add_list("Cameras", items).unwrap();
        original.switch_playlist(&k).unwrap();
        for m3u in [false, true] {
            let data = original.export(&k, m3u).unwrap();
            let name = if m3u { "Imported" } else { "Cameras" };
            let mut copy = Library::default();
            let expected = json!({"names":[name],"valid":5,"invalid":0});
            assert_eq!(copy.import(&data, false, &Value::Null).unwrap(), expected);
            assert_eq!(copy.playlists.len(), 1);
            assert_eq!(copy.import(&data, true, &Value::Null).unwrap(), expected);
            let restored = &copy.playlists[1].items;
            assert_eq!(restored[1]["id"], "abcd1234ABC");
            assert_eq!(restored[1]["start"], 42.);
            let cameras = [0, 2, 3, 4].into_iter().zip(intervals);
            for ((url, title), (index, seconds)) in urls.into_iter().zip(cameras) {
                let item = &restored[index];
                assert_eq!(item["stream_url"], url);
                assert_eq!(item["title"], title);
                assert_eq!(
                    crate::live::still_seconds(item),
                    if m3u { 15 } else { seconds }
                );
                assert_ne!(item["id"], original.queue[index]["id"]);
                assert_ne!(item["key"], original.queue[index]["key"]);
                assert_eq!(item["provider"], "live");
                assert_eq!(item["status"], "queued");
                assert_eq!(item["start"], 0);
                assert!(item.get("resume").is_none());
            }
        }
    }

    #[test]
    fn live_json_import_validates_input_and_ignores_forged_item_state() {
        let doc = json!({"version":1,"playlists":[{"name":"Cameras","items":[
            {"provider":"live","stream_url":"http://127.0.0.1/feed","title":"Loopback"},
            {"provider":"live","stream_url":"file:///etc/hosts","title":"Local file"},
            {"provider":"live","stream_url":"rtsp://camera.test/feed#fragment","title":"Fragment"},
            {"provider":"live","stream_url":"rtsp://camera.test/feed","title":"Bad\nname"},
            {"provider":"live","stream_url":"htsp://camera.test/channel/0","title":"Bad channel"},
            {"provider":"live","stream_url":"rtsp://camera.test/feed","title":"",
             "key":"forged","id":"forged","channel":"forged","duration":99,"start":42,"resume":43,
             "thumbnail":"forged","status":"playing","local":true}
        ]}]})
        .to_string();
        let mut library = Library::default();
        assert_eq!(
            library.import(&doc, true, &Value::Null).unwrap(),
            json!({"names":["Cameras"],"valid":1,"invalid":5})
        );
        let item = &library.playlists[1].items[0];
        assert_eq!(item["title"], "camera.test");
        assert_eq!(item["channel"], "RTSP");
        assert_eq!(item["status"], "queued");
        assert_eq!(crate::live::still_seconds(item), 15);
        assert_eq!(item["duration"], 0);
        assert_eq!(item["start"], 0);
        assert_ne!(item["key"], "forged");
        assert_ne!(item["id"], "forged");
        for field in ["local", "resume", "thumbnail"] {
            assert!(item.get(field).is_none());
        }
    }

    #[test]
    fn m3u_import_ignores_directives_and_consumes_each_title_once() {
        let data = "\u{feff}#EXTM3U\r\n\
            #EXTINF:-1,Discarded name\r\n\
            rtsp://localhost/feed\r\n\
            rtsp://camera.test/main\r\n\
            #EXTINF:-1,Camera, west\r\n\
            #EXTVLCOPT:http-referrer=https://ignored.test/\r\n\
            https://feed.test/stream?token=abc\r\n\
            #EXTINF:-1,Bad\tname\r\n\
            https://feed.test/other\r\n\
            https://www.youtube.com/watch?v=abcd1234ABC&t=42\r\n";
        let mut library = Library::default();
        assert_eq!(
            library.import(data, true, &Value::Null).unwrap(),
            json!({"names":["Imported"],"valid":3,"invalid":2})
        );
        let items = &library.playlists[1].items;
        assert_eq!(items[0]["title"], "camera.test");
        assert_eq!(items[1]["title"], "Camera, west");
        assert_eq!(items[1]["stream_url"], "https://feed.test/stream?token=abc");
        assert_eq!(items[2]["start"], 42.);
    }

    #[test]
    fn m3u_export_does_not_emit_injected_directives() {
        let url = "rtsp://camera.test/feed";
        let mut item = crate::live::item(crate::live::parse(url).unwrap().unwrap(), "").unwrap();
        item["title"] = json!("Camera\r\n#EXTVLCOPT:injected\u{2028}still one line");
        item["still_seconds"] = json!(60);
        let mut library = Library::default();
        let k = library.add_list("Cameras", vec![item]).unwrap();
        assert_eq!(
            library.export(&k, true).unwrap(),
            "#EXTM3U\n#EXTINF:-1,Camera  #EXTVLCOPT:injected still one line\nrtsp://camera.test/feed\n"
        );
        library.items(&k).unwrap()[0]["stream_url"] =
            json!("rtsp://camera.test/feed\n#EXTVLCOPT:injected");
        assert_eq!(
            library.export(&k, true).unwrap_err().to_string(),
            "Invalid saved stream address"
        );
    }

    #[test]
    fn exchange() {
        let mut l = Library::default();
        let a = entry("abcd1234ABC", 42.);
        let key = l.add_list("日本", vec![a.clone(), a]).unwrap();
        let s = l.export(&key, false).unwrap();
        l.import(&s, false, &Value::Null).unwrap();
        assert_eq!(l.playlists.len(), 2);
        l.import(&s, true, &Value::Null).unwrap();
        let p = &l.playlists[2];
        assert_eq!(p.name, "日本 (2)");
        assert_eq!(p.items[1]["start"], 42.);
        assert_ne!(p.items[0]["key"], p.items[1]["key"]);
        let m = l.export(&p.key, true).unwrap();
        let mut b = Library::default();
        b.import(&m, true, &Value::Null).unwrap();
        assert_eq!(b.playlists[1].items[0]["start"].as_f64(), Some(42.));
    }
    #[test]
    fn duplicate_long_unicode_name_is_still_portable() {
        let mut library = Library::default();
        for _ in 0..2 {
            library
                .add_list(&"日".repeat(120), vec![entry("abcd1234ABC", 1.25)])
                .unwrap();
        }
        let mut copy = Library::default();
        copy.import(&library.export("", false).unwrap(), true, &Value::Null)
            .unwrap();
        assert_ne!(copy.playlists[2].name, copy.playlists[3].name);
        let m3u = copy.export("", true).unwrap();
        let mut imported = Library::default();
        imported.import(&m3u, true, &Value::Null).unwrap();
        assert_eq!(imported.playlists[1].items[1]["start"], 1.25);
    }
    #[test]
    fn private_playlist_entries_exchange_only_references_and_require_matching_authorization() {
        let album = "f8ba57e0-1c9a-410e-8a8b-7990af171afb";
        let other_album = "d1f44670-a3db-4923-a2d2-e42ef44b0ed7";
        let id = "bf0aad72-7ecb-4996-a4de-225820a00848";
        let asset =
            json!({"type":"video","id":id,"album":album,"title":"Family video","duration":93});
        let mut item = immich_item(&asset, "previous_scope");
        item["start"] = json!(12.5);
        let mut original = Library::default();
        let list = original
            .add_list("Mixed", vec![item, entry("0123456789A", 0.)])
            .unwrap();
        let exported = original.export(&list, false).unwrap();
        let mut doc: Value = serde_json::from_str(&exported).unwrap();
        let private = &mut doc["playlists"][0]["items"][0];
        assert_eq!(
            *private,
            json!({"provider":"immich","album":album,"id":id,"start":12.5})
        );
        private["title"] = json!("Forged title");
        private["thumbnail"] = json!("https://invalid.example/private");
        private["scope"] = json!("forged_scope");
        let unauthorized = json!({"provider":"immich","id":id,"album":other_album});
        doc["playlists"][0]["items"]
            .as_array_mut()
            .unwrap()
            .push(unauthorized);
        let doc = doc.to_string();
        let mut copy = Library::default();
        let result = copy.import(&doc, false, &Value::Null).unwrap();
        assert_eq!(result, json!({"names":["Mixed"],"valid":1,"invalid":2}));
        assert_eq!(copy.playlists.len(), 1);
        let trusted = json!({"scope":"current_scope","assets":[asset]});
        let result = copy.import(&doc, true, &trusted).unwrap();
        assert_eq!(result, json!({"names":["Mixed"],"valid":2,"invalid":1}));
        let restored = &copy.playlists[1].items[0];
        assert_eq!(restored["scope"], "current_scope");
        assert_eq!(restored["title"], "Family video");
        assert_eq!(
            restored["thumbnail"],
            format!("/api/photos/image/{album}/{id}")
        );
        assert_eq!(restored["start"], 12.5);
        assert_eq!(
            original.export("", true).unwrap(),
            "#EXTM3U\nhttps://www.youtube.com/watch?v=0123456789A&t=0\n"
        );
    }

    #[test]
    fn invalid_patch_atomic() {
        let mut l = Library::default();
        assert!(
            l.configure(&json!({"cache_percent":12,"volume":130}))
                .is_err()
        );
        assert_eq!(l.settings["cache_percent"], 20);
    }
    #[test]
    fn language_preferences_migrate_and_survive_turning_subtitles_off() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut old, _) = Store::open(&db).unwrap();
        old.settings = json!({"mode":"video","tv_theme":"light"});
        store.save(&old, 42.).unwrap();
        drop(store);

        let (store, mut lib, position) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["audio_preferences"], json!([]));
        assert_eq!(lib.settings["subtitle_preferences"], json!([]));
        assert_eq!(lib.settings["subtitles_enabled"], false);
        let audio = json!([
            "audio_en-us_dub_drc",
            "audio_fr_auto",
            "original",
            "audio_und_main"
        ]);
        let subtitles = json!(["sub_manual_fr", "sub_auto_en-us", "sub_translated_de"]);
        lib.configure(&json!({
            "audio_preferences":audio, "subtitle_preferences":subtitles, "subtitles_enabled":true
        }))
        .unwrap();
        lib.configure(&json!({"subtitles_enabled":false})).unwrap();
        store.save(&lib, position).unwrap();
        drop(store);

        let (_, lib, position) = Store::open(&db).unwrap();
        assert_eq!(position, 42.);
        assert_eq!(lib.settings["mode"], "video");
        assert_eq!(lib.settings["audio_preferences"], audio);
        assert_eq!(lib.settings["subtitle_preferences"], subtitles);
        assert_eq!(lib.settings["subtitles_enabled"], false);
    }

    #[test]
    fn language_patches_reject_duplicates_overflow_and_non_track_ids_atomically() {
        let mut lib = Library::default();
        lib.configure(&json!({"audio_preferences":["original"]}))
            .unwrap();
        let before = lib.settings.clone();
        for patch in [
            json!({"audio_preferences":["original","original"]}),
            json!({"audio_preferences":["audio_fr_main",null]}),
            json!({"audio_preferences":["sub_manual_fr"]}),
            json!({"audio_preferences":["audio_fr_dub?expire=1"]}),
            json!({"audio_preferences":[],"subtitle_preferences":["sub_auto_en","sub_auto_en"]}),
            json!({"subtitle_preferences":"sub_manual_en"}),
            json!({"subtitle_preferences":["sub_manual_en","sub_manual_fr","sub_manual_es",
                "sub_manual_it","sub_manual_de","sub_manual_ja","sub_manual_ko",
                "sub_manual_fi","sub_manual_sv"]}),
            json!({"audio_preferences":[],"subtitles_enabled":1}),
        ] {
            assert!(lib.configure(&patch).is_err());
            assert_eq!(lib.settings, before);
        }
    }

    #[test]
    fn existing_library_preserves_playback_preferences_and_shared_tv_theme() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut old, _) = Store::open(&db).unwrap();
        old.settings.as_object_mut().unwrap().remove("tv_theme");
        old.configure(&json!({"mode":"audio"})).unwrap();
        store.save(&old, 37.).unwrap();
        drop(store);
        let (store, mut lib, position) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["tv_theme"], "dark");
        assert_eq!(lib.settings["mode"], "audio");
        assert_eq!(position, 37.);
        lib.configure(&json!({"tv_theme":"light"})).unwrap();
        assert!(lib.configure(&json!({"tv_theme":"unknown"})).is_err());
        store.save(&lib, position).unwrap();
        drop(store);
        assert_eq!(Store::open(&db).unwrap().1.settings["tv_theme"], "light");
    }

    #[test]
    fn tv_language_persists_and_repairs_missing_or_invalid_saved_values() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["tv_language"], "en");

        lib.configure(&json!({"tv_language":"uk"})).unwrap();
        for invalid in [json!("it"), json!(null), json!(7), json!(["fr"])] {
            assert!(
                lib.configure(&json!({"mode":"video","tv_language":invalid}))
                    .is_err()
            );
            assert_eq!(lib.settings["tv_language"], "uk");
            assert_eq!(lib.settings["mode"], "auto");
        }
        store.save(&lib, 0.).unwrap();
        assert_eq!(Store::open(&db).unwrap().1.settings["tv_language"], "uk");

        for legacy in [None, Some(json!("unknown")), Some(json!(7))] {
            let settings = lib.settings.as_object_mut().unwrap();
            settings.remove("tv_language");
            if let Some(value) = legacy {
                settings.insert("tv_language".into(), value);
            }
            store.save(&lib, 0.).unwrap();
            let (reopened, repaired, _) = Store::open(&db).unwrap();
            assert_eq!(repaired.settings["tv_language"], "en");
            let body: String = reopened
                .0
                .query_row("SELECT body FROM state WHERE id=1", [], |row| row.get(0))
                .unwrap();
            let persisted: Library = serde_json::from_str(&body).unwrap();
            assert_eq!(persisted.settings["tv_language"], "en");
        }
    }

    #[test]
    fn standby_timer_migrates_off_and_persists_short_intervals() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["sleep_seconds"], 0);
        lib.settings
            .as_object_mut()
            .unwrap()
            .remove("sleep_seconds");
        store.save(&lib, 0.).unwrap();
        drop(store);

        let (store, mut lib, _) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["sleep_seconds"], 0);
        for seconds in [
            json!(-1),
            json!(1.5),
            json!(crate::settings::MAX_SLEEP_SECONDS + 1),
        ] {
            assert!(lib.configure(&json!({"sleep_seconds":seconds})).is_err());
        }
        lib.configure(&json!({"sleep_seconds":1})).unwrap();
        store.save(&lib, 0.).unwrap();
        drop(store);
        assert_eq!(Store::open(&db).unwrap().1.settings["sleep_seconds"], 1);
    }

    #[test]
    fn wake_on_play_migrates_on_and_preserves_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["wake_on_play"], true);
        lib.settings.as_object_mut().unwrap().remove("wake_on_play");
        store.save(&lib, 0.).unwrap();
        drop(store);

        let (store, mut lib, _) = Store::open(&db).unwrap();
        assert_eq!(lib.settings["wake_on_play"], true);
        assert!(lib.configure(&json!({"wake_on_play":"false"})).is_err());
        lib.configure(&json!({"wake_on_play":false})).unwrap();
        store.save(&lib, 0.).unwrap();
        drop(store);
        assert_eq!(Store::open(&db).unwrap().1.settings["wake_on_play"], false);
    }

    #[test]
    fn resetting_inactive_positions_preserves_start_offsets_and_both_cursors_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&db).unwrap();
        let original = lib.active_playlist.clone();
        lib.queue =
            vec![json!({"key":"queue","id":"shared","start":17.5,"resume":42,"plays":3})].into();
        lib.current = Some("queue".into());
        let saved = lib
            .add_list(
                "Saved",
                vec![
                    json!({"key":"current","id":"shared","resume":50}),
                    json!({"key":"other","id":"shared","start":8,"resume":29}),
                    json!({"key":"live","provider":"live"}),
                ],
            )
            .unwrap();
        lib.playback.entry(saved.clone()).or_default().current = Some("current".into());
        lib.switch_playlist(&saved).unwrap();
        assert_eq!(lib.current.as_deref(), Some("current"));
        let playback = serde_json::to_value(&lib.playback).unwrap();

        // A stale request for the newly selected clip, or the right clip in
        // the wrong list, cannot change its resume position.
        assert!(lib.reset_position(&saved, "current").is_err());
        assert!(lib.reset_position(&original, "current").is_err());
        assert!(lib.reset_position(&saved, "live").is_err());
        assert_eq!(lib.queue[0]["resume"], 50);
        assert!(lib.reset_position(&saved, "other").unwrap());
        assert!(lib.reset_position(&original, "queue").unwrap());
        assert!(!lib.reset_position(&original, "queue").unwrap());
        store.save(&lib, 51.).unwrap();

        let (_, lib, position) = Store::open(&db).unwrap();
        assert_eq!(position, 51.);
        assert_eq!(lib.active_playlist, saved);
        assert_eq!(lib.current.as_deref(), Some("current"));
        assert_eq!(serde_json::to_value(&lib.playback).unwrap(), playback);
        assert_eq!(lib.queue[0]["resume"], 51.);
        assert!(lib.queue[1].get("resume").is_none());
        assert_eq!(lib.queue[1]["start"], 8);
        let old = &lib.items_view(&original).unwrap()[0];
        assert!(old.get("resume").is_none());
        assert_eq!(old["start"], 17.5);
        assert_eq!(old["plays"], 3);
    }

    #[test]
    fn live_playlist_items_are_exposed_and_survive_switching_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&db).unwrap();
        let original = lib.active_playlist.clone();
        lib.queue = vec![json!({"key":"queue","id":"0123456789A","resume":42})].into();
        lib.current = Some("queue".into());
        let saved = lib
            .add_list(
                "Saved",
                vec![json!({"key":"saved","id":"0123456789B","start":5})],
            )
            .unwrap();
        lib.switch_playlist(&saved).unwrap();
        lib.current = Some("saved".into());
        lib.items(&saved).unwrap()[0]["resume"] = json!(17.);
        lib.active_playback_mut().repeat = "all".into();
        lib.active_playback_mut().repeats = 3;
        assert!(lib.switch_playlist("missing").is_err());
        assert_eq!(lib.size(), 2);
        assert!(lib.playlists[1].items.is_empty());
        assert_eq!(lib.items_view(&original).unwrap()[0]["key"], "queue");
        assert_eq!(
            lib.saved_items(&lib.playlists[1]).public()[0]["resume"],
            17.
        );
        assert_eq!(
            lib.export(&saved, true).unwrap(),
            "#EXTM3U\nhttps://www.youtube.com/watch?v=0123456789B&t=5\n"
        );
        store.save(&lib, 19.).unwrap();
        drop(store);

        let (_, mut lib, _) = Store::open(&db).unwrap();
        lib.switch_playlist(&original).unwrap();
        assert_eq!(lib.current.as_deref(), Some("queue"));
        assert_eq!(lib.items_view(&saved).unwrap()[0]["resume"], 19.);
        assert_eq!(lib.items_view("").unwrap()[0]["resume"], 42);
        lib.switch_playlist(&saved).unwrap();
        assert_eq!(lib.current.as_deref(), Some("saved"));
        assert_eq!(lib.active_playback_mut().repeats, 3);
    }

    #[test]
    fn corrupt_settings_do_not_overwrite_the_saved_library() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&db).unwrap();
        lib.settings = Value::Null;
        lib.queue.push(entry("0123456789A", 0.));
        store.save(&lib, 19.).unwrap();
        let error = Store::open(&db).err().unwrap();
        assert!(error.to_string().contains("settings"));
        let saved: String = store
            .0
            .query_row("SELECT body FROM state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(saved, serde_json::to_string(&lib).unwrap());
    }

    #[test]
    fn fresh_database_reopens_with_the_same_ordinary_playlist_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, lib, _) = Store::open(&db).unwrap();
        let original = lib.active_playlist;
        assert!(!original.is_empty());
        drop(store);

        let (_, mut lib, _) = Store::open(&db).unwrap();
        assert_eq!(lib.playlists.len(), 1);
        assert_eq!(lib.active_playlist, original);
        lib.edit(&json!({"op":"playlist_rename","key":original,"name":"Road trip"}))
            .unwrap();
        let other = lib.add_list("Other", vec![]).unwrap();
        lib.switch_playlist(&other).unwrap();
        lib.switch_playlist(&original).unwrap();
        assert_eq!(lib.list(&original).unwrap().name, "Road trip");
    }

    #[test]
    fn legacy_inactive_queue_migrates_only_when_it_has_content_or_options() {
        let dir = tempfile::tempdir().unwrap();
        for (index, clips, prefs) in [
            (0, json!([]), json!({})),
            (1, json!([]), json!({"repeat":"all","repeat_limit":2})),
            (
                2,
                json!([{"key":"first","plays":2},{"key":"second","plays":4,"resume":55}]),
                json!({"current":"second","repeat":"one","repeats":2,"reshuffle":true}),
            ),
        ] {
            let path = dir.path().join(format!("legacy-{index}.sqlite3"));
            let (store, _, _) = Store::open(&path).unwrap();
            let legacy = json!({
                "active_playlist":"named", "queue":[{"key":"selected","plays":3}],
                "standalone":clips, "playlists":[{"key":"named","name":"Queue","items":[]}],
                "settings":defaults(), "current":"selected", "revision":7,
                "playback":{"":prefs,"named":{"repeat_limit":9}}
            });
            store
                .0
                .execute(
                    "INSERT OR REPLACE INTO state VALUES(1,?,?)",
                    (legacy.to_string(), 31.),
                )
                .unwrap();
            drop(store);

            let (store, lib, position) = Store::open(&path).unwrap();
            assert_eq!(position, 31.);
            assert_eq!(lib.revision, 7);
            assert_eq!(lib.active_playlist, "named");
            assert_eq!(lib.current.as_deref(), Some("selected"));
            assert_eq!(lib.queue[0]["resume"], 31.);
            assert_eq!(lib.queue[0]["plays"], 3);
            assert_eq!(lib.playback["named"].repeat_limit, 9);
            assert!(!lib.playback.contains_key(""));
            if index == 0 {
                assert_eq!(lib.playlists.len(), 1);
                assert_eq!(lib.playlists[0].name, "Queue");
            } else {
                let queue = &lib.playlists[0];
                assert_eq!(lib.playlists.len(), 2);
                assert_eq!(queue.name, "Queue (2)");
                assert_eq!(lib.playlists[1].name, "Queue");
                assert_eq!(lib.playlists[1].key, "named");
                assert!(!queue.key.is_empty());
                assert_eq!(queue.items.as_slice(), clips.as_array().unwrap());
                let options = &lib.playback[&queue.key];
                if index == 1 {
                    assert_eq!(options.repeat_limit, 2);
                } else {
                    assert_eq!(options.current.as_deref(), Some("second"));
                    assert_eq!(options.repeat, "one");
                    assert_eq!(options.repeats, 2);
                    assert!(options.reshuffle);
                }
            }

            let keys: Vec<_> = lib.playlists.into_iter().map(|list| list.key).collect();
            let saved: String = store
                .0
                .query_row("SELECT body FROM state", [], |row| row.get(0))
                .unwrap();
            let saved: Value = serde_json::from_str(&saved).unwrap();
            assert!(saved.get("standalone").is_none());
            drop(store);
            let (_, lib, _) = Store::open(&path).unwrap();
            assert!(lib.playlists.into_iter().map(|list| list.key).eq(keys));
        }
    }

    #[test]
    fn old_global_playback_settings_migrate_without_reordering_the_active_playlist() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.sqlite3");
        let (store, _, _) = Store::open(&db).unwrap();
        let old = json!({
            "queue":[{"key":"first"},{"key":"current"}],"playlists":[],
            "settings":{"repeat":"one","shuffle":true},"current":"current","revision":0
        });
        store
            .0
            .execute(
                "INSERT OR REPLACE INTO state VALUES(1,?,?)",
                (old.to_string(), 37.),
            )
            .unwrap();
        drop(store);

        let (_, lib, _) = Store::open(&db).unwrap();
        assert!(lib.settings.get("repeat").is_none());
        assert!(lib.settings.get("shuffle").is_none());
        assert_eq!(lib.playlists[0].key, lib.active_playlist);
        assert_eq!(lib.playback[&lib.active_playlist].repeat, "one");
        assert!(lib.playback[&lib.active_playlist].reshuffle);
        assert_eq!(lib.queue[0]["key"], "first");
        assert_eq!(lib.queue[1]["key"], "current");
        assert_eq!(lib.queue[1]["resume"], 37.);
    }

    #[test]
    fn stale_queue_order() {
        let mut l = Library::default();
        let a = entry("0123456789A", 0.);
        let id = a["key"].clone();
        l.queue = vec![a, entry("0123456789B", 0.)].into();
        let keys = HashSet::from([id.as_str().unwrap()]);
        assert!(l.reorder("", &keys, None, Some(1)).is_err());
        assert_eq!(l.queue[0]["key"], id);
        assert!(l.reorder("", &keys, None, Some(0)).unwrap());
        assert_eq!(l.queue[1]["key"], id);
    }
}

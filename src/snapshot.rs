use std::{
    collections::BTreeMap,
    ops::Index,
    sync::{Arc, LazyLock, OnceLock},
};

use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::library::Library;

static ABSENT: LazyLock<Arc<Value>> = LazyLock::new(|| Arc::new(Value::Null));

/// The public controller state. Large library arrays already belong to shared,
/// redacted list views; small fields are shared with the last equal snapshot.
#[derive(Default)]
pub(crate) struct Snapshot {
    fields: BTreeMap<String, Arc<Value>>,
    queue: Option<Arc<Value>>,
    standalone: Option<Arc<Value>>,
    playlists: Option<Arc<Playlists>>,
}

pub(crate) struct SavedPlaylist {
    pub(crate) key: String,
    pub(crate) name: String,
    items: Arc<Value>,
}

impl SavedPlaylist {
    pub(crate) fn public(&self) -> &Arc<Value> {
        &self.items
    }

    pub(crate) fn items(&self) -> &[Value] {
        self.public()
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

impl PartialEq for SavedPlaylist {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.name == other.name && shared_eq(&self.items, &other.items)
    }
}

impl Serialize for SavedPlaylist {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct as _;
        let mut state = serializer.serialize_struct("Playlist", 3)?;
        state.serialize_field("key", &self.key)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("items", self.items.as_ref())?;
        state.end()
    }
}

#[derive(Default)]
struct Playlists {
    lists: Vec<Arc<SavedPlaylist>>,
    // Legacy indexing returns &Value. Neither normal JSON serialization nor
    // remote projections need to build this composite JSON tree.
    json: OnceLock<Value>,
}

impl Playlists {
    fn rebuild(lib: &Library, before: Option<&Self>) -> Option<Self> {
        let before = before.map_or(&[][..], |p| p.lists.as_slice());
        let mut lists = lib.playlists.iter().enumerate().map(|(index, playlist)| {
            let items = lib.saved_items(playlist).public();
            // Always retain the library's latest Arc. Equal content with a
            // different Arc (e.g. after reload) must not cost a scan each tick.
            let old = before.get(index).filter(|old| {
                old.key == playlist.key
                    && old.name == playlist.name
                    && Arc::ptr_eq(&old.items, &items)
            });
            (old, playlist, items)
        });
        let first = lists
            .by_ref()
            .enumerate()
            .find(|(_, (old, _, _))| old.is_none());
        let lists = if let Some((index, (_, playlist, items))) = first {
            let mut changed = Vec::with_capacity(lib.playlists.len());
            changed.extend_from_slice(&before[..index]);
            let make = |playlist: &crate::library::Playlist, items| {
                Arc::new(SavedPlaylist {
                    key: playlist.key.clone(),
                    name: playlist.name.clone(),
                    items,
                })
            };
            changed.push(make(playlist, items));
            changed.extend(lists.map(|(old, playlist, items)| {
                old.cloned().unwrap_or_else(|| make(playlist, items))
            }));
            changed
        } else if before.len() != lib.playlists.len() {
            before[..lib.playlists.len()].to_vec()
        } else {
            return None;
        };
        Some(Self {
            lists,
            json: OnceLock::new(),
        })
    }
}

impl PartialEq for Playlists {
    fn eq(&self, other: &Self) -> bool {
        self.lists.len() == other.lists.len()
            && self
                .lists
                .iter()
                .zip(&other.lists)
                .all(|(a, b)| shared_eq(a, b))
    }
}

impl Serialize for Playlists {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.lists.iter().map(Arc::as_ref))
    }
}

#[derive(Clone, Copy)]
enum Field<'a> {
    Value(&'a Arc<Value>),
    Playlists(&'a Arc<Playlists>),
}

impl PartialEq for Field<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Value(a), Self::Value(b)) => shared_eq(a, b),
            (Self::Playlists(a), Self::Playlists(b)) => shared_eq(a, b),
            _ => false,
        }
    }
}

impl Serialize for Field<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.as_ref().serialize(serializer),
            Self::Playlists(value) => value.as_ref().serialize(serializer),
        }
    }
}

fn shared_eq<T: PartialEq>(a: &Arc<T>, b: &Arc<T>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    let Value::Object(object) = value else {
        panic!("snapshot fields must be an object");
    };
    object
}

impl Snapshot {
    pub(crate) fn startup(fields: Value) -> Self {
        Self {
            fields: object(fields)
                .into_iter()
                .map(|(key, value)| (key, Arc::new(value)))
                .collect(),
            ..Self::default()
        }
    }

    pub(crate) fn new(fields: Value, lib: &Library, previous: &Self) -> Self {
        let fields = object(fields)
            .into_iter()
            .map(|(key, value)| {
                let shared = previous.fields.get(&key).filter(|old| ***old == value);
                (key, shared.cloned().unwrap_or_else(|| Arc::new(value)))
            })
            .collect();
        let playlists = Playlists::rebuild(lib, previous.playlists.as_deref())
            .map(Arc::new)
            .or_else(|| previous.playlists.clone())
            .unwrap_or_default();
        Self {
            fields,
            queue: Some(lib.queue.public()),
            standalone: Some(lib.standalone.public()),
            playlists: Some(playlists),
        }
    }

    pub(crate) fn with_benchmark_history(mut self, history: Arc<Value>) -> Self {
        self.fields.insert("benchmark_history".into(), history);
        self
    }

    pub(crate) fn with_cache(mut self, coverage: Arc<Value>, downloads: Arc<Value>) -> Self {
        self.fields.insert("cache_coverage".into(), coverage);
        self.fields.insert("cache_downloads".into(), downloads);
        self
    }

    pub(crate) fn queue(&self) -> &Arc<Value> {
        self.queue.as_ref().unwrap_or(&ABSENT)
    }

    pub(crate) fn saved_playlists(&self) -> impl Iterator<Item = &SavedPlaylist> {
        self.playlists
            .iter()
            .flat_map(|p| p.lists.iter().map(Arc::as_ref))
    }

    pub(crate) fn active_playlist(&self) -> &str {
        self["active_playlist"].as_str().unwrap_or_default()
    }

    fn field(&self, name: &str) -> Option<Field<'_>> {
        match name {
            "queue" => self.queue.as_ref().map(Field::Value),
            "standalone" => self.standalone.as_ref().map(Field::Value),
            "playlists" => self.playlists.as_ref().map(Field::Playlists),
            _ => self.fields.get(name).map(Field::Value),
        }
    }

    fn entries(&self) -> impl Iterator<Item = (&str, Field<'_>)> {
        self.fields
            .iter()
            .map(|(key, value)| (key.as_str(), Field::Value(value)))
            .chain(
                self.queue
                    .iter()
                    .map(|value| ("queue", Field::Value(value))),
            )
            .chain(
                self.standalone
                    .iter()
                    .map(|value| ("standalone", Field::Value(value))),
            )
            .chain(
                self.playlists
                    .iter()
                    .map(|lists| ("playlists", Field::Playlists(lists))),
            )
    }

    pub(crate) fn same_field(&self, previous: &Self, name: &str) -> bool {
        self.field(name) == previous.field(name)
    }

    /// Report changed fields, or return false if a removal needs a full reset.
    pub(crate) fn changes_from(&self, previous: &Self, mut changed: impl FnMut(&str)) -> bool {
        if previous.entries().any(|(key, _)| self.field(key).is_none()) {
            return false;
        }
        for (key, value) in self.entries() {
            if previous.field(key) != Some(value) {
                changed(key);
            }
        }
        true
    }

    pub(crate) fn write_patch<'a>(
        &'a self,
        out: &mut Vec<u8>,
        keys: impl Iterator<Item = &'a str>,
        playlist_delta: Option<impl Serialize>,
    ) -> serde_json::Result<()> {
        use serde::ser::SerializeMap;
        let mut serializer = serde_json::Serializer::new(out);
        let mut map = serializer.serialize_map(None)?;
        for key in keys {
            if key == "playlists"
                && let Some(delta) = &playlist_delta
            {
                map.serialize_entry("playlist_delta", delta)?;
            } else {
                let field = self
                    .field(key)
                    .expect("patch names a current snapshot field");
                map.serialize_entry(key, &field)?;
            }
        }
        map.end()
    }

    #[cfg(test)]
    pub(crate) fn from_json(fields: Value) -> Self {
        let mut fields = object(fields);
        let queue = fields.remove("queue").map(Arc::new);
        let standalone = fields.remove("standalone").map(Arc::new);
        let playlists = fields.remove("playlists").map(|value| {
            let Value::Array(values) = value else {
                panic!("expected a playlist array");
            };
            Arc::new(Playlists {
                lists: values
                    .into_iter()
                    .map(|mut list| {
                        Arc::new(SavedPlaylist {
                            key: list["key"].as_str().unwrap_or_default().into(),
                            name: list["name"].as_str().unwrap_or_default().into(),
                            items: Arc::new(list["items"].take()),
                        })
                    })
                    .collect(),
                json: OnceLock::new(),
            })
        });
        Self {
            fields: fields
                .into_iter()
                .map(|(key, value)| (key, Arc::new(value)))
                .collect(),
            queue,
            standalone,
            playlists,
        }
    }
}

impl Index<&str> for Snapshot {
    type Output = Value;

    fn index(&self, name: &str) -> &Value {
        match self.field(name) {
            Some(Field::Value(value)) => value,
            Some(Field::Playlists(value)) => value.json.get_or_init(|| {
                serde_json::to_value(value.as_ref())
                    .expect("public playlist list serializes to JSON")
            }),
            None => &Value::Null,
        }
    }
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.entries().eq(other.entries())
    }
}

impl Serialize for Snapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.entries())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::library::Playlist;

    #[test]
    fn active_playlist_shares_redacted_queue_and_edit_preserves_prior_public_state() {
        let mut lib = Library::default();
        for (key, name) in [("active", "Live"), ("saved", "Saved")] {
            lib.playlists.push(Playlist {
                key: key.into(),
                name: name.into(),
                items: Default::default(),
            });
        }
        lib.active_playlist = "active".into();
        lib.queue.push(json!({
            "key":"camera", "provider":"live", "title":"Before",
            "stream_url":"rtsp://user:password@camera.invalid/stream"
        }));
        lib.playlists[1]
            .items
            .push(json!({"key":"saved-clip","title":"Untouched"}));

        let fields = |position| json!({"player":{"position":position},"settings":{"volume":50}});
        let initial = Snapshot::new(fields(0), &lib, &Snapshot::default());
        let tick = Snapshot::new(fields(1), &lib, &initial);
        assert!(Arc::ptr_eq(initial.queue(), tick.queue()));
        assert!(Arc::ptr_eq(
            initial.playlists.as_ref().unwrap(),
            tick.playlists.as_ref().unwrap()
        ));

        lib.queue[0]["title"] = json!("After");
        let edited = Snapshot::new(fields(1), &lib, &tick);
        let mut lists = edited.saved_playlists();
        let active = lists.next().unwrap();
        assert_eq!(active.items()[0]["title"], "After");
        assert!(Arc::ptr_eq(edited.queue(), active.public()));
        let saved = lists.next().unwrap();
        assert!(Arc::ptr_eq(
            saved.public(),
            tick.saved_playlists().nth(1).unwrap().public()
        ));

        let wire = serde_json::to_value(&edited).unwrap();
        assert_eq!(wire["playlists"][0]["items"], wire["queue"]);
        assert_eq!(
            wire["queue"][0],
            json!({"key":"camera","provider":"live","title":"After"})
        );
        assert!(edited.playlists.as_ref().unwrap().json.get().is_none());
        assert_eq!(edited["playlists"], wire["playlists"]);
        assert_eq!(tick["queue"][0]["title"], "Before");

        let reloaded = serde_json::from_value(serde_json::to_value(&lib).unwrap()).unwrap();
        let same = Snapshot::new(fields(1), &reloaded, &edited);
        assert!(same == edited);
        assert!(Arc::ptr_eq(
            same.queue(),
            same.saved_playlists().next().unwrap().public()
        ));
    }
}

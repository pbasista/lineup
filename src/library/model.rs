use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock},
};

#[path = "history.rs"]
pub(crate) mod history;
#[path = "operations.rs"]
pub(crate) mod operations;
#[path = "order.rs"]
pub(crate) mod order;
#[path = "portability.rs"]
pub(crate) mod portability;

pub const LIMIT: usize = 5000;
// Older libraries could hold 256 saved lists in addition to the Queue.
pub(crate) const MAX_PLAYLISTS: usize = 257;
pub(crate) const DEFAULT_PLAYLIST: &str = "Queue";

pub fn key() -> String {
    format!("{:016x}", rand::random::<u64>())
}
pub fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
pub fn number(v: &Value, k: &str) -> f64 {
    v[k].as_f64().unwrap_or_default()
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Clips {
    items: Vec<Value>,
    #[serde(skip)]
    public: OnceLock<Arc<Value>>,
}

impl Clips {
    pub(crate) fn public(&self) -> Arc<Value> {
        Arc::clone(self.public.get_or_init(|| Arc::new(public_items(self))))
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&Value) -> bool) {
        let public = &mut self.public;
        self.items.retain(|item| {
            let keep = keep(item);
            if !keep {
                public.take();
            }
            keep
        });
    }

    fn matching_mut<'a>(
        &'a mut self,
        matches: impl Fn(&Value) -> bool + 'a,
    ) -> impl Iterator<Item = &'a mut Value> {
        // A metadata scan can visit every list without editing every list.
        let mut public = Some(&mut self.public);
        self.items.iter_mut().filter(move |item| {
            let matched = matches(item);
            if matched && let Some(public) = public.take() {
                public.take();
            }
            matched
        })
    }
}

impl Deref for Clips {
    type Target = Vec<Value>;

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl DerefMut for Clips {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.public.take();
        &mut self.items
    }
}

impl From<Vec<Value>> for Clips {
    fn from(items: Vec<Value>) -> Self {
        Self {
            items,
            public: OnceLock::new(),
        }
    }
}

impl FromIterator<Value> for Clips {
    fn from_iter<T: IntoIterator<Item = Value>>(iter: T) -> Self {
        iter.into_iter().collect::<Vec<_>>().into()
    }
}

impl<'a> IntoIterator for &'a Clips {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Clips {
    type Item = &'a mut Value;
    type IntoIter = std::slice::IterMut<'a, Value>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub key: String,
    pub name: String,
    pub items: Clips,
}

impl Playlist {
    pub(crate) fn empty_queue() -> Self {
        Self {
            key: key(),
            name: DEFAULT_PLAYLIST.into(),
            items: Clips::default(),
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Playback {
    pub current: Option<String>,
    pub repeat: String,
    pub repeat_limit: u64,
    pub repeats: u64,
    pub reshuffle: bool,
}
impl Default for Playback {
    fn default() -> Self {
        Self {
            current: None,
            repeat: "off".into(),
            repeat_limit: 0,
            repeats: 0,
            reshuffle: false,
        }
    }
}
impl Playback {
    pub fn can_repeat(&self) -> bool {
        self.repeat_limit == 0 || self.repeats < self.repeat_limit
    }
}

#[derive(Serialize, Deserialize)]
pub struct Library {
    pub queue: Clips,
    #[serde(default)]
    pub active_playlist: String,
    #[serde(default)]
    pub playback: HashMap<String, Playback>,
    pub playlists: Vec<Playlist>,
    pub settings: Value,
    pub current: Option<String>,
    pub revision: u64,
}

pub(crate) fn youtube_thumbnail(id: &str) -> String {
    format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")
}

pub fn entry(id: &str, start: f64) -> Value {
    json!({"key":key(),"id":id,"title":id,"channel":"","thumbnail":youtube_thumbnail(id),"duration":0,"start":start,"status":"queued"})
}

pub(crate) fn live(item: &Value) -> bool {
    item["provider"] == "live"
}

// A YouTube broadcast keeps its video ID for sharing and later archive playback.
// Only the live provider owns camera credentials and editable stream URLs.
pub(crate) fn live_playback(item: &Value) -> bool {
    live(item) || item["youtube_live"] == true
}

pub(crate) fn available(item: &Value) -> bool {
    !matches!(text(item, "status"), "private" | "deleted" | "unavailable")
}

pub(crate) fn resume(item: &Value) -> f64 {
    if live_playback(item) {
        return 0.;
    }
    item["resume"]
        .as_f64()
        .unwrap_or_else(|| number(item, "start"))
}

// SQLite and undo retain the connection details. Controller snapshots, item
// previews, and TV metadata must never serialize those details.
pub(crate) struct PublicItem<'a>(pub &'a Value);
impl Serialize for PublicItem<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if live(self.0) {
            serializer.collect_map(
                self.0
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(k, _)| *k != "stream_url"),
            )
        } else {
            self.0.serialize(serializer)
        }
    }
}

fn public_items(items: &[Value]) -> Value {
    // Most entries are already public JSON. Only live streams need to go
    // through the credential filter when building an in-memory snapshot.
    items
        .iter()
        .map(|item| {
            if live(item) {
                json!(PublicItem(item))
            } else {
                item.clone()
            }
        })
        .collect()
}

pub(crate) fn renamed(name: &str) -> Result<String> {
    let s = name.trim();
    ensure!(
        !s.is_empty() && s.chars().count() <= 120 && !s.contains(['\n', '\r']),
        "Choose a playlist name of 1–120 characters"
    );
    Ok(s.into())
}

impl Library {
    pub(crate) fn new(settings: Value) -> Self {
        let playlist = Playlist::empty_queue();
        Self {
            queue: Clips::default(),
            active_playlist: playlist.key.clone(),
            playlists: vec![playlist],
            playback: HashMap::new(),
            settings,
            current: None,
            revision: 0,
        }
    }

    // The active list lives in queue, not in its saved slot. Walk physical
    // storage once when looking up an entry across all playlists.
    pub(crate) fn all_items(&self) -> impl Iterator<Item = &Value> {
        self.queue
            .iter()
            .chain(self.playlists.iter().flat_map(|p| &p.items))
    }

    pub(crate) fn matching_items_mut<'a>(
        &'a mut self,
        matches: impl Fn(&Value) -> bool + Copy + 'a,
    ) -> impl Iterator<Item = &'a mut Value> {
        std::iter::once(&mut self.queue)
            .chain(self.playlists.iter_mut().map(|p| &mut p.items))
            .flat_map(move |clips| clips.matching_mut(matches))
    }

    pub fn size(&self) -> usize {
        self.queue.len() + self.playlists.iter().map(|p| p.items.len()).sum::<usize>()
    }

    pub fn index(&self) -> Option<usize> {
        self.current
            .as_ref()
            .and_then(|k| self.queue.iter().position(|v| text(v, "key") == k))
    }
    pub fn list(&mut self, k: &str) -> Result<&mut Playlist> {
        self.playlists
            .iter_mut()
            .find(|p| p.key == k)
            .context("Playlist not found")
    }
    pub(crate) fn list_cursor(&self, selector: &str) -> Option<&str> {
        let playlist = self.playlist_key(selector);
        if playlist == self.active_playlist {
            self.current.as_deref()
        } else {
            self.playback.get(playlist)?.current.as_deref()
        }
    }

    pub(crate) fn clear_missing_cursor(&mut self, selector: &str) -> Result<()> {
        if !self.is_active(selector)
            && let Some(key) = self.list_cursor(selector)
            && !self
                .items_view(selector)?
                .iter()
                .any(|item| item["key"] == key)
        {
            let state = self.playback_for_mut(selector).unwrap();
            state.current = None;
            state.repeats = 0;
        }
        Ok(())
    }

    /// Resolves an item-list selector to its stable playback key.
    pub fn playlist_key<'a>(&'a self, k: &'a str) -> &'a str {
        Self::resolve_key(k, &self.active_playlist)
    }

    fn resolve_key<'a>(selector: &'a str, active: &'a str) -> &'a str {
        if selector.is_empty() {
            active
        } else {
            selector
        }
    }

    pub(crate) fn playback_for_mut(&mut self, selector: &str) -> Option<&mut Playback> {
        self.playback
            .get_mut(Self::resolve_key(selector, &self.active_playlist))
    }
    pub(crate) fn is_active(&self, k: &str) -> bool {
        self.playlist_key(k) == self.active_playlist
    }
    pub fn items(&mut self, k: &str) -> Result<&mut Clips> {
        if self.is_active(k) {
            Ok(&mut self.queue)
        } else {
            Ok(&mut self.list(k)?.items)
        }
    }
    pub fn items_view(&self, k: &str) -> Result<&[Value]> {
        if self.is_active(k) {
            Ok(&self.queue)
        } else {
            self.playlists
                .iter()
                .find(|p| p.key == k)
                .map(|p| p.items.as_slice())
                .context("Playlist not found")
        }
    }

    pub fn active_playback_mut(&mut self) -> &mut Playback {
        self.playback
            .entry(self.active_playlist.clone())
            .or_default()
    }

    /// Switches the storage and cursor, leaving player transport to the caller.
    /// Unlike `items`, `playlist` must be a stable, nonempty key.
    pub fn switch_playlist(&mut self, playlist: &str) -> Result<()> {
        if self.active_playlist == playlist {
            return Ok(());
        }
        let index = |k: &str| {
            self.playlists
                .iter()
                .position(|p| p.key == k)
                .context("Playlist not found")
        };
        let incoming = index(playlist)?;
        let outgoing = index(&self.active_playlist)?;
        let current = self.index().and(self.current.take());
        let old_key = std::mem::replace(&mut self.active_playlist, playlist.to_owned());
        if let Some(playback) = self.playback.get_mut(&old_key) {
            playback.current = current;
        } else if current.is_some() {
            self.playback.insert(
                old_key,
                Playback {
                    current,
                    ..Playback::default()
                },
            );
        }
        std::mem::swap(&mut self.queue, &mut self.playlists[outgoing].items);
        std::mem::swap(&mut self.queue, &mut self.playlists[incoming].items);
        if let Some(playback) = self.playback.get_mut(playlist) {
            if let Some(key) = &playback.current
                && self.queue.iter().any(|item| item["key"] == *key)
            {
                self.current = playback.current.clone();
            } else if playback.current.take().is_some() {
                playback.repeats = 0;
            }
        }
        Ok(())
    }
    pub(crate) fn remove_playlist(&mut self, key: &str) -> Result<()> {
        let index = self
            .playlists
            .iter()
            .position(|p| p.key == key)
            .context("Playlist not found")?;
        if self.active_playlist == key {
            let replacement = if let Some(list) = self.playlists.iter().find(|p| p.key != key) {
                list.key.clone()
            } else {
                let list = Playlist::empty_queue();
                let key = list.key.clone();
                self.playlists.push(list);
                key
            };
            self.switch_playlist(&replacement)?;
        }
        self.playlists.remove(index);
        self.playback.remove(key);
        Ok(())
    }

    pub(crate) fn saved_items<'a>(&'a self, playlist: &'a Playlist) -> &'a Clips {
        if playlist.key == self.active_playlist {
            &self.queue
        } else {
            &playlist.items
        }
    }
    pub fn insert(&mut self, item: Value, target: &str, after: Option<&str>) -> Result<()> {
        ensure!(self.size() < LIMIT, "Library is full");
        let current = self.index();
        let items = self.items(match target {
            "now" | "next" | "queue" => "",
            k => k,
        })?;
        let at = after
            .and_then(|k| {
                items
                    .iter()
                    .position(|v| text(v, "key") == k)
                    .map(|i| i + 1)
            })
            .unwrap_or_else(|| match target {
                "now" | "next" => current.map_or(0, |i| i + 1),
                _ => items.len(),
            });
        items.insert(at, item);
        Ok(())
    }

    pub(crate) fn reorder(
        &mut self,
        selector: &str,
        keys: &HashSet<&str>,
        before: Option<&str>,
        revision: Option<u64>,
    ) -> Result<bool> {
        ensure!(
            revision == Some(self.revision),
            "List changed. Try moving again."
        );
        self.reorder_matching(selector, |key| keys.contains(key), keys.len(), before)
    }

    pub(crate) fn reorder_matching(
        &mut self,
        selector: &str,
        selected: impl Fn(&str) -> bool,
        selected_count: usize,
        before: Option<&str>,
    ) -> Result<bool> {
        let items = self.items(selector)?;
        let (mut first, mut last, mut count) = (0, 0, 0);
        let mut destination = None;
        for (i, item) in items.iter().enumerate() {
            let key = text(item, "key");
            if before == Some(key) {
                destination = Some(i - count);
            }
            if selected(key) {
                if count == 0 {
                    first = i;
                }
                last = i;
                count += 1;
            }
        }
        ensure!(count > 0 && count == selected_count, "Entry missing");
        let to = if let Some(key) = before {
            let at = destination.context("Destination missing")?;
            if selected(key) {
                return Ok(false);
            }
            at
        } else {
            items.len() - count
        };
        if last - first + 1 == count {
            if to == first {
                return Ok(false);
            }
            if to < first {
                items[to..=last].rotate_right(count);
            } else {
                items[first..to + count].rotate_left(count);
            }
        } else {
            let mut moved = Vec::with_capacity(count);
            moved.extend(items.extract_if(.., |item| selected(text(item, "key"))));
            items.splice(to..to, moved);
        }
        Ok(true)
    }
    pub(crate) fn unique_name(&self, name: &str, except: Option<&str>) -> Result<String> {
        let name = renamed(name)?;
        let mut unique = name.clone();
        let mut n = 2;
        while self
            .playlists
            .iter()
            .any(|p| p.name == unique && Some(p.key.as_str()) != except)
        {
            let suffix = format!(" ({n})");
            unique = name.chars().take(120 - suffix.len()).collect();
            unique.push_str(&suffix);
            n += 1;
        }
        Ok(unique)
    }

    pub fn add_list(&mut self, name: &str, items: Vec<Value>) -> Result<String> {
        ensure!(
            self.playlists.len() < MAX_PLAYLISTS && self.size() + items.len() <= LIMIT,
            "Library is full"
        );
        let unique = self.unique_name(name, None)?;
        let key = key();
        self.playlists.push(Playlist {
            key: key.clone(),
            name: unique,
            items: items.into(),
        });
        Ok(key)
    }

    pub(crate) fn rename_list(&mut self, key: &str, name: &str) -> Result<()> {
        let name = renamed(name)?;
        ensure!(
            !self
                .playlists
                .iter()
                .any(|p| p.key != key && p.name == name),
            "Playlist name already in use"
        );
        self.list(key)?.name = name;
        Ok(())
    }
}

pub(crate) fn set_resume(item: &mut Value, position: f64) -> bool {
    if live_playback(item) || position == number(item, "start") {
        item.as_object_mut().unwrap().remove("resume").is_some()
    } else if item["resume"].as_f64() != Some(position) {
        item["resume"] = json!(position);
        true
    } else {
        false
    }
}

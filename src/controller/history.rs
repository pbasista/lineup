use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};

use super::{Controller, Phase, media, playback::Status, queue::Import};
use crate::{
    immich::Photos,
    library::{
        self, Clips, LIMIT, Library, Playback, Playlist, media_permitted, number, set_resume, text,
    },
};

const MAX_STEPS: usize = 64;
// Count retained clip payloads and references as well as action count: a
// history of repeatedly clearing a full library should not grow by 64 libraries.
const MAX_WEIGHT: usize = 10 * LIMIT;

pub(super) struct History {
    token: String,
    undo: VecDeque<Action>,
    redo: VecDeque<Action>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            token: library::key(),
            undo: VecDeque::new(),
            redo: VecDeque::new(),
        }
    }
}

impl History {
    pub(super) fn snapshot(&self) -> Value {
        let mut result = json!({"token": self.token});
        result["undo"] = self.undo.iter().rev().map(Action::summary).collect();
        result["redo"] = self.redo.iter().rev().map(Action::summary).collect();
        result
    }

    fn record(&mut self, action: Action) -> String {
        self.redo.clear();
        // The first undo token also identifies the journal entry. Later
        // undo/redo operations rotate the token without renaming the action.
        self.token.clone_from(&action.change_id);
        self.undo.push_back(action);
        self.trim();
        self.token.clone()
    }

    fn invalidate(&mut self) {
        self.token = library::key();
    }

    fn trim(&mut self) {
        let mut weight: usize = self.undo.iter().chain(&self.redo).map(Action::weight).sum();
        while self.undo.len() + self.redo.len() > MAX_STEPS || weight > MAX_WEIGHT {
            // Remove the distant end of a stack, never skip an intermediate action.
            let removed = if self.undo.len() >= self.redo.len() {
                self.undo.pop_front()
            } else {
                self.redo.pop_front()
            };
            let Some(removed) = removed else { break };
            weight -= removed.weight();
        }
    }

    fn owns_import(&self, job: &str) -> bool {
        self.undo.iter().rev().any(|action| action.owns_import(job))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Before,
    After,
}

impl Side {
    fn restoring(self, added: bool) -> bool {
        (self == Self::After) == added
    }

    fn get<T>(self, pair: &(T, T)) -> &T {
        match self {
            Self::Before => &pair.0,
            Self::After => &pair.1,
        }
    }
}

struct Action {
    change_id: String,
    label: &'static str,
    client: String,
    at: u64,
    change: Change,
    selection: Option<SelectionChange>,
    imports: Vec<String>,
}

impl Action {
    fn owns_import(&self, job: &str) -> bool {
        self.imports.iter().any(|key| key == job)
    }
    fn summary(&self) -> Value {
        let label = match &self.change {
            Change::Seek {
                positions: (from, to),
                ..
            } => {
                let clock = |position: f64| {
                    let seconds = position as u64;
                    format!("{}:{:02}", seconds / 60, seconds % 60)
                };
                format!("{} · {} → {}", self.label, clock(*from), clock(*to))
            }
            Change::Settings { fields, .. }
                if let [(key, (Some(from), Some(to)))] = fields.as_slice()
                    && key == "volume" =>
            {
                format!("Volume · {from}% → {to}%")
            }
            _ => self.label.to_owned(),
        };
        json!({"change_id": self.change_id, "label": label, "client": self.client, "at": self.at})
    }

    fn weight(&self) -> usize {
        1 + match &self.change {
            Change::Structure(change) => change.weight(),
            Change::Counts { counts, .. } => counts.len(),
            _ => 0,
        }
    }
}

enum Change {
    Structure(Structure),
    Stream {
        key: String,
        details: (Value, Value),
    },
    Rename {
        playlist: String,
        names: (String, String),
    },
    Options(OptionChange),
    Counts {
        playlist: String,
        counts: Vec<(String, u64)>,
    },
    Settings {
        fields: Vec<(String, (Option<Value>, Option<Value>))>,
        last_volume: Option<(u64, u64)>,
    },
    Seek {
        playlist: String,
        key: String,
        positions: (f64, f64),
    },
    ResumeReset(ResumeReset),
    Transport,
}

pub(super) struct Capture {
    label: &'static str,
    selection: Option<Selection>,
    kind: Captured,
}

enum Captured {
    Structure(StructureCapture),
    Stream {
        key: String,
        before: Value,
    },
    Reorder {
        playlist: String,
        before: Vec<Placement>,
    },
    Rename {
        playlist: String,
        name: String,
    },
    Options {
        playlist: String,
        before: Options,
    },
    Counts {
        playlist: String,
        before: Vec<(String, u64)>,
    },
    Settings {
        fields: Vec<(String, Option<Value>)>,
        last_volume: Option<u64>,
    },
    ResumeReset(ResumeReset),
    Swap(ListDelta),
    Transport,
}

struct ResumeReset {
    selector: String,
    key: String,
    before: f64,
}

impl ResumeReset {
    fn replay(&self, lib: &mut Library, side: Side) -> bool {
        let Ok(item) = lib.inactive_resume_item(&self.selector, &self.key) else {
            return false;
        };
        let expected = (side == Side::After).then_some(self.before);
        // Progress updated by subsequent playback takes precedence over this
        // metadata edit, as does the clock of the currently selected clip.
        if item["resume"].as_f64() != expected {
            return false;
        }
        let position = if side == Side::Before {
            self.before
        } else {
            number(item, "start")
        };
        set_resume(item, position)
    }
}

#[derive(Clone)]
struct Selection {
    playlist: String,
    key: Option<String>,
    position: f64,
    wanted: bool,
    paused: bool,
    direct_video: bool,
}

impl Selection {
    fn capture(c: &Controller) -> Self {
        Self {
            playlist: c.lib.active_playlist.clone(),
            key: c.lib.current.clone(),
            position: c.position(),
            wanted: c.phase.wants_media(),
            paused: c.paused,
            direct_video: c.direct_video.is_some() && c.direct_video == c.lib.current,
        }
    }

    fn same_clip(&self, other: &Self) -> bool {
        self.playlist == other.playlist && self.key == other.key
    }
}

struct SelectionChange {
    states: (Selection, Selection),
    deliberate: bool,
}

fn history_items<'a>(lib: &'a Library, key: &str) -> Option<&'a [Value]> {
    lib.items_view(key).ok()
}

fn history_items_mut<'a>(lib: &'a mut Library, key: &str) -> Option<&'a mut Clips> {
    lib.items(key).ok()
}

fn item_key(item: &Value) -> &str {
    text(item, "key")
}

fn result_keys<'a>(result: &'a Value, field: &str) -> impl Iterator<Item = &'a str> {
    result[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn library_item(item: &&Value) -> bool {
    item["presentation_music"] != true
}

fn saved<'a>(lib: &'a Library, key: &str) -> Option<&'a Playlist> {
    lib.playlists.iter().find(|list| list.key == key)
}

fn destination<'a>(lib: &'a Library, name: &'a str) -> &'a str {
    match name {
        "now" | "next" | "queue" => &lib.active_playlist,
        _ => lib.playlist_key(name),
    }
}

#[derive(Default)]
struct Options {
    repeat: String,
    repeat_limit: u64,
    reshuffle: bool,
    repeats: u64,
}

impl Options {
    fn read(lib: &Library, playlist: &str) -> Self {
        let p = lib.playback.get(playlist);
        Self {
            repeat: p.map_or_else(|| "off".into(), |p| p.repeat.clone()),
            repeat_limit: p.map_or(0, |p| p.repeat_limit),
            reshuffle: p.is_some_and(|p| p.reshuffle),
            repeats: p.map_or(0, |p| p.repeats),
        }
    }
}

struct OptionChange {
    playlist: String,
    repeat: Option<(String, String)>,
    repeat_limit: Option<(u64, u64)>,
    reshuffle: Option<(bool, bool)>,
    repeats: Option<(u64, u64)>,
}

fn different<T: PartialEq>(before: T, after: T) -> Option<(T, T)> {
    (before != after).then_some((before, after))
}

impl OptionChange {
    fn finish(playlist: String, before: Options, lib: &Library) -> Option<Self> {
        let after = Options::read(lib, &playlist);
        let change = Self {
            playlist,
            repeat: different(before.repeat, after.repeat),
            repeat_limit: different(before.repeat_limit, after.repeat_limit),
            reshuffle: different(before.reshuffle, after.reshuffle),
            repeats: different(before.repeats, after.repeats),
        };
        (change.repeat.is_some()
            || change.repeat_limit.is_some()
            || change.reshuffle.is_some()
            || change.repeats.is_some())
        .then_some(change)
    }

    fn apply(&self, lib: &mut Library, side: Side) {
        if saved(lib, &self.playlist).is_none() {
            return;
        }
        let p = lib.playback.entry(self.playlist.clone()).or_default();
        if let Some(repeat) = &self.repeat {
            p.repeat.clone_from(side.get(repeat));
        }
        if let Some(limit) = &self.repeat_limit {
            p.repeat_limit = *side.get(limit);
        }
        if let Some(reshuffle) = &self.reshuffle {
            p.reshuffle = *side.get(reshuffle);
        }
        if let Some(repeats) = &self.repeats {
            p.repeats = *side.get(repeats);
        }
    }
}

#[derive(Default)]
struct StructureCapture {
    lists: Vec<ListCapture>,
    parked: HashMap<String, Value>,
    created_after: Option<usize>,
    inserted_into: Option<String>,
    deleted: Option<SavedList>,
    options: Option<(String, Options)>,
    cursor: Option<(String, Cursor)>,
    transport: bool,
}

#[derive(Default, PartialEq, Eq)]
struct Cursor {
    key: Option<String>,
    repeats: u64,
}

impl Cursor {
    fn read(lib: &Library, playlist: &str) -> Self {
        lib.playback
            .get(playlist)
            .map_or_else(Self::default, |state| Self {
                key: state.current.clone(),
                repeats: state.repeats,
            })
    }

    fn capture(lib: &Library, playlist: &str) -> Option<(String, Self)> {
        (playlist != lib.active_playlist).then(|| (playlist.into(), Self::read(lib, playlist)))
    }
}

pub(super) struct ImportPlayback {
    selection: Selection,
    cursor: Option<(String, Cursor)>,
}

struct ListCapture {
    key: String,
    order: Vec<String>,
}

enum Copies<'a> {
    None,
    One(&'a str),
    Selected(HashSet<&'a str>),
    All,
}

impl StructureCapture {
    fn list(&mut self, lib: &Library, key: &str, copies: Copies<'_>) {
        if let Some(items) = history_items(lib, key) {
            self.lists.push(ListCapture {
                key: key.into(),
                order: items
                    .iter()
                    .filter(library_item)
                    .map(|item| {
                        let key = item_key(item);
                        if match &copies {
                            Copies::None => false,
                            Copies::One(k) => key == *k,
                            Copies::Selected(keys) => keys.contains(key),
                            Copies::All => true,
                        } {
                            self.parked.insert(key.into(), item.clone());
                        }
                        key.into()
                    })
                    .collect(),
            });
        }
    }

    fn delete(&mut self, lib: &Library, key: &str) -> Option<()> {
        let at = lib.playlists.iter().position(|p| p.key == key)?;
        if lib.playlists.len() == 1 {
            self.created_after = Some(0);
        }
        self.deleted = Some(SavedList {
            at,
            list: Playlist {
                key: key.into(),
                name: lib.playlists[at].name.clone(),
                items: history_items(lib, key)?
                    .iter()
                    .filter(library_item)
                    .cloned()
                    .collect(),
            },
            playback: lib.playback.get(key).cloned(),
        });
        Some(())
    }

    fn remember(&mut self, selected: &Selection) {
        if let Some(key) = &selected.key {
            let item = self.parked.get_mut(key).or_else(|| {
                self.deleted
                    .as_mut()
                    .filter(|p| p.list.key == selected.playlist)?
                    .list
                    .items
                    .iter_mut()
                    .find(|item| item_key(item) == key)
            });
            if let Some(item) = item {
                set_resume(item, selected.position);
            }
        }
        if let Some(deleted) = &mut self.deleted
            && deleted.list.key == selected.playlist
        {
            deleted
                .playback
                .get_or_insert_with(Playback::default)
                .current
                .clone_from(&selected.key);
        }
    }

    fn finish(self, lib: &Library) -> Structure {
        let mut change = Structure {
            parked: self.parked,
            options: self
                .options
                .and_then(|(playlist, options)| OptionChange::finish(playlist, options, lib)),
            cursor: self.cursor.and_then(|(playlist, before)| {
                let after = Cursor::read(lib, &playlist);
                Some((playlist, different(before, after)?))
            }),
            ..Structure::default()
        };
        if let Some(start) = self.created_after {
            change
                .playlists
                .extend(lib.playlists.iter().skip(start).map(|p| Presence {
                    key: p.key.clone(),
                    added: true,
                    parked: None,
                }));
        }
        if let Some(deleted) = self.deleted {
            if saved(lib, &deleted.list.key).is_none() {
                change.playlists.push(Presence {
                    key: deleted.list.key.clone(),
                    added: false,
                    parked: Some(deleted),
                });
            }
        }
        for list in self.lists {
            if let Some(items) = history_items(lib, &list.key) {
                let after: Vec<_> = items.iter().filter(library_item).map(item_key).collect();
                if let Some(delta) = ListDelta::between(list, &after) {
                    change.lists.push(delta);
                }
            }
        }
        change
    }
}

#[derive(Default)]
struct Structure {
    playlists: Vec<Presence>,
    lists: Vec<ListDelta>,
    parked: HashMap<String, Value>,
    options: Option<OptionChange>,
    cursor: Option<(String, (Cursor, Cursor))>,
    undo_imports: Vec<(usize, Import)>,
    redo_imports: Vec<(usize, Import)>,
}

impl Structure {
    fn empty(&self) -> bool {
        self.playlists.is_empty()
            && self.lists.is_empty()
            && self.options.is_none()
            && self.cursor.is_none()
            && self.undo_imports.is_empty()
            && self.redo_imports.is_empty()
    }

    fn weight(&self) -> usize {
        self.lists.iter().map(ListDelta::weight).sum::<usize>()
            + self.parked.len()
            + self
                .undo_imports
                .iter()
                .chain(&self.redo_imports)
                .map(|(_, job)| job.history_weight())
                .sum::<usize>()
            + self
                .playlists
                .iter()
                .map(|p| 1 + p.parked.as_ref().map_or(0, |saved| saved.list.items.len()))
                .sum::<usize>()
    }

    fn insert_before_placement(
        &mut self,
        playlist: &str,
        successor: &str,
        previous: Option<&str>,
        added: &str,
    ) {
        for placement in self
            .lists
            .iter_mut()
            .filter(|list| list.key == playlist)
            .flat_map(|list| &mut list.placed)
        {
            if placement.key == successor && placement.after.as_deref() == previous {
                placement.after = Some(added.into());
            }
        }
    }

    fn record_added_clip(&mut self, playlist: &str, items: &[Value], at: usize) {
        // A newly created playlist will be detached as a unit on undo.
        if self.playlists.iter().any(|p| p.added && p.key == playlist) {
            return;
        }
        let placed = Placement::for_item(items, at, true);
        if let Some(list) = self.lists.iter_mut().find(|list| list.key == playlist) {
            list.placed.push(placed);
        } else {
            self.lists.push(ListDelta {
                key: playlist.into(),
                placed: vec![placed],
                order: None,
            });
        }
    }
}

struct Presence {
    key: String,
    added: bool,
    parked: Option<SavedList>,
}

struct SavedList {
    at: usize,
    list: Playlist,
    playback: Option<Playback>,
}

struct ListDelta {
    key: String,
    placed: Vec<Placement>,
    order: Option<(Vec<String>, Vec<String>)>,
}

struct Placement {
    key: String,
    added: bool,
    at: usize,
    after: Option<String>,
    before: Option<String>,
}

impl Placement {
    fn selected(items: &[Value], keys: &HashSet<&str>, added: bool) -> Vec<Self> {
        items
            .iter()
            .enumerate()
            .filter(|(_, item)| library_item(item) && keys.contains(item_key(item)))
            .map(|(i, _)| Self::for_item(items, i, added))
            .collect()
    }

    fn for_item(items: &[Value], at: usize, added: bool) -> Self {
        Self {
            key: item_key(&items[at]).into(),
            added,
            at,
            after: at.checked_sub(1).map(|i| item_key(&items[i]).into()),
            before: items.get(at + 1).map(|i| item_key(i).into()),
        }
    }

    fn at(keys: &[&str], at: usize, added: bool) -> Self {
        Self {
            key: keys[at].into(),
            added,
            at,
            after: at.checked_sub(1).map(|i| keys[i].into()),
            before: keys.get(at + 1).map(|&key| key.into()),
        }
    }

    fn index(&self, items: &[Value]) -> usize {
        if (self.after.is_some()
            && self
                .at
                .checked_sub(1)
                .and_then(|i| items.get(i))
                .map(item_key)
                == self.after.as_deref())
            || (self.at == 0 && items.first().map(item_key) == self.before.as_deref())
        {
            return self.at;
        }
        self.after
            .as_deref()
            .and_then(|key| items.iter().position(|i| item_key(i) == key).map(|i| i + 1))
            .or_else(|| {
                self.before
                    .as_deref()
                    .and_then(|key| items.iter().position(|i| item_key(i) == key))
            })
            .unwrap_or_else(|| self.at.min(items.len()))
    }
}

impl ListDelta {
    fn swap(key: String, first: String, second: String) -> Self {
        Self {
            key,
            placed: Vec::new(),
            order: Some((vec![first.clone(), second.clone()], vec![second, first])),
        }
    }

    fn reorder(key: String, mut before: Vec<Placement>, lib: &Library) -> Option<Self> {
        let items = history_items(lib, &key)?;
        let keys = before.iter().map(|p| p.key.as_str()).collect();
        let after = Placement::selected(items, &keys, true);
        if before.iter().map(|p| p.at).eq(after.iter().map(|p| p.at)) {
            return None;
        }
        before.extend(after);
        Some(Self {
            key,
            placed: before,
            order: None,
        })
    }

    fn between(capture: ListCapture, after: &[&str]) -> Option<Self> {
        if capture
            .order
            .iter()
            .map(String::as_str)
            .eq(after.iter().copied())
        {
            return None;
        }
        let before: Vec<_> = capture.order.iter().map(String::as_str).collect();
        let old_keys: HashSet<_> = before.iter().copied().collect();
        let new_keys: HashSet<_> = after.iter().copied().collect();
        let mut placed = Vec::new();
        for (keys, other, added) in [
            (before.as_slice(), &new_keys, false),
            (after, &old_keys, true),
        ] {
            placed.extend(
                keys.iter()
                    .enumerate()
                    .filter(|(_, key)| !other.contains(*key))
                    .map(|(i, _)| Placement::at(keys, i, added)),
            );
        }
        let old_common = || before.iter().copied().filter(|key| new_keys.contains(key));
        let new_common = || after.iter().copied().filter(|key| old_keys.contains(key));
        let order = (!old_common().eq(new_common())).then(|| {
            (
                old_common().map(str::to_owned).collect(),
                new_common().map(str::to_owned).collect(),
            )
        });
        Some(Self {
            key: capture.key,
            placed,
            order,
        })
    }

    fn weight(&self) -> usize {
        3 * self.placed.len()
            + self
                .order
                .as_ref()
                .map_or(0, |(before, after)| before.len() + after.len())
    }
}

// Only rearrange slots occupied by tracks this edit reordered. Entries from a
// different, still-running import remain in their current slots.
fn restore_order(items: &mut [Value], order: &[String]) {
    let ranks: HashMap<_, _> = order
        .iter()
        .enumerate()
        .map(|(i, key)| (key.as_str(), i))
        .collect();
    let mut values = Vec::new();
    let mut slots = Vec::new();
    for (i, item) in items.iter_mut().enumerate() {
        if let Some(&rank) = ranks.get(item_key(item)) {
            values.push((rank, item.take()));
            slots.push(i);
        }
    }
    values.sort_unstable_by_key(|(rank, _)| *rank);
    for (i, (_, item)) in slots.into_iter().zip(values) {
        items[i] = item;
    }
}

impl Controller {
    pub(super) fn capture_kodi_add(&self) -> Capture {
        Capture {
            label: "Add to list",
            selection: Some(Selection::capture(self)),
            kind: Captured::Structure(StructureCapture {
                inserted_into: Some(self.lib.active_playlist.clone()),
                ..StructureCapture::default()
            }),
        }
    }

    pub(super) fn capture_kodi_swap(&self, first: String, second: String) -> Capture {
        Capture {
            label: "Reorder clips",
            selection: None,
            kind: Captured::Swap(ListDelta::swap(
                self.lib.active_playlist.clone(),
                first,
                second,
            )),
        }
    }

    pub(super) fn capture_kodi_open(&self, playlist: &str, shuffle: bool) -> Capture {
        let lib = &self.lib;
        let mut structure = StructureCapture {
            options: Some((playlist.into(), Options::read(lib, playlist))),
            cursor: Cursor::capture(lib, playlist),
            transport: true,
            ..StructureCapture::default()
        };
        if shuffle {
            structure.list(lib, playlist, Copies::None);
        }
        Capture {
            label: "Play playlist",
            selection: Some(Selection::capture(self)),
            kind: Captured::Structure(structure),
        }
    }

    pub(super) fn recordable(&self, command: &Value) -> Option<Capture> {
        let op = text(command, "op");
        let lib = &self.lib;
        let key = text(command, "key");
        let playlist = lib.playlist_key(text(command, "playlist"));
        let mut selection = None;
        let (label, kind) = match op {
            "settings" => {
                let patch = command["patch"].as_object()?;
                let label = if patch.len() == 1 && patch.contains_key("volume") {
                    "Volume"
                } else {
                    "Settings"
                };
                (
                    label,
                    Captured::Settings {
                        fields: patch
                            .keys()
                            .map(|key| (key.clone(), lib.settings.get(key).cloned()))
                            .collect(),
                        last_volume: patch.contains_key("volume").then_some(self.last_volume),
                    },
                )
            }
            "seek" | "undo_skip" | "previous" | "next" | "playlist_play" | "play" => {
                if op == "play" && command["restart"] != true && key.is_empty() {
                    return None;
                }
                if op != "playlist_play"
                    && self
                        .current()
                        .is_some_and(|item| item["presentation_music"] == true)
                {
                    return None;
                }
                selection = Some(Selection::capture(self));
                let options_list = if op == "playlist_play" {
                    playlist
                } else {
                    &lib.active_playlist
                };
                let wrap = op == "next"
                    && lib.playback.get(options_list).is_some_and(|p| {
                        p.repeat == "all"
                            && p.can_repeat()
                            && lib.queue[lib.index().map_or(0, |i| i + 1)..]
                                .iter()
                                .all(media::unavailable)
                    });
                let resets_repeats = matches!(op, "next" | "playlist_play" | "play" | "previous")
                    && lib.playback.get(options_list).is_some_and(|p| {
                        p.repeats != 0 && (p.repeat == "one" || op == "playlist_play")
                    });
                let capture = if wrap || resets_repeats {
                    let mut structure = StructureCapture {
                        options: Some((options_list.into(), Options::read(lib, options_list))),
                        transport: true,
                        ..StructureCapture::default()
                    };
                    if wrap && lib.playback.get(options_list).is_some_and(|p| p.reshuffle) {
                        structure.list(lib, options_list, Copies::None);
                    }
                    Captured::Structure(structure)
                } else {
                    Captured::Transport
                };
                (
                    match op {
                        "previous" => "Previous",
                        "next" => "Next",
                        "playlist_play" => "Play playlist",
                        "play" if command["restart"] != true => "Play clip",
                        "play" => "Restart clip",
                        _ => "Seek",
                    },
                    capture,
                )
            }
            "move" => {
                let items = history_items(lib, playlist)?;
                let keys = super::queue::move_keys(command).ok()?;
                (
                    "Reorder clips",
                    Captured::Reorder {
                        playlist: playlist.into(),
                        before: Placement::selected(items, &keys, false),
                    },
                )
            }
            "stream_edit" => (
                "Edit live stream",
                Captured::Stream {
                    key: key.into(),
                    before: self.stream_details(key).ok()?,
                },
            ),
            "playlist_rename" => (
                "Rename playlist",
                Captured::Rename {
                    playlist: key.into(),
                    name: saved(lib, key)?.name.clone(),
                },
            ),
            "playlist_options" => (
                "Playlist options",
                Captured::Options {
                    playlist: playlist.into(),
                    before: Options::read(lib, playlist),
                },
            ),
            "reset_position" => {
                let item = history_items(lib, playlist)?
                    .iter()
                    .find(|item| item_key(item) == key)?;
                let before = item["resume"].as_f64()?;
                if before == number(item, "start") {
                    return None;
                }
                (
                    "Reset clip position",
                    Captured::ResumeReset(ResumeReset {
                        selector: playlist.into(),
                        key: key.into(),
                        before,
                    }),
                )
            }
            "reset_plays" => {
                let before = history_items(lib, playlist)?
                    .iter()
                    .filter_map(|item| {
                        let plays = item["plays"].as_u64().unwrap_or_default();
                        let item_key = item_key(item);
                        (plays != 0 && (key.is_empty() || item_key == key))
                            .then(|| (item_key.into(), plays))
                    })
                    .collect();
                (
                    "Reset play counts",
                    Captured::Counts {
                        playlist: playlist.into(),
                        before,
                    },
                )
            }
            _ => {
                let mut structure = StructureCapture::default();
                let label = match op {
                    "add" | "immich_video" => {
                        let target = if op == "add" {
                            destination(lib, command["target"].as_str().unwrap_or("queue"))
                        } else {
                            playlist
                        };
                        structure.inserted_into = Some(target.into());
                        structure.cursor = Cursor::capture(lib, target);
                        "Add to list"
                    }
                    "playlist_create" | "playlist_duplicate" | "playlist_import" | "import" => {
                        if op == "import" && command["confirm"] != true {
                            return None;
                        }
                        structure.created_after = Some(lib.playlists.len());
                        match op {
                            "playlist_create" => "Create playlist",
                            "playlist_duplicate" => "Duplicate playlist",
                            _ => "Import playlist",
                        }
                    }
                    "playlist_delete" => {
                        structure.delete(lib, key)?;
                        "Delete playlist"
                    }
                    "playlist_enqueue" => {
                        let replace = command["replace"] == true;
                        structure.list(
                            lib,
                            &lib.active_playlist,
                            if replace { Copies::All } else { Copies::None },
                        );
                        if replace {
                            structure.options = Some((
                                lib.active_playlist.clone(),
                                Options::read(lib, &lib.active_playlist),
                            ));
                            "Replace queue"
                        } else {
                            "Add playlist to queue"
                        }
                    }
                    "copy" => {
                        let target = destination(lib, text(command, "target"));
                        structure.list(lib, target, Copies::None);
                        if command["move"] == true && playlist != target {
                            structure.list(lib, playlist, Copies::None);
                            structure.cursor = Cursor::capture(lib, playlist);
                            "Move clips"
                        } else {
                            "Copy clips"
                        }
                    }
                    "remove" => {
                        structure.list(lib, playlist, Copies::One(key));
                        structure.cursor = Cursor::capture(lib, playlist);
                        "Remove clip"
                    }
                    "remove_many" => {
                        let keys = command["keys"]
                            .as_array()?
                            .iter()
                            .filter_map(Value::as_str)
                            .collect();
                        structure.list(lib, playlist, Copies::Selected(keys));
                        structure.cursor = Cursor::capture(lib, playlist);
                        "Remove clips"
                    }
                    "clear" => {
                        structure.list(lib, playlist, Copies::All);
                        if playlist == lib.active_playlist {
                            structure.options =
                                Some((playlist.into(), Options::read(lib, playlist)));
                        } else {
                            structure.cursor = Cursor::capture(lib, playlist);
                        }
                        "Clear playlist"
                    }
                    "shuffle" => {
                        structure.list(lib, playlist, Copies::None);
                        structure.options = Some((playlist.into(), Options::read(lib, playlist)));
                        "Shuffle list"
                    }
                    _ => return None,
                };
                let selected = Selection::capture(self);
                structure.remember(&selected);
                selection = Some(selected);
                (label, Captured::Structure(structure))
            }
        };
        Some(Capture {
            label,
            selection,
            kind,
        })
    }

    pub(super) fn finish_history(
        &mut self,
        before: Option<Capture>,
        client: &str,
        result: &Value,
    ) -> Option<String> {
        let Capture {
            label,
            selection,
            kind,
        } = before?;
        let mut imports = Vec::new();
        let mut selection_change = None;
        let change = match kind {
            Captured::Structure(mut before) => {
                let single = result["key"].as_str();
                let is_import = result["list"] == true;
                imports.extend(
                    single
                        .filter(|_| is_import)
                        .into_iter()
                        .chain(result_keys(result, "import_keys"))
                        .filter(|key| !self.history.owns_import(key))
                        .map(str::to_owned),
                );
                let deliberate = before.transport;
                let inserted_into = before.inserted_into.take();
                let mut change = before.finish(&self.lib);
                let cleared = change.removed_import_lists(Side::After);
                if !cleared.is_empty() {
                    change.undo_imports =
                        Import::park(&mut self.imports, &HashSet::new(), &cleared);
                }
                if let Some(playlist) = inserted_into
                    && let Some(items) = history_items(&self.lib, &playlist)
                {
                    for key in single
                        .filter(|_| !is_import)
                        .into_iter()
                        .chain(result_keys(result, "added_keys"))
                    {
                        if let Some(at) = items.iter().position(|item| item_key(item) == key) {
                            change.record_added_clip(&playlist, items, at);
                        }
                    }
                }
                let before = selection?;
                let after = Selection::capture(self);
                let switched = !before.same_clip(&after);
                let transport_changed =
                    deliberate && (before.wanted != after.wanted || before.paused != after.paused);
                if change.empty() && imports.is_empty() && !deliberate && !switched {
                    return None;
                }
                if switched || !imports.is_empty() || deliberate {
                    selection_change = Some(SelectionChange {
                        states: (before, after),
                        deliberate,
                    });
                }
                if deliberate && change.empty() && !switched && !transport_changed {
                    if self.current().is_some_and(library::live) {
                        return None;
                    }
                    let (before, after) = selection_change.take()?.states;
                    Change::Seek {
                        playlist: before.playlist,
                        key: before.key?,
                        positions: different(before.position, after.position)?,
                    }
                } else if (switched || transport_changed) && change.empty() && imports.is_empty() {
                    Change::Transport
                } else {
                    Change::Structure(change)
                }
            }
            Captured::Reorder { playlist, before } => {
                let delta = ListDelta::reorder(playlist, before, &self.lib)?;
                Change::Structure(Structure {
                    lists: vec![delta],
                    ..Structure::default()
                })
            }
            Captured::Swap(delta) => Change::Structure(Structure {
                lists: vec![delta],
                ..Structure::default()
            }),
            Captured::Stream { key, before } => {
                let after = self.stream_details(&key).ok()?;
                Change::Stream {
                    key,
                    details: different(before, after)?,
                }
            }
            Captured::Rename { playlist, name } => {
                let after = saved(&self.lib, &playlist)?.name.clone();
                Change::Rename {
                    playlist,
                    names: different(name, after)?,
                }
            }
            Captured::Options { playlist, before } => {
                Change::Options(OptionChange::finish(playlist, before, &self.lib)?)
            }
            Captured::Counts { playlist, before } => {
                if before.is_empty() {
                    return None;
                }
                Change::Counts {
                    playlist,
                    counts: before,
                }
            }
            Captured::Settings {
                fields,
                last_volume,
            } => {
                let fields: Vec<_> = fields
                    .into_iter()
                    .filter_map(|(key, before)| {
                        let after = self.lib.settings.get(&key).cloned();
                        Some((key, different(before, after)?))
                    })
                    .collect();
                if fields.is_empty() {
                    return None;
                }
                Change::Settings {
                    fields,
                    last_volume: last_volume.and_then(|before| different(before, self.last_volume)),
                }
            }
            Captured::ResumeReset(change) => Change::ResumeReset(change),
            Captured::Transport => {
                let before = selection?;
                let after = Selection::capture(self);
                if before.same_clip(&after) {
                    if (before.position - after.position).abs() < 0.001 {
                        return None;
                    }
                    Change::Seek {
                        playlist: before.playlist,
                        key: before.key?,
                        positions: (before.position, after.position),
                    }
                } else {
                    selection_change = Some(SelectionChange {
                        states: (before, after),
                        deliberate: true,
                    });
                    Change::Transport
                }
            }
        };
        Some(
            self.history.record(Action {
                change_id: library::key(),
                label: if !imports.is_empty() && label == "Add to list" {
                    "Import clips"
                } else {
                    label
                },
                client: if client.is_empty() {
                    "TV remote"
                } else {
                    client
                }
                .to_owned(),
                at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                change,
                selection: selection_change,
                imports,
            }),
        )
    }

    pub(super) fn history_import_playback(&self, playlist: &str) -> ImportPlayback {
        ImportPlayback {
            selection: Selection::capture(self),
            cursor: Cursor::capture(&self.lib, playlist),
        }
    }

    pub(super) fn history_import_item(
        &mut self,
        job: &str,
        playlist: &str,
        key: &str,
        before: Option<ImportPlayback>,
        (previous, successor): (Option<String>, Option<String>),
    ) {
        let Some(items) = history_items(&self.lib, playlist) else {
            return;
        };
        let Some(at) = items.iter().position(|item| item_key(item) == key) else {
            return;
        };
        let autoplay = before.and_then(|before| {
            (self.lib.current.as_deref() == Some(key) && self.lib.active_playlist == playlist).then(
                || {
                    let cursor = before.cursor.and_then(|(playlist, before)| {
                        let after = Cursor::read(&self.lib, &playlist);
                        Some((playlist, different(before, after)?))
                    });
                    (before.selection, Selection::capture(self), cursor)
                },
            )
        });
        let Some(index) = self
            .history
            .undo
            .iter()
            .rposition(|action| action.owns_import(job))
        else {
            return;
        };
        let action = &mut self.history.undo[index];
        let Change::Structure(change) = &mut action.change else {
            return;
        };
        if let Some((before, after, cursor)) = autoplay {
            action.selection = Some(SelectionChange {
                states: (before, after),
                deliberate: false,
            });
            change.cursor = cursor;
        }
        // Undo parks a newly created playlist as a whole, including its import.
        if !change
            .playlists
            .iter()
            .any(|p| p.added && p.key == playlist)
        {
            change.record_added_clip(playlist, items, at);
        }
        // An import can materialize before a clip already in its own batch or
        // in a later edit (even an undone one). Preserve that order on replay.
        let actual = items.get(at + 1).map(item_key);
        let reserved = successor.as_deref().filter(|&key| Some(key) != actual);
        if actual.is_some() || reserved.is_some() {
            for later in self
                .history
                .undo
                .iter_mut()
                .skip(index)
                .chain(&mut self.history.redo)
            {
                if let Change::Structure(change) = &mut later.change {
                    for successor in [actual, reserved].into_iter().flatten() {
                        change.insert_before_placement(
                            playlist,
                            successor,
                            previous.as_deref(),
                            key,
                        );
                    }
                }
            }
        }
        self.history.trim();
    }
}

// Simulate membership and names, not metadata or playback. This preflights a
// multi-step request before any state is changed, including when a background
// import has filled space freed by an earlier removal.
struct Membership<'a> {
    lists: HashMap<&'a str, (&'a str, HashSet<&'a str>)>,
}

impl<'a> Membership<'a> {
    fn new(lib: &'a Library) -> Self {
        let lists = lib
            .playlists
            .iter()
            .map(|list| {
                let clips = lib.saved_items(list).iter().map(item_key).collect();
                (list.key.as_str(), (list.name.as_str(), clips))
            })
            .collect();
        Self { lists }
    }

    fn validate(&mut self, change: &'a Change, side: Side, photos: &Photos) -> Result<()> {
        match change {
            Change::Rename { playlist, names } => {
                self.lists
                    .get_mut(playlist.as_str())
                    .context("Playlist no longer exists")?
                    .0 = side.get(names);
            }
            Change::Structure(change) => {
                for p in &change.playlists {
                    if !side.restoring(p.added) {
                        self.lists.remove(p.key.as_str());
                    }
                }
                for p in &change.playlists {
                    if side.restoring(p.added) {
                        let parked = p.parked.as_ref().context("Playlist no longer available")?;
                        let items = parked
                            .list
                            .items
                            .iter()
                            .filter(|item| media_permitted(item, photos))
                            .map(item_key);
                        self.lists
                            .insert(&p.key, (&parked.list.name, items.collect()));
                    }
                }
                let mut moving = HashSet::new();
                for list in &change.lists {
                    if list.placed.is_empty() {
                        continue;
                    }
                    let (_, items) = self
                        .lists
                        .get_mut(list.key.as_str())
                        .context("Playlist no longer exists")?;
                    for p in &list.placed {
                        if !side.restoring(p.added) && items.remove(p.key.as_str()) {
                            moving.insert(p.key.as_str());
                        }
                    }
                }
                for list in &change.lists {
                    if list.placed.is_empty() {
                        continue;
                    }
                    let (_, items) = self.lists.get_mut(list.key.as_str()).unwrap();
                    for p in &list.placed {
                        if side.restoring(p.added)
                            && (moving.contains(p.key.as_str())
                                || change
                                    .parked
                                    .get(&p.key)
                                    .is_some_and(|item| media_permitted(item, photos)))
                        {
                            items.insert(&p.key);
                        }
                    }
                }
            }
            _ => return Ok(()),
        }
        ensure!(
            !self.lists.is_empty()
                && self.lists.len() <= library::MAX_PLAYLISTS
                && self
                    .lists
                    .values()
                    .map(|(_, keys)| keys.len())
                    .sum::<usize>()
                    <= LIMIT,
            "Library is full. Free space before restoring this change."
        );
        let mut names = HashSet::with_capacity(self.lists.len());
        ensure!(
            self.lists.values().all(|(name, _)| names.insert(*name)),
            "A playlist name needed by this change is now in use."
        );
        Ok(())
    }
}

impl Change {
    fn affects_membership(&self) -> bool {
        match self {
            Self::Structure(change) => {
                !change.playlists.is_empty()
                    || change.lists.iter().any(|list| !list.placed.is_empty())
            }
            Self::Rename { .. } => true,
            _ => false,
        }
    }
}

impl Structure {
    fn removed_import_lists(&self, side: Side) -> HashSet<&str> {
        self.playlists
            .iter()
            .filter(|p| !side.restoring(p.added))
            .map(|p| p.key.as_str())
            .collect()
    }

    fn removes(&self, playlist: &str, side: Side) -> bool {
        self.playlists
            .iter()
            .any(|p| p.key == playlist && !side.restoring(p.added))
    }

    fn detaches(&self, playlist: &str, key: &str, side: Side) -> bool {
        self.removes(playlist, side)
            || self.lists.iter().any(|list| {
                list.key == playlist
                    && list
                        .placed
                        .iter()
                        .any(|p| p.key == key && !side.restoring(p.added))
                    && !list
                        .placed
                        .iter()
                        .any(|p| p.key == key && side.restoring(p.added))
            })
    }

    fn apply(&mut self, lib: &mut Library, photos: &Photos, side: Side) -> Result<()> {
        for p in &mut self.playlists {
            if side.restoring(p.added) {
                let SavedList {
                    at,
                    mut list,
                    playback,
                } = p.parked.take().context("Playlist no longer available")?;
                list.items.retain(|item| media_permitted(item, photos));
                if let Some(mut playback) = playback {
                    if playback
                        .current
                        .as_ref()
                        .is_some_and(|key| !list.items.iter().any(|item| item_key(item) == key))
                    {
                        playback.current = None;
                        playback.repeats = 0;
                    }
                    lib.playback.insert(p.key.clone(), playback);
                }
                lib.playlists.insert(at.min(lib.playlists.len()), list);
            }
        }
        if self.removes(&lib.active_playlist, side) {
            let replacement = lib
                .playlists
                .iter()
                .find(|list| !self.removes(&list.key, side))
                .context("No replacement playlist")?
                .key
                .clone();
            lib.switch_playlist(&replacement)?;
        }
        for p in self.playlists.iter_mut().rev() {
            if !side.restoring(p.added)
                && let Some(at) = lib.playlists.iter().position(|list| list.key == p.key)
            {
                p.parked = Some(SavedList {
                    at,
                    list: lib.playlists.remove(at),
                    playback: lib.playback.remove(&p.key),
                });
            }
        }

        // Detach across all affected lists first. A transfer uses the live
        // value (not a snapshot), so metadata, play count, and resume go with it.
        for list in &self.lists {
            let removed: HashSet<_> = list
                .placed
                .iter()
                .filter(|p| !side.restoring(p.added))
                .map(|p| p.key.as_str())
                .collect();
            if !removed.is_empty() {
                let items =
                    history_items_mut(lib, &list.key).context("Playlist no longer exists")?;
                self.parked.extend(
                    items
                        .extract_if(.., |item| removed.contains(item_key(item)))
                        .filter(|item| media_permitted(item, photos))
                        .map(|item| (item_key(&item).into(), item)),
                );
            }
        }
        for list in &self.lists {
            let items = history_items_mut(lib, &list.key).context("Playlist no longer exists")?;
            if let Some(order) = &list.order {
                restore_order(items, side.get(order));
            }
            for p in &list.placed {
                if side.restoring(p.added)
                    && let Some(item) = self.parked.remove(&p.key)
                    && media_permitted(&item, photos)
                {
                    let index = p.index(items);
                    items.insert(index, item);
                }
            }
            if list.placed.iter().any(|p| !side.restoring(p.added)) {
                lib.clear_missing_cursor(&list.key)?;
            }
        }
        if let Some(options) = &self.options {
            options.apply(lib, side);
        }
        Ok(())
    }

    fn restore_cursor(&self, lib: &mut Library, side: Side) {
        let Some((playlist, cursors)) = &self.cursor else {
            return;
        };
        let cursor = side.get(cursors);
        if *playlist == lib.active_playlist {
            if lib.current == cursor.key
                && let Some(state) = lib.playback.get_mut(playlist)
            {
                state.repeats = cursor.repeats;
            }
            return;
        }
        let Some(items) = history_items(lib, playlist) else {
            return;
        };
        let outgoing = if side == Side::Before {
            &cursors.1
        } else {
            &cursors.0
        };
        let live = lib
            .playback
            .get(playlist)
            .and_then(|state| state.current.as_ref());
        if live.is_some() && live != outgoing.key.as_ref() {
            return;
        }
        let key = cursor
            .key
            .as_ref()
            .filter(|key| items.iter().any(|item| item_key(item) == key.as_str()));
        let repeats = if key.is_some() { cursor.repeats } else { 0 };
        let state = lib.playback.entry(playlist.clone()).or_default();
        state.current = key.cloned();
        state.repeats = repeats;
    }
}

impl Controller {
    pub(super) async fn apply_history(&mut self, command: &Value) -> Result<()> {
        ensure!(
            text(command, "token") == self.history.token,
            "History has changed. Refresh and try again."
        );
        let side = if command["op"] == "undo" {
            Side::Before
        } else {
            Side::After
        };
        let stack = if side == Side::Before {
            &self.history.undo
        } else {
            &self.history.redo
        };
        let steps = if command["steps"].is_null() {
            1
        } else {
            command["steps"]
                .as_u64()
                .context("Invalid number of history steps")?
        };
        ensure!(
            steps > 0 && steps <= stack.len() as u64,
            "Not enough history steps"
        );
        let steps = steps as usize;
        let batch = stack.iter().rev().take(steps);
        if batch
            .clone()
            .any(|action| action.change.affects_membership())
        {
            let mut model = Membership::new(&self.lib);
            for action in batch {
                model.validate(&action.change, side, &self.options.photos)?;
            }
        }

        self.history.invalidate();
        for _ in 0..steps {
            let mut action = if side == Side::Before {
                self.history.undo.pop_back().unwrap()
            } else {
                self.history.redo.pop_back().unwrap()
            };
            let applied = self.replay_history(&mut action, side).await;
            // A transport failure can occur after the library or player state
            // was changed. Do not retry the same mutation on a second undo.
            if side == Side::Before {
                self.history.redo.push_back(action);
            } else {
                self.history.undo.push_back(action);
            }
            if applied.is_err() {
                self.history.trim();
                return applied;
            }
        }
        self.history.trim();
        Ok(())
    }

    async fn replay_history(&mut self, action: &mut Action, side: Side) -> Result<()> {
        match &mut action.change {
            Change::Structure(change) => {
                let detached = change.removes(&self.lib.active_playlist, side);
                if detached {
                    self.prepare_playlist_detach().await?;
                }
                let live = Selection::capture(self);
                let old_index = self.lib.index();
                if !detached
                    && live
                        .key
                        .as_ref()
                        .is_some_and(|key| change.detaches(&live.playlist, key, side))
                {
                    self.remember_position();
                }

                let jobs = if side == Side::Before {
                    action.imports.iter().map(String::as_str).collect()
                } else {
                    HashSet::new()
                };
                let lists = change.removed_import_lists(side);
                let parked = Import::park(&mut self.imports, &jobs, &lists);
                let resumed = if side == Side::Before {
                    change.redo_imports = parked;
                    std::mem::take(&mut change.undo_imports)
                } else {
                    change.undo_imports = parked;
                    std::mem::take(&mut change.redo_imports)
                };
                change.apply(&mut self.lib, &self.options.photos, side)?;
                Import::restore(&mut self.imports, resumed);
                if detached {
                    self.finish_playlist_detach();
                }
                let result = self
                    .restore_history_structure(
                        action.selection.as_ref(),
                        side,
                        &live,
                        old_index,
                        detached,
                    )
                    .await;
                change.restore_cursor(&mut self.lib, side);
                // Restoring playback can reset repeat-one when it selects a
                // different clip. Restore the recorded counter after transport.
                if let Some(options) = &change.options
                    && let Some(repeats) = &options.repeats
                    && let Some(playback) = self.lib.playback.get_mut(&options.playlist)
                {
                    playback.repeats = *side.get(repeats);
                }
                self.structural();
                result?;
            }
            Change::Stream { key, details } => {
                self.edit_stream(key, side.get(details)).await?;
            }
            Change::Rename { playlist, names } => {
                self.lib.list(playlist)?.name.clone_from(side.get(names));
                self.structural();
            }
            Change::Options(change) => {
                change.apply(&mut self.lib, side);
                self.structural();
            }
            Change::Counts { playlist, counts } => {
                if let Some(items) = history_items_mut(&mut self.lib, playlist) {
                    let counts: HashMap<_, _> = counts
                        .iter()
                        .map(|(key, count)| (key.as_str(), *count))
                        .collect();
                    for item in items {
                        if let Some(&removed) = counts.get(item_key(item)) {
                            let plays = item["plays"].as_u64().unwrap_or_default();
                            item["plays"] = json!(if side == Side::Before {
                                plays.saturating_add(removed)
                            } else {
                                plays.saturating_sub(removed)
                            });
                        }
                    }
                    self.dirty_lib = true;
                }
            }
            Change::Settings {
                fields,
                last_volume,
            } => {
                let mut patch = Map::new();
                let mut defaults = None;
                for (key, values) in fields.iter() {
                    let value = side.get(values).clone().or_else(|| {
                        let defaults = defaults.get_or_insert_with(library::defaults);
                        defaults.get(key).cloned()
                    });
                    if let Some(value) = value {
                        patch.insert(key.clone(), value);
                    }
                }
                if !patch.is_empty() {
                    self.settings(&Value::Object(patch)).await?;
                }
                if let Some(settings) = self.lib.settings.as_object_mut() {
                    for (key, values) in fields.iter() {
                        if side.get(values).is_none() {
                            settings.remove(key);
                        }
                    }
                }
                if let Some(last_volume) = last_volume {
                    self.last_volume = *side.get(last_volume);
                }
                self.dirty_lib = true;
            }
            Change::Seek {
                playlist,
                key,
                positions,
            } => {
                let position = *side.get(positions);
                if self.lib.active_playlist == *playlist
                    && self.lib.current.as_deref() == Some(key.as_str())
                {
                    self.seek_to(position, true).await?;
                } else if let Some(item) = history_items_mut(&mut self.lib, playlist)
                    .and_then(|items| items.iter_mut().find(|item| item_key(item) == key))
                {
                    self.dirty_lib |= set_resume(item, position);
                }
            }
            Change::ResumeReset(change) => {
                self.dirty_lib |= change.replay(&mut self.lib, side);
            }
            Change::Transport => {
                if let Some(change) = &action.selection {
                    self.restore_history_transport(side.get(&change.states))
                        .await?;
                    self.structural();
                }
            }
        }
        Ok(())
    }

    fn history_selection_available(&self, target: &Selection) -> bool {
        history_items(&self.lib, &target.playlist).is_some_and(|items| {
            target.key.as_ref().is_none_or(|key| {
                items.iter().any(|item| {
                    item_key(item) == key
                        && !media::unavailable(item)
                        && media_permitted(item, &self.options.photos)
                })
            })
        })
    }

    async fn restore_history_structure(
        &mut self,
        selection: Option<&SelectionChange>,
        side: Side,
        live: &Selection,
        old_index: Option<usize>,
        detached: bool,
    ) -> Result<()> {
        if let Some(selection) = selection.filter(|selection| selection.deliberate) {
            return self
                .restore_history_transport(side.get(&selection.states))
                .await;
        }
        if let Some(selection) = selection {
            let target = side.get(&selection.states);
            let outgoing = if side == Side::Before {
                &selection.states.1
            } else {
                &selection.states.0
            };
            if (live.same_clip(outgoing) || detached) && (!target.same_clip(outgoing) || detached) {
                if self.history_selection_available(target) {
                    return self.restore_history_selection(target).await;
                }
                if target.playlist != self.lib.active_playlist
                    && history_items(&self.lib, &target.playlist).is_some()
                {
                    return self.restore_history_transport(target).await;
                }
            }
        }
        if detached || self.lib.index().is_some() {
            return Ok(());
        }
        if live.key.is_some() {
            let items = &self.lib.queue;
            let at = old_index.unwrap_or_default().min(items.len());
            let replacement = self
                .lib
                .playback
                .get(&self.lib.active_playlist)
                .and_then(|p| p.current.as_deref())
                .and_then(|key| {
                    items
                        .iter()
                        .find(|item| item_key(item) == key && !media::unavailable(item))
                })
                .or_else(|| {
                    live.wanted
                        .then(|| {
                            items[at..]
                                .iter()
                                .chain(items[..at].iter().rev())
                                .find(|item| !media::unavailable(item))
                        })
                        .flatten()
                });
            if let Some(item) = replacement {
                let target = Selection {
                    playlist: self.lib.active_playlist.clone(),
                    key: Some(item_key(item).into()),
                    position: resume(item),
                    wanted: live.wanted,
                    paused: live.paused,
                    direct_video: false,
                };
                return self.restore_history_selection(&target).await;
            }
            self.select_none().await?;
        }
        Ok(())
    }

    async fn restore_history_transport(&mut self, target: &Selection) -> Result<()> {
        if self.history_selection_available(target) {
            return self.restore_history_selection(target).await;
        }
        // A transient soundtrack or a revoked video can disappear without a
        // history action. Switch back to the requested list without reviving it.
        if self.lib.active_playlist != target.playlist
            && let Some(items) = history_items(&self.lib, &target.playlist)
        {
            let saved = self
                .lib
                .playback
                .get(&target.playlist)
                .and_then(|p| p.current.as_deref());
            let item = items.iter().find(|item| {
                Some(item_key(item)) == saved
                    && !media::unavailable(item)
                    && media_permitted(item, &self.options.photos)
            });
            let fallback = Selection {
                playlist: target.playlist.clone(),
                key: item.map(|item| item_key(item).into()),
                position: item.map_or(0., resume),
                wanted: false,
                paused: true,
                direct_video: false,
            };
            self.restore_history_selection(&fallback).await?;
        }
        Ok(())
    }

    async fn restore_history_selection(&mut self, target: &Selection) -> Result<()> {
        if self.lib.active_playlist != target.playlist {
            if self.soundtrack.has_playlist() {
                self.stop_slides().await?;
            }
            self.remember_position();
            self.lib.switch_playlist(&target.playlist)?;
            self.lib.current = None;
        }
        if let Some(key) = &target.key
            && target.wanted
        {
            if self.lib.current.as_ref() == Some(key) && self.phase.wants_media() {
                if !self.current().is_some_and(library::live)
                    && (self.position() - target.position).abs() >= 0.001
                {
                    self.seek_to(target.position, true).await?;
                }
                if self.paused != target.paused {
                    self.set_paused(target.paused).await?;
                }
            } else {
                if target.direct_video {
                    self.direct_video = Some(key.clone());
                }
                self.select(key.clone(), Some(target.position), target.paused)
                    .await?;
            }
        } else {
            self.remember_position();
            self.select_none().await?;
            self.direct_video = if target.direct_video {
                target.key.clone()
            } else {
                None
            };
            if target.key.is_some() {
                self.lib.current.clone_from(&target.key);
                self.passive(Phase::Selected, Status::Paused, target.position);
            }
        }
        self.lib
            .active_playback_mut()
            .current
            .clone_from(&target.key);
        Ok(())
    }

    pub(super) fn prune_history_photos(&mut self) {
        let photos = &self.options.photos;
        let mut revoked: HashSet<String> = self
            .lib
            .all_items()
            .filter(|item| !media_permitted(item, photos))
            .map(|item| item_key(item).into())
            .collect();
        for action in self.history.undo.iter_mut().chain(&mut self.history.redo) {
            if let Change::Structure(change) = &mut action.change {
                change.prune_photos(photos, &mut revoked);
            }
        }
        if revoked.is_empty() {
            return;
        }
        for stack in [&mut self.history.undo, &mut self.history.redo] {
            stack.retain_mut(|action| match &mut action.change {
                Change::Structure(change) => {
                    for list in &mut change.lists {
                        list.placed.retain(|p| !revoked.contains(&p.key));
                        if let Some((before, after)) = &mut list.order {
                            before.retain(|key| !revoked.contains(key));
                            after.retain(|key| !revoked.contains(key));
                            if before == after {
                                list.order = None;
                            }
                        }
                    }
                    change
                        .lists
                        .retain(|list| !list.placed.is_empty() || list.order.is_some());
                    !change.empty() || !action.imports.is_empty()
                }
                Change::Seek { key, .. } | Change::ResumeReset(ResumeReset { key, .. }) => {
                    !revoked.contains(key)
                }
                Change::Counts { counts, .. } => {
                    counts.retain(|(key, _)| !revoked.contains(key));
                    !counts.is_empty()
                }
                _ => true,
            });
        }
        self.history.invalidate();
    }
}

impl Structure {
    fn prune_photos(&mut self, photos: &Photos, revoked: &mut HashSet<String>) {
        let mut retain = |item: &Value| {
            let allowed = media_permitted(item, photos);
            if !allowed {
                revoked.insert(item_key(item).into());
            }
            allowed
        };
        self.parked.retain(|_, item| retain(item));
        for p in &mut self.playlists {
            if let Some(parked) = &mut p.parked {
                parked.list.items.retain(&mut retain);
            }
        }
    }
}

fn resume(item: &Value) -> f64 {
    item["resume"]
        .as_f64()
        .unwrap_or_else(|| number(item, "start"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(key: &str) -> Value {
        json!({"key": key, "id": key, "start": 0.0})
    }

    fn keys<'a>(lib: &'a Library, list: &str) -> Vec<&'a str> {
        history_items(lib, list)
            .unwrap()
            .iter()
            .map(item_key)
            .collect()
    }

    #[test]
    fn kodi_batch_add_replays_direct_and_imported_clips_as_one_change() {
        let photos = Photos::default();
        let mut lib = Library {
            queue: ["existing", "first", "last"]
                .into_iter()
                .map(clip)
                .collect(),
            ..Library::default()
        };
        let original = lib.active_playlist.clone();
        let mut added = Structure::default();
        added.record_added_clip(&original, &lib.queue, 1);
        added.record_added_clip(&original, &lib.queue, 2);

        lib.queue.insert(2, clip("from-import"));
        added.record_added_clip(&original, &lib.queue, 2);
        added.insert_before_placement(&original, "last", Some("first"), "from-import");

        added.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &original), ["existing"]);
        added.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(
            keys(&lib, &original),
            ["existing", "first", "from-import", "last"]
        );
    }

    #[test]
    fn kodi_swap_replays_both_positions_without_moving_an_imported_clip() {
        let photos = Photos::default();
        let mut lib = Library {
            queue: ["a", "b", "c", "d"].into_iter().map(clip).collect(),
            ..Library::default()
        };
        let original = lib.active_playlist.clone();
        let mut swap = Structure {
            lists: vec![ListDelta::swap(original.clone(), "a".into(), "d".into())],
            ..Structure::default()
        };
        lib.queue.swap(0, 3);
        lib.queue.insert(2, clip("from-import"));
        swap.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &original), ["a", "b", "from-import", "c", "d"]);
        swap.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(keys(&lib, &original), ["d", "b", "from-import", "c", "a"]);
    }

    #[test]
    fn kodi_open_replays_saved_shuffle_order_with_its_repeat_rules() {
        let photos = Photos::default();
        let mut lib = Library::default();
        let saved = lib
            .add_list("Saved", vec![clip("a"), clip("b"), clip("c")])
            .unwrap();
        lib.playback.entry(saved.clone()).or_default().repeat = "one".into();
        lib.playback.get_mut(&saved).unwrap().repeats = 3;
        let mut capture = StructureCapture {
            options: Some((saved.clone(), Options::read(&lib, &saved))),
            ..StructureCapture::default()
        };
        capture.list(&lib, &saved, Copies::None);
        lib.items(&saved).unwrap().rotate_left(1);
        let playback = lib.playback.get_mut(&saved).unwrap();
        playback.repeat = "all".into();
        playback.repeats = 0;
        let mut open = capture.finish(&lib);
        lib.switch_playlist(&saved).unwrap();

        open.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &saved), ["a", "b", "c"]);
        assert_eq!(lib.playback[&saved].repeat, "one");
        assert_eq!(lib.playback[&saved].repeats, 3);
        open.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(keys(&lib, &saved), ["b", "c", "a"]);
        assert_eq!(lib.playback[&saved].repeat, "all");
        assert_eq!(lib.playback[&saved].repeats, 0);
    }

    #[test]
    fn resume_reset_undo_and_redo_preserve_newer_progress_and_selection() {
        let mut lib = Library::default();
        lib.queue = vec![json!({"key":"a","start":15,"resume":40}), clip("b")].into();
        lib.current = Some("b".into());
        let original = lib.active_playlist.clone();
        let saved = lib.add_list("Saved", vec![clip("c")]).unwrap();
        let change = ResumeReset {
            selector: original.clone(),
            key: "a".into(),
            before: 40.,
        };

        assert!(lib.reset_position(&original, "a").unwrap());
        lib.switch_playlist(&saved).unwrap();
        assert!(change.replay(&mut lib, Side::Before));
        assert_eq!(lib.items_view(&original).unwrap()[0]["resume"], 40.);
        assert_eq!(lib.list_cursor(&original), Some("b"));
        assert!(change.replay(&mut lib, Side::After));
        assert!(
            lib.items_view(&original).unwrap()[0]
                .get("resume")
                .is_none()
        );

        lib.switch_playlist(&original).unwrap();
        lib.current = Some("a".into());
        assert!(!change.replay(&mut lib, Side::Before));
        assert!(lib.queue[0].get("resume").is_none());

        lib.current = Some("b".into());
        lib.queue[0]["resume"] = json!(60);
        assert!(!change.replay(&mut lib, Side::Before));
        assert!(!change.replay(&mut lib, Side::After));
        assert_eq!(lib.queue[0]["resume"], 60);
        assert_eq!(lib.current.as_deref(), Some("b"));
    }

    #[test]
    fn transfer_redo_moves_the_live_entry_and_preserves_later_imports() {
        let photos = Photos::default();
        let mut lib = Library::default();
        lib.queue = vec![clip("a"), clip("b"), clip("c")].into();
        let original = lib.active_playlist.clone();
        let saved = lib.add_list("Saved", vec![clip("d")]).unwrap();

        let mut capture = StructureCapture::default();
        capture.list(&lib, &original, Copies::None);
        capture.list(&lib, &saved, Copies::None);
        let b = lib.queue.remove(1);
        lib.items(&saved).unwrap().push(b);
        let mut change = capture.finish(&lib);

        lib.switch_playlist(&saved).unwrap();
        lib.queue[1]["title"] = json!("Resolved after the move");
        lib.queue.push(clip("from-import"));
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &original), ["a", "b", "c"]);
        assert_eq!(keys(&lib, &saved), ["d", "from-import"]);
        let restored = &mut lib.items(&original).unwrap()[1];
        restored["plays"] = json!(4);
        restored["resume"] = json!(18.5);

        change.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(keys(&lib, &original), ["a", "c"]);
        assert_eq!(keys(&lib, &saved), ["d", "b", "from-import"]);
        assert_eq!(lib.queue[1]["title"], "Resolved after the move");
        assert_eq!(lib.queue[1]["plays"], 4);
        assert_eq!(lib.queue[1]["resume"], 18.5);
    }

    #[test]
    fn grouped_reorder_replays_source_order_on_the_same_list_after_switching() {
        let photos = Photos::default();
        let mut lib = Library {
            queue: ["a", "b", "c", "d", "e"].into_iter().map(clip).collect(),
            ..Library::default()
        };
        let original = lib.active_playlist.clone();
        let saved = lib.add_list("Saved", vec![clip("unrelated")]).unwrap();
        let selected = HashSet::from(["e", "b"]);
        let before = Placement::selected(&lib.queue, &selected, false);

        assert!(
            lib.reorder(&original, &selected, Some("missing"), Some(0))
                .is_err()
        );
        assert!(lib.reorder(&original, &selected, None, Some(99)).is_err());
        assert!(
            lib.reorder(&original, &HashSet::from(["a", "absent"]), None, Some(0))
                .is_err()
        );
        assert!(
            !lib.reorder(&original, &selected, Some("b"), Some(0))
                .unwrap()
        );
        assert_eq!(keys(&lib, &original), ["a", "b", "c", "d", "e"]);
        assert!(
            lib.reorder(&original, &selected, Some("c"), Some(0))
                .unwrap()
        );
        assert_eq!(keys(&lib, &original), ["a", "b", "e", "c", "d"]);

        let delta = ListDelta::reorder(original.clone(), before, &lib).unwrap();
        let mut change = Structure {
            lists: vec![delta],
            ..Structure::default()
        };
        lib.switch_playlist(&saved).unwrap();
        let previous = lib.items(&original).unwrap();
        previous[2]["plays"] = json!(5);
        previous.push(clip("from-import"));
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(
            keys(&lib, &original),
            ["a", "b", "c", "d", "e", "from-import"]
        );
        change.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(
            keys(&lib, &original),
            ["a", "b", "e", "c", "d", "from-import"]
        );
        assert_eq!(lib.items_view(&original).unwrap()[2]["plays"], 5);
        assert_eq!(keys(&lib, &saved), ["unrelated"]);
    }

    #[test]
    fn undo_restores_removed_cursor_of_an_inactive_playlist() {
        let photos = Photos::default();
        let mut lib = Library::default();
        let saved = lib.add_list("Saved", vec![clip("a"), clip("b")]).unwrap();
        let state = lib.playback.entry(saved.clone()).or_default();
        state.current = Some("a".into());
        state.repeats = 3;
        let mut capture = StructureCapture {
            cursor: Cursor::capture(&lib, &saved),
            ..StructureCapture::default()
        };
        capture.list(&lib, &saved, Copies::One("a"));
        lib.items(&saved).unwrap().remove(0);
        lib.clear_missing_cursor(&saved).unwrap();
        let mut change = capture.finish(&lib);
        assert_eq!(lib.list_cursor(&saved), None);
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        change.restore_cursor(&mut lib, Side::Before);
        assert_eq!(keys(&lib, &saved), ["a", "b"]);
        assert_eq!(lib.list_cursor(&saved), Some("a"));
        assert_eq!(lib.playback[&saved].repeats, 3);

        change.apply(&mut lib, &photos, Side::After).unwrap();
        change.restore_cursor(&mut lib, Side::After);
        lib.switch_playlist(&saved).unwrap();
        assert_eq!(keys(&lib, &saved), ["b"]);
        assert_eq!(lib.current, None);
        assert_eq!(lib.playback[&saved].repeats, 0);
    }

    #[test]
    fn undo_played_add_restores_the_destination_bookmark_after_switching_back() {
        let photos = Photos::default();
        let mut lib = Library {
            queue: vec![clip("original")].into(),
            current: Some("original".into()),
            ..Library::default()
        };
        let original = lib.active_playlist.clone();
        let saved = lib
            .add_list("Saved", vec![clip("bookmark"), clip("tail")])
            .unwrap();
        let state = lib.playback.entry(saved.clone()).or_default();
        state.current = Some("bookmark".into());
        state.repeats = 2;
        let capture = StructureCapture {
            cursor: Cursor::capture(&lib, &saved),
            ..StructureCapture::default()
        };

        lib.items(&saved).unwrap().insert(1, clip("added"));
        lib.switch_playlist(&saved).unwrap();
        lib.current = Some("added".into());
        let state = lib.active_playback_mut();
        state.current = Some("added".into());
        state.repeats = 0;
        let mut change = capture.finish(&lib);
        change.record_added_clip(&saved, &lib.queue, 1);

        change.apply(&mut lib, &photos, Side::Before).unwrap();
        lib.switch_playlist(&original).unwrap();
        change.restore_cursor(&mut lib, Side::Before);
        assert_eq!(lib.current.as_deref(), Some("original"));
        assert_eq!(lib.list_cursor(&saved), Some("bookmark"));
        assert_eq!(lib.playback[&saved].repeats, 2);

        change.apply(&mut lib, &photos, Side::After).unwrap();
        lib.switch_playlist(&saved).unwrap();
        lib.current = Some("added".into());
        lib.active_playback_mut().current = Some("added".into());
        change.restore_cursor(&mut lib, Side::After);
        assert_eq!(keys(&lib, &saved), ["bookmark", "added", "tail"]);
        assert_eq!(lib.playback[&saved].repeats, 0);
    }

    #[test]
    fn redo_replays_a_later_append_after_the_older_import_materializes() {
        let photos = Photos::default();
        let mut lib = Library {
            queue: vec![clip("existing"), clip("later")].into(),
            ..Library::default()
        };
        let original = lib.active_playlist.clone();
        let mut append = Structure::default();
        append.record_added_clip(&original, &lib.queue, 1);
        append.apply(&mut lib, &photos, Side::Before).unwrap();
        lib.queue.push(clip("imported"));
        let mut import = Structure::default();
        import.record_added_clip(&original, &lib.queue, 1);
        append.insert_before_placement(&original, "later", Some("existing"), "imported");

        import.apply(&mut lib, &photos, Side::Before).unwrap();
        import.apply(&mut lib, &photos, Side::After).unwrap();
        append.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(keys(&lib, &original), ["existing", "imported", "later"]);
    }

    #[test]
    fn unfinished_import_replays_materialized_clips_in_place() {
        let photos = Photos::default();
        let mut lib = Library::default();
        lib.queue = vec![clip("a"), clip("b")].into();
        let original = lib.active_playlist.clone();
        let mut change = Structure::default();
        lib.queue.insert(1, clip("first"));
        change.record_added_clip(&original, &lib.queue, 1);
        lib.queue.insert(2, clip("second"));
        change.record_added_clip(&original, &lib.queue, 2);
        lib.queue.insert(0, clip("unrelated"));
        lib.queue[2]["plays"] = json!(2);

        change.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &original), ["unrelated", "a", "b"]);
        change.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(
            keys(&lib, &original),
            ["unrelated", "a", "first", "second", "b"]
        );
        assert_eq!(lib.queue[2]["plays"], 2);
    }

    #[test]
    fn deleting_the_only_playlist_replays_the_same_replacement_and_original_state() {
        let photos = Photos::default();
        let mut lib = Library::default();
        let original = lib.active_playlist.clone();
        lib.queue = vec![clip("first"), json!({"key":"chosen","plays":4,"resume":27})].into();
        lib.current = Some("chosen".into());
        let playback = lib.active_playback_mut();
        playback.current = Some("chosen".into());
        playback.repeat = "one".into();
        playback.repeats = 3;

        let mut capture = StructureCapture::default();
        capture.delete(&lib, &original).unwrap();
        lib.remove_playlist(&original).unwrap();
        let replacement = lib.active_playlist.clone();
        assert_ne!(replacement, original);
        assert!(!replacement.is_empty());
        assert_eq!(lib.playlists[0].name, "Queue");

        let mut change = Change::Structure(capture.finish(&lib));
        for side in [Side::Before, Side::After, Side::Before] {
            Membership::new(&lib)
                .validate(&change, side, &photos)
                .unwrap();
            let Change::Structure(structure) = &mut change else {
                unreachable!();
            };
            structure.apply(&mut lib, &photos, side).unwrap();
            assert_eq!(lib.playlists.len(), 1);
            if side == Side::Before {
                assert_eq!(lib.active_playlist, original);
                assert_eq!(keys(&lib, &original), ["first", "chosen"]);
                assert_eq!(lib.current.as_deref(), Some("chosen"));
                assert_eq!(lib.queue[1]["resume"], 27);
                assert_eq!(lib.queue[1]["plays"], 4);
                assert_eq!(lib.playback[&original].repeat, "one");
                assert_eq!(lib.playback[&original].repeats, 3);
            } else {
                assert_eq!(lib.active_playlist, replacement);
                assert!(lib.queue.is_empty());
                assert!(lib.current.is_none());
                assert!(!lib.playback.contains_key(&original));
            }
        }
    }

    #[test]
    fn redoing_an_active_deletion_keeps_the_surviving_playlists_bookmark() {
        let photos = Photos::default();
        let mut lib = Library::default();
        let original = lib.active_playlist.clone();
        lib.queue = vec![clip("old")].into();
        lib.current = Some("old".into());
        let survivor = lib
            .add_list("Saved", vec![json!({"key":"new","resume":72})])
            .unwrap();
        lib.playback.entry(survivor.clone()).or_default().current = Some("new".into());
        let mut capture = StructureCapture::default();
        capture.delete(&lib, &original).unwrap();
        lib.remove_playlist(&original).unwrap();
        assert_eq!(lib.active_playlist, survivor);
        let mut change = capture.finish(&lib);
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        lib.switch_playlist(&original).unwrap();

        change.apply(&mut lib, &photos, Side::After).unwrap();
        assert_eq!(lib.active_playlist, survivor);
        assert_eq!(lib.current.as_deref(), Some("new"));
        assert_eq!(lib.queue[0]["resume"], 72);
        assert!(lib.items_view(&original).is_err());
    }

    #[test]
    fn deleted_playlist_can_restore_without_revoked_video() {
        let photos = Photos::default();
        let photo =
            json!({"key":"photo","provider":"immich","scope":"old-scope","album":"old-album"});
        let mut lib = Library::default();
        let key = lib.add_list("Mixed", vec![photo, clip("public")]).unwrap();
        let mut capture = StructureCapture::default();
        capture.delete(&lib, &key).unwrap();
        lib.remove_playlist(&key).unwrap();
        let mut change = capture.finish(&lib);

        // Permission change prunes both in-memory lists and payloads parked in history.
        let mut revoked = HashSet::new();
        change.prune_photos(&photos, &mut revoked);
        assert!(revoked.contains("photo"));
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &key), ["public"]);

        change.apply(&mut lib, &photos, Side::After).unwrap();
        assert!(saved(&lib, &key).is_none());
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        assert_eq!(keys(&lib, &key), ["public"]);
    }

    #[test]
    fn imported_playlists_replay_in_original_order() {
        let photos = Photos::default();
        let mut lib = Library::default();
        let existing = lib.active_playlist.clone();
        let capture = StructureCapture {
            created_after: Some(1),
            ..StructureCapture::default()
        };
        let first = lib.add_list("First", vec![clip("a")]).unwrap();
        let second = lib.add_list("Second", vec![clip("b")]).unwrap();
        let mut change = capture.finish(&lib);
        change.apply(&mut lib, &photos, Side::Before).unwrap();
        change.apply(&mut lib, &photos, Side::After).unwrap();
        let order: Vec<_> = lib.playlists.iter().map(|list| &list.key).collect();
        assert_eq!(order, [&existing, &first, &second]);
    }

    #[test]
    fn capacity_failure_preflights_the_whole_batch() {
        let photos = Photos::default();
        let mut lib = Library::default();
        lib.queue = vec![clip("removed")].into();
        let mut capture = StructureCapture::default();
        capture.list(&lib, &lib.active_playlist, Copies::One("removed"));
        lib.queue.clear();
        let remove = Change::Structure(capture.finish(&lib));
        lib.queue.extend((0..LIMIT).map(|i| clip(&i.to_string())));
        let list = Playlist {
            key: "history-list".into(),
            name: "Original".into(),
            items: Default::default(),
        };
        lib.playlists.push(list);
        let rename = Change::Rename {
            playlist: "history-list".into(),
            names: ("Before".into(), "Original".into()),
        };

        let mut model = Membership::new(&lib);
        model.validate(&rename, Side::Before, &photos).unwrap();
        assert!(model.validate(&remove, Side::Before, &photos).is_err());
    }
}

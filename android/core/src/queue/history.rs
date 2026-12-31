use std::collections::{HashMap, HashSet};

use super::*;
use crate::library_model::{
    LIMIT, Playback, Playlist,
    history::{Entry, Journal, PlaybackOptions, Side, client_name, seek_label, timestamp},
};

type Pair<T> = (T, T);

pub(super) type History = Journal<Action>;

#[derive(Clone, PartialEq)]
struct Selection {
    list: String,
    key: Option<String>,
    position: f64,
    armed: bool,
    play: bool,
}

impl Selection {
    fn read(queue: &Queue) -> Self {
        Self {
            list: queue.library.active_playlist.clone(),
            key: queue.library.current.clone(),
            position: queue.position,
            armed: queue.armed,
            play: queue.play,
        }
    }

    fn matches(&self, queue: &Queue) -> bool {
        self.list == queue.library.active_playlist && self.key == queue.library.current
    }
}

#[derive(PartialEq)]
struct ListVersion {
    name: String,
    index: usize,
    order: Vec<String>,
}

impl ListVersion {
    fn read(library: &Library, key: &str) -> Option<Self> {
        let index = library.playlists.iter().position(|list| list.key == key)?;
        let list = &library.playlists[index];
        let order = library
            .saved_items(list)
            .iter()
            .map(|item| text(item, "key").to_owned())
            .collect();
        Some(Self {
            name: list.name.clone(),
            index,
            order,
        })
    }
}

#[derive(PartialEq)]
struct Options {
    current: Option<String>,
    playback: PlaybackOptions,
}

impl Options {
    fn read(library: &Library, key: &str) -> Option<Self> {
        let state = library.playback.get(key)?;
        Some(Self {
            current: (key != library.active_playlist)
                .then(|| state.current.clone())
                .flatten(),
            playback: PlaybackOptions::read(library, key),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionOffset {
    Snapshot,
    Explicit,
    Resume,
}

pub(super) struct Action {
    summary: Value,
    lists: Vec<(String, Pair<Option<ListVersion>>)>,
    stash: HashMap<String, Value>,
    rename: Option<(String, Pair<String>)>,
    options: Vec<(String, Pair<Option<Options>>)>,
    settings: Pair<Map<String, Value>>,
    fields: Vec<(String, &'static str, Pair<Value>)>,
    selection: Option<Pair<Selection>>,
    selection_offset: SelectionOffset,
    weight: usize,
}

impl Entry for Action {
    // Limit clip payloads and references independently on Android.
    const BUDGET: [usize; 2] = [LIMIT * 2, LIMIT * 10];

    fn weight(&self) -> [usize; 2] {
        [self.stash.len(), self.weight]
    }

    fn summary(&self) -> Value {
        self.summary.clone()
    }
}

pub(super) struct Capture {
    label: &'static str,
    selection: Selection,
    selection_offset: SelectionOffset,
    lists: Vec<(String, Option<ListVersion>)>,
    stash: HashMap<String, Value>,
    before_playlists: Option<HashSet<String>>,
    rename: Option<(String, String)>,
    options: Vec<(String, Option<Options>)>,
    settings: Map<String, Value>,
    fields: Vec<(String, &'static str, Value)>,
}

impl Capture {
    fn start(queue: &Queue, label: &'static str) -> Self {
        Self {
            label,
            selection: Selection::read(queue),
            selection_offset: SelectionOffset::Snapshot,
            lists: Vec::new(),
            stash: HashMap::new(),
            before_playlists: None,
            rename: None,
            options: Vec::new(),
            settings: Map::new(),
            fields: Vec::new(),
        }
    }

    pub(super) fn enqueue(queue: &Queue, list: &str) -> Option<Self> {
        let mut capture = Self::start(queue, "Add to list");
        capture.list(queue, list, |_| false);
        Some(capture)
    }

    fn created(&mut self, queue: &Queue) {
        self.before_playlists = Some(
            queue
                .library
                .playlists
                .iter()
                .map(|list| list.key.clone())
                .collect(),
        );
    }

    fn list(&mut self, queue: &Queue, selector: &str, retain: impl Fn(&Value) -> bool) {
        let key = queue.library.playlist_key(selector);
        if self.lists.iter().any(|(list, _)| list == key) {
            return;
        }
        if let Some(version) = ListVersion::read(&queue.library, key) {
            if let Ok(items) = queue.library.items_view(key) {
                for item in items.iter().filter(|item| retain(item)) {
                    let mut saved = item.clone();
                    let item_key = text(item, "key");
                    if key == self.selection.list && Some(item_key) == self.selection.key.as_deref()
                    {
                        set_resume(&mut saved, self.selection.position);
                    }
                    self.stash.insert(item_key.to_owned(), saved);
                }
            }
            self.lists.push((key.to_owned(), Some(version)));
        }
    }

    fn options(&mut self, queue: &Queue, selector: &str) {
        let key = queue.library.playlist_key(selector);
        if !self.options.iter().any(|(list, _)| list == key) {
            self.options
                .push((key.to_owned(), Options::read(&queue.library, key)));
        }
    }

    pub(super) fn new(queue: &Queue, command: &Value) -> Option<Self> {
        let op = text(command, "op");
        let library = &queue.library;
        let active = library.active_playlist.as_str();
        let list = selector(command).unwrap_or_default();
        let entry = text(command, "key");
        let label = match op {
            "add" => "Add to list",
            "create" | "playlist_create" => "Create playlist",
            "rename" | "playlist_rename" => "Rename playlist",
            "delete" | "playlist_delete" => "Delete playlist",
            "playlist_duplicate" => "Duplicate playlist",
            "playlist_enqueue" if command["replace"] == true => "Replace queue",
            "playlist_enqueue" => "Add playlist to queue",
            "playlist_import" | "playlist_import_text" | "import" | "imported" => "Import playlist",
            "remove" => "Remove clip",
            "remove_many" => "Remove clips",
            "clear" => "Clear playlist",
            "move" => "Reorder clips",
            "copy" if command["move"] == true => "Move clips",
            "copy" => "Copy clips",
            "shuffle" => "Shuffle list",
            "repeat" | "playlist_options" => "Playlist options",
            "reset_plays" => "Reset play counts",
            "reset_position" => "Reset clip position",
            "stream_edit" => "Edit live stream",
            "volume" | "set_mute" => "Volume",
            "settings"
                if command["patch"]
                    .as_object()
                    .is_some_and(|patch| patch.len() == 1 && patch.contains_key("volume")) =>
            {
                "Volume"
            }
            "settings" | "mode" | "prefer_sdr" => "Settings",
            "play" if command["restart"] == true => "Restart clip",
            "play" if !entry.is_empty() || !list.is_empty() => "Play clip",
            "playlist_play" => "Play playlist",
            "next" => "Next",
            "previous" => "Previous",
            "seek" => "Seek",
            "kodi_playlist" => match text(command, "action") {
                "add" => "Add to list",
                "swap" => "Reorder clips",
                "open" => "Play playlist",
                "remove" => "Remove clip",
                "clear" => "Clear playlist",
                "shuffle" => "Shuffle list",
                "repeat" => "Playlist options",
                _ => return None,
            },
            _ => return None,
        };
        let mut capture = Self::start(queue, label);
        match op {
            "add" => {
                let list = commands::target_list(command["target"].as_str().unwrap_or(list));
                capture.list(queue, list, |_| false);
                capture.options(queue, list);
                capture.options(queue, active);
            }
            "create" | "playlist_create" | "playlist_duplicate" | "playlist_import" => {
                capture.created(queue)
            }
            "playlist_import_text" | "import" if command["confirm"] == true => {
                capture.created(queue)
            }
            "imported" if queue.import.as_ref().is_some_and(|job| job.web) => {
                if let Some(list) = queue.imported_list(command) {
                    capture.list(queue, list, |_| false);
                    capture.options(queue, list);
                }
            }
            "import" | "imported" | "playlist_import_text" => return None,
            "rename" | "playlist_rename" => {
                let key = if op == "rename" { list } else { entry };
                let playlist = library
                    .playlists
                    .iter()
                    .find(|playlist| playlist.key == key)?;
                capture.rename = Some((key.into(), playlist.name.clone()));
            }
            "delete" | "playlist_delete" => {
                let key = if op == "delete" { list } else { entry };
                capture.created(queue);
                capture.list(queue, key, |_| true);
                capture.options(queue, key);
            }
            "playlist_enqueue" => {
                let replace = command["replace"] == true;
                capture.list(queue, active, |_| replace);
                if replace {
                    capture.options(queue, active);
                }
            }
            "remove" | "remove_many" => {
                let keys = commands::keys(command).ok()?;
                capture.list(queue, list, |item| keys.contains(text(item, "key")));
                capture.options(queue, list);
            }
            "clear" => {
                capture.list(queue, list, |_| true);
                capture.options(queue, list);
            }
            "move" => capture.list(queue, list, |_| false),
            "copy" => {
                let target = commands::target_list(text(command, "target"));
                capture.list(queue, target, |_| false);
                if command["move"] == true {
                    capture.list(queue, list, |_| false);
                    capture.options(queue, list);
                }
            }
            "shuffle" => {
                capture.list(queue, list, |_| false);
                capture.options(queue, list);
            }
            "repeat" | "playlist_options" => capture.options(queue, list),
            "reset_plays" | "reset_position" => {
                let field = if op == "reset_plays" {
                    "plays"
                } else {
                    "resume"
                };
                for clip in library
                    .items_view(list)
                    .ok()?
                    .iter()
                    .filter(|item| entry.is_empty() || item["key"] == entry)
                {
                    if !clip[field].is_null() {
                        capture
                            .fields
                            .push((text(clip, "key").into(), field, clip[field].clone()));
                    }
                }
            }
            "stream_edit" => {
                let item = library
                    .all_items()
                    .find(|item| item["key"] == entry && live(item))?;
                for field in ["title", "channel", "stream_url", "still_seconds"] {
                    capture
                        .fields
                        .push((entry.to_owned(), field, item[field].clone()));
                }
            }
            "settings" => {
                for field in command["patch"].as_object()?.keys() {
                    capture
                        .settings
                        .insert(field.clone(), library.settings[field].clone());
                }
            }
            "volume" | "set_mute" | "mode" | "prefer_sdr" => {
                let field = if op == "set_mute" { "volume" } else { op };
                capture
                    .settings
                    .insert(field.to_owned(), library.settings[field].clone());
            }
            "play" | "playlist_play" | "previous" | "next" | "seek" => {
                capture.selection_offset = match op {
                    "previous" | "next" => SelectionOffset::Resume,
                    "seek" => SelectionOffset::Explicit,
                    _ if command["restart"] == true => SelectionOffset::Explicit,
                    _ => SelectionOffset::Snapshot,
                };
                let target = if matches!(op, "play" | "playlist_play") {
                    list
                } else {
                    active
                };
                capture.options(queue, target);
                if op == "next" {
                    let current = library.index();
                    if queue
                        .next_index(current, false, false)
                        .is_some_and(|(next, advance)| {
                            Some(next) != current && advance.reshuffles()
                        })
                    {
                        capture.list(queue, target, |_| false);
                    }
                }
            }
            "kodi_playlist" => match text(command, "action") {
                "add" | "swap" => capture.list(queue, active, |_| false),
                "open" => {
                    let target = text(command, "target");
                    if command["shuffle"] == true {
                        capture.list(queue, target, |_| false);
                    }
                    capture.options(queue, target);
                    if command["restart"] == true {
                        capture.selection_offset = SelectionOffset::Explicit;
                    }
                }
                "remove" => {
                    capture.list(queue, active, |item| item["key"] == entry);
                    capture.options(queue, active);
                }
                "clear" => {
                    capture.list(queue, active, |_| true);
                    capture.options(queue, active);
                }
                "shuffle" => {
                    capture.list(queue, active, |_| false);
                    capture.options(queue, active);
                }
                "repeat" => capture.options(queue, active),
                _ => {}
            },
            _ => {}
        }
        Some(capture)
    }

    pub(super) fn finish(mut self, queue: &mut Queue, client: &str) -> Option<String> {
        let library = &queue.library;
        if let Some(existing) = self.before_playlists {
            for list in library
                .playlists
                .iter()
                .filter(|list| !existing.contains(&list.key))
            {
                self.lists.push((list.key.clone(), None));
            }
        }
        let lists: Vec<_> = self
            .lists
            .into_iter()
            .filter_map(|(key, before)| {
                let after = ListVersion::read(library, &key);
                (before != after).then_some((key, (before, after)))
            })
            .collect();
        let rename = self.rename.and_then(|(key, before)| {
            let list = library.playlists.iter().find(|list| list.key == key)?;
            (list.name != before).then(|| (key, (before, list.name.clone())))
        });
        let options: Vec<_> = self
            .options
            .into_iter()
            .filter_map(|(key, before)| {
                let after = Options::read(library, &key);
                (before != after).then_some((key, (before, after)))
            })
            .collect();
        let mut before_settings = self.settings;
        before_settings.retain(|field, before| *before != library.settings[field]);
        let after_settings: Map<String, Value> = before_settings
            .keys()
            .map(|field| (field.clone(), library.settings[field].clone()))
            .collect();
        let fields: Vec<_> = if self.fields.is_empty() {
            Vec::new()
        } else {
            let by_key: HashMap<_, _> = library
                .all_items()
                .map(|item| (text(item, "key"), item))
                .collect();
            self.fields
                .into_iter()
                .filter_map(|(key, field, before)| {
                    let after = &by_key.get(key.as_str())?[field];
                    (before != *after).then(|| (key, field, (before, after.clone())))
                })
                .collect()
        };
        let selection = if !self.selection.matches(queue)
            || self.selection_offset == SelectionOffset::Explicit
                && self.selection.position != queue.position
        {
            Some((self.selection, Selection::read(queue)))
        } else {
            None
        };
        if lists.is_empty()
            && rename.is_none()
            && options.is_empty()
            && before_settings.is_empty()
            && fields.is_empty()
            && selection.is_none()
        {
            return None;
        }
        let token = key();
        let at = timestamp();
        let client = client_name(client);
        let label = if self.label == "Volume" {
            match (before_settings.get("volume"), after_settings.get("volume")) {
                (Some(before), Some(after)) => format!("Volume · {before}% → {after}%"),
                _ => self.label.to_owned(),
            }
        } else if self.label == "Seek"
            && let Some((before, after)) = &selection
        {
            seek_label(self.label, before.position, after.position)
        } else {
            self.label.to_owned()
        };
        let weight = fields.len()
            + lists
                .iter()
                .map(|(_, (a, b))| {
                    a.as_ref().map_or(0, |v| v.order.len())
                        + b.as_ref().map_or(0, |v| v.order.len())
                })
                .sum::<usize>();
        queue.history.record(
            Action {
                summary: json!({"change_id":token,"label":label,"at":at,"client":client}),
                lists,
                stash: self.stash,
                rename,
                options,
                settings: (before_settings, after_settings),
                fields,
                selection,
                selection_offset: self.selection_offset,
                weight,
            },
            &token,
        );
        Some(token)
    }
}

impl Action {
    fn restore(&mut self, queue: &mut Queue, side: Side, effects: &mut Effects) {
        let from = side.opposite();
        let restore_selection = self
            .selection
            .as_ref()
            .is_some_and(|change| from.get(change).matches(queue));
        let remembered = queue.library.current.clone();
        let old_source = self
            .fields
            .iter()
            .any(|(key, field, _)| *field == "stream_url" && Some(key) == remembered.as_ref());
        if (restore_selection && self.selection_offset == SelectionOffset::Resume)
            || !self.lists.is_empty()
        {
            effects.dirty |= queue.remember();
        }
        if !self.lists.is_empty() {
            self.restore_lists(queue, side, effects);
        }
        if let Some((key, names)) = &self.rename
            && let Ok(list) = queue.library.list(key)
        {
            list.name.clone_from(side.get(names));
            effects.dirty = true;
            effects.list_change = true;
        }
        for (list, versions) in &self.options {
            if let Some(options) = side.get(versions) {
                let active = queue.library.is_active(list);
                let related = from.get(versions).as_ref();
                let playback = queue.library.playback.entry(list.clone()).or_default();
                if !active && related.is_none_or(|value| value.current != options.current) {
                    playback.current.clone_from(&options.current);
                }
                options
                    .playback
                    .restore(playback, related.map(|value| &value.playback));
                effects.save = true;
                effects.plan |= active;
            } else if let Some(playback) = queue.library.playback.get_mut(list) {
                if queue
                    .library
                    .playlists
                    .iter()
                    .any(|entry| entry.key == *list)
                {
                    *playback = Playback {
                        current: playback.current.take(),
                        ..Playback::default()
                    };
                    effects.plan |= queue.library.is_active(list);
                } else {
                    queue.library.playback.remove(list);
                }
                effects.save = true;
            }
        }
        let settings = side.get(&self.settings);
        queue.apply_settings(settings, effects);
        // A batched undo may also contain a seek. The single resulting plan
        // carries restored volume independently of the transport command slot.
        if settings.contains_key("volume") {
            effects.plan = true;
        }
        if !self.fields.is_empty() {
            let mut by_key: HashMap<&str, Vec<_>> = HashMap::new();
            for (key, field, values) in &self.fields {
                by_key.entry(key).or_default().push((*field, values));
            }
            for item in queue
                .library
                .matching_items_mut(|item| by_key.contains_key(text(item, "key")))
            {
                let fields = &by_key[text(item, "key")];
                for (field, values) in fields {
                    let value = side.get(values);
                    if *field == "plays" {
                        let delta = values
                            .0
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_sub(values.1.as_u64().unwrap_or(0));
                        side.apply_play_count(item, delta);
                    } else if *field == "resume" && live_playback(item) {
                        set_resume(item, 0.);
                    } else if value.is_null() {
                        item.as_object_mut().unwrap().remove(*field);
                    } else {
                        item[*field] = value.clone();
                    }
                }
            }
            effects.dirty = true;
            effects.plan |= queue.armed;
        }
        if restore_selection && let Some(change) = &self.selection {
            let selection = side.get(change);
            if queue
                .library
                .playlists
                .iter()
                .any(|list| list.key == selection.list)
            {
                let switching = !queue.library.is_active(&selection.list);
                let same = selection.matches(queue);
                if switching {
                    queue.remember();
                    queue
                        .library
                        .switch_playlist(&selection.list)
                        .expect("restored playlist");
                    queue.armed = false;
                    queue.reset_status(None, false);
                }
                let index = selection
                    .key
                    .as_deref()
                    .and_then(|key| find(&queue.library.queue, key).ok());
                let seekable =
                    index.is_some_and(|index| !live_playback(&queue.library.queue[index]));
                let position = if !seekable || self.selection_offset == SelectionOffset::Resume {
                    index.map_or(0., |index| resume(&queue.library.queue[index]))
                } else {
                    if let Some(index) = index {
                        effects.dirty |=
                            set_resume(&mut queue.library.queue[index], selection.position);
                    }
                    selection.position
                };
                if effects
                    .transport
                    .as_ref()
                    .is_some_and(|transport| transport["op"] == "seek")
                {
                    effects.transport = None;
                }
                if same && queue.armed && selection.armed && index.is_some() && !old_source {
                    queue.position = position;
                    if seekable {
                        effects.transport = Some(json!({"op":"seek","position":position}));
                    }
                } else {
                    let changed = !same || queue.armed != selection.armed;
                    queue.select(index, selection.armed, selection.play, false, effects);
                    if changed {
                        queue.reset_status(index, queue.armed);
                    }
                    queue.position = position;
                }
                effects.save = true;
            }
        }
        if queue.library.current.is_some() && queue.library.index().is_none() {
            queue.select(None, false, false, false, effects);
        } else if old_source && queue.armed {
            queue.reset_status(queue.library.index(), true);
            effects.restart = true;
        }
    }

    fn restore_lists(&mut self, queue: &mut Queue, side: Side, effects: &mut Effects) {
        let library = &mut queue.library;
        // Move current payloads through a temporary index, retaining updates
        // to titles, counts and bookmarks on rows that never left the library.
        let mut pool = std::mem::take(&mut self.stash);
        let mut extras = HashMap::<&str, Vec<Value>>::new();
        for (key, versions) in &self.lists {
            if let Ok(items) = library.items(key) {
                let order: HashSet<&str> = side
                    .opposite()
                    .get(versions)
                    .as_ref()
                    .iter()
                    .flat_map(|version| version.order.iter().map(String::as_str))
                    .collect();
                for item in std::mem::take(&mut **items) {
                    let entry = text(&item, "key");
                    if !order.contains(entry) && side.get(versions).is_some() {
                        extras.entry(key).or_default().push(item);
                    } else {
                        pool.insert(entry.to_owned(), item);
                    }
                }
            }
        }
        // Create the target lists before removing the active one so the
        // shared switch does not synthesize a replacement during replay.
        for (key, versions) in &self.lists {
            if let Some(version) = side.get(versions)
                && !library.playlists.iter().any(|list| list.key == *key)
            {
                library.playlists.insert(
                    version.index.min(library.playlists.len()),
                    Playlist {
                        key: key.clone(),
                        name: version.name.clone(),
                        items: Default::default(),
                    },
                );
            }
        }
        for (key, versions) in &self.lists {
            if let Some(version) = side.get(versions) {
                let mut items = Vec::with_capacity(
                    version.order.len() + extras.get(key.as_str()).map_or(0, Vec::len),
                );
                for entry in &version.order {
                    if let Some(item) = pool.remove(entry) {
                        items.push(item);
                    }
                }
                items.extend(extras.remove(key.as_str()).into_iter().flatten());
                *library.items(key).expect("restored playlist") = items.into();
                library
                    .list(key)
                    .expect("restored playlist")
                    .name
                    .clone_from(&version.name);
            }
        }
        let active = library.active_playlist.clone();
        for (key, versions) in &self.lists {
            if side.get(versions).is_none() && library.playlists.iter().any(|list| list.key == *key)
            {
                library.remove_playlist(key).expect("existing playlist");
            } else {
                library
                    .clear_missing_cursor(key)
                    .expect("restored playlist");
            }
        }
        self.stash = pool;
        if active != library.active_playlist {
            queue.armed = false;
            queue.play = false;
            queue.audio_choice = None;
            queue.reset_status(queue.library.index(), false);
        }
        if queue
            .import
            .as_ref()
            .and_then(|job| job.playlist.as_ref())
            .is_some_and(|key| !queue.library.playlists.iter().any(|list| list.key == *key))
        {
            queue.cancel_import(effects);
        }
        effects.dirty = true;
        effects.list_change = true;
        effects.plan = true;
    }
}

impl Queue {
    pub(super) fn replay(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let (side, steps) = self.history.validate(command)?;
        self.history.invalidate();
        for _ in 0..steps {
            let mut action = self.history.pop(side);
            action.restore(self, side, effects);
            self.history.finish_step(action, side);
        }
        self.history.trim();
        Ok(())
    }
}

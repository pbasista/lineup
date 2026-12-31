use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use rand::seq::SliceRandom;
use serde_json::{Value, json};

use super::{
    Clips, LIMIT, Library, MAX_PLAYLISTS, Playback, available, key, live_playback, number,
    set_resume, text,
};

pub(crate) fn find_item(items: &[Value], key: &str) -> Option<usize> {
    items.iter().position(|item| item["key"] == key)
}

pub(crate) fn preferred_index(items: &[Value], preferred: Option<&str>) -> Option<usize> {
    preferred
        .and_then(|key| find_item(items, key))
        .filter(|&index| available(&items[index]))
        .or_else(|| items.iter().position(available))
}

pub(crate) fn insertion_index(
    items: &[Value],
    after: Option<&str>,
    before: Option<&str>,
    fallback: usize,
) -> usize {
    if after.is_some()
        && fallback
            .checked_sub(1)
            .and_then(|i| items.get(i))
            .map(|item| text(item, "key"))
            == after
    {
        return fallback;
    }
    after
        .and_then(|key| find_item(items, key).map(|i| i + 1))
        .or_else(|| before.and_then(|key| find_item(items, key)))
        .unwrap_or_else(|| fallback.min(items.len()))
}

pub(crate) fn copy_item(item: &Value) -> Value {
    let mut copy = item.clone();
    let fields = copy.as_object_mut().unwrap();
    for field in ["presentation_music", "resume", "plays"] {
        fields.remove(field);
    }
    fields.insert("key".into(), Value::String(key()));
    if available(item) {
        fields.insert("status".into(), json!("queued"));
    }
    copy
}

pub(crate) enum PinnedClip<'a> {
    Current,
    Explicit(Option<&'a str>),
}

pub(crate) fn shuffle_items(items: &mut [Value], first: Option<&str>) {
    let start = if let Some(first) = first.and_then(|key| find_item(items, key)) {
        items.swap(0, first);
        1
    } else {
        0
    };
    items[start..].shuffle(&mut rand::rng());
}

impl Library {
    pub(crate) fn update_playlist_options(
        &mut self,
        selector: &str,
        repeat: Option<&str>,
        limit: Option<u64>,
        reshuffle: Option<bool>,
    ) -> bool {
        let key = self.playlist_key(selector);
        let playback = self.playback.get(key);
        let repeat = repeat.filter(|&value| value != playback.map_or("off", |p| &p.repeat));
        let limit = limit.filter(|&value| value != playback.map_or(0, |p| p.repeat_limit));
        let reshuffle = reshuffle.filter(|&value| value != playback.is_some_and(|p| p.reshuffle));
        if repeat.is_none() && limit.is_none() && reshuffle.is_none() {
            return false;
        }
        let playback = self.playback.entry(key.to_owned()).or_default();
        if let Some(repeat) = repeat {
            repeat.clone_into(&mut playback.repeat);
        }
        if let Some(limit) = limit {
            playback.repeat_limit = limit;
        }
        if repeat.is_some() || limit.is_some() {
            playback.repeats = 0;
        }
        if let Some(reshuffle) = reshuffle {
            playback.reshuffle = reshuffle;
        }
        true
    }

    pub(crate) fn active_playback(&self) -> Option<&Playback> {
        self.playback.get(&self.active_playlist)
    }

    pub(crate) fn reset_repeat_one(&mut self) -> bool {
        if let Some(playback) = self.playback.get_mut(&self.active_playlist)
            && playback.repeat == "one"
            && playback.repeats != 0
        {
            playback.repeats = 0;
            true
        } else {
            false
        }
    }

    pub(crate) fn shuffle_playlist(&mut self, selector: &str, pin: PinnedClip<'_>) -> Result<bool> {
        if self.items_view(selector)?.len() < 2 {
            return Ok(false);
        }
        if self.is_active(selector) {
            let first = match pin {
                PinnedClip::Explicit(key) => key,
                PinnedClip::Current => self.current.as_deref(),
            };
            shuffle_items(&mut self.queue, first);
        } else {
            let first = match pin {
                PinnedClip::Explicit(key) => key,
                PinnedClip::Current => None,
            };
            shuffle_items(self.items(selector)?, first);
        }
        if let Some(playback) = self.playback_for_mut(selector) {
            playback.repeats = 0;
        }
        Ok(true)
    }

    pub(crate) fn clear_items(&mut self, selector: &str) -> Result<bool> {
        let items = self.items(selector)?;
        let changed = !items.is_empty();
        if changed {
            items.clear();
        }
        if let Some(playback) = self.playback_for_mut(selector) {
            playback.current = None;
            playback.repeats = 0;
        }
        Ok(changed)
    }

    pub(crate) fn reset_plays(&mut self, selector: &str, key: Option<&str>) -> Result<bool> {
        if let Some(key) = key {
            find_item(self.items_view(selector)?, key).context("Entry missing")?;
        }
        let mut changed = false;
        for item in self.items(selector)?.matching_mut(|item| {
            key.is_none_or(|key| item["key"] == key) && item["plays"].as_u64().unwrap_or(0) != 0
        }) {
            item["plays"] = json!(0);
            changed = true;
        }
        Ok(changed)
    }

    pub(crate) fn inactive_resume_slot(
        &mut self,
        selector: &str,
        key: &str,
        active_error: &'static str,
    ) -> Result<(&mut Clips, usize)> {
        ensure!(
            !self.is_active(selector) || self.current.as_deref() != Some(key),
            active_error
        );
        let items = self.items(selector)?;
        let index = find_item(items, key).context("Entry missing")?;
        ensure!(
            !live_playback(&items[index]),
            "Live streams have no saved position"
        );
        Ok((items, index))
    }

    pub(crate) fn reset_clip_position(
        &mut self,
        selector: &str,
        key: &str,
        active_error: &'static str,
    ) -> Result<bool> {
        let (items, index) = self.inactive_resume_slot(selector, key, active_error)?;
        if items[index].get("resume").is_none() {
            return Ok(false);
        }
        let start = number(&items[index], "start");
        Ok(set_resume(&mut items[index], start))
    }

    pub(crate) fn check_capacity(&self, lists: usize, items: usize) -> Result<()> {
        ensure!(
            lists <= MAX_PLAYLISTS.saturating_sub(self.playlists.len())
                && items <= LIMIT.saturating_sub(self.size()),
            "Library is full"
        );
        Ok(())
    }

    pub(crate) fn selected_items<'a, 'k>(
        &'a self,
        source: &str,
        keys: &'k HashSet<&'k str>,
    ) -> Result<impl Iterator<Item = &'a Value> + Clone + use<'a, 'k>> {
        let items = self.items_view(source)?;
        let selected = items
            .iter()
            .filter(move |item| keys.contains(text(item, "key")));
        ensure!(selected.clone().count() == keys.len(), "Entry missing");
        Ok(selected)
    }

    pub(crate) fn copy_entries(
        &mut self,
        source: &str,
        destination: &str,
        keys: &HashSet<&str>,
        allowed: impl FnMut(&Value) -> bool,
        error: &'static str,
    ) -> Result<()> {
        self.check_capacity(0, keys.len())?;
        let selected = self.selected_items(source, keys)?;
        ensure!(selected.clone().all(allowed), error);
        self.items_view(destination)?;
        let copies: Vec<_> = selected.map(copy_item).collect();
        self.items(destination)?.extend(copies);
        Ok(())
    }

    // Callers preflight membership and permissions before saving player state.
    pub(crate) fn move_entries(
        &mut self,
        source: &str,
        destination: &str,
        keys: &HashSet<&str>,
    ) -> Result<()> {
        ensure!(
            self.playlist_key(source) != self.playlist_key(destination),
            "Choose a different playlist"
        );
        self.items_view(destination)?;
        let moved: Vec<_> = self
            .items(source)?
            .extract_if(.., |item| keys.contains(text(item, "key")))
            .collect();
        self.items(destination)?.extend(moved);
        Ok(())
    }

    pub(crate) fn remove_entries(
        &mut self,
        source: &str,
        keys: &HashSet<&str>,
        from: Option<usize>,
    ) -> Result<usize> {
        drop(self.selected_items(source, keys)?);
        let items = self.items(source)?;
        let before = from.map_or(0, |index| selected_before(items, index, keys));
        items.retain(|item| !keys.contains(text(item, "key")));
        Ok(before)
    }

    pub(crate) fn duplicate_playlist(
        &mut self,
        source: &str,
        allowed: impl Fn(&Value) -> bool,
    ) -> Result<String> {
        let list = self
            .playlists
            .iter()
            .find(|p| p.key == source)
            .context("Playlist not found")?;
        let items = self.saved_items(list);
        let selected = items.iter().filter(|item| allowed(item));
        self.check_capacity(1, selected.clone().count())?;
        let name = list.name.clone();
        let copies = selected.map(copy_item).collect();
        self.add_list(&name, copies)
    }

    pub(crate) fn playlist_copies(
        &self,
        source: &str,
        replace: bool,
        allowed: impl Fn(&Value) -> bool,
    ) -> Result<Vec<Value>> {
        ensure!(
            source != self.active_playlist,
            "This playlist is already active"
        );
        let selected = self.items_view(source)?.iter().filter(|item| allowed(item));
        let count = selected.clone().count();
        ensure!(count > 0, "Playlist is empty");
        let freed = if replace { self.queue.len() } else { 0 };
        self.check_capacity(0, count.saturating_sub(freed))?;
        Ok(selected.map(copy_item).collect())
    }

    pub(crate) fn apply_import_title(
        &mut self,
        key: &str,
        placeholder: &str,
        title: &str,
    ) -> Result<()> {
        // A user may rename the playlist while its importer is starting.
        if self.list(key)?.name == placeholder
            && let Ok(name) = self.unique_name(title, Some(key))
        {
            self.list(key)?.name = name;
        }
        Ok(())
    }
}

pub(crate) fn selected_before(items: &[Value], index: usize, selected: &HashSet<&str>) -> usize {
    items[..index]
        .iter()
        .filter(|item| selected.contains(text(item, "key")))
        .count()
}

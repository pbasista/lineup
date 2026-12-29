use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use rand::{
    SeedableRng,
    rngs::StdRng,
    seq::{IteratorRandom, SliceRandom},
};
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{Duration, Instant},
};

use super::{
    Controller, Job, Phase, Update,
    kodi::{KodiPosition, MAX_KODI_ADD},
    media,
    playback::Status,
};
use crate::{
    immich::api::valid_id,
    library::{self, LIMIT, Library, number, text, youtube},
    source::{self, VIDEO_DETAIL_FIELDS},
};

const MAX_IMPORTS: usize = 8;
const MAX_ITEMS: usize = 1000;

pub(super) struct Order {
    // Lookahead and the actual wrap must agree on the first clip of a reshuffle.
    // Renew the seed only when the proposed shuffle is actually applied.
    seed: u64,
}

impl Default for Order {
    fn default() -> Self {
        Self {
            seed: rand::random(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NextSource {
    Eof,
    Manual,
    Osd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Advance {
    Next,
    RepeatOne,
    RepeatAll { reshuffle: bool },
    OsdWrap,
}

impl Order {
    pub fn next<'a>(&self, lib: &'a Library, eof: bool) -> Option<&'a str> {
        self.next_item(lib, eof).map(|item| text(item, "key"))
    }

    pub(super) fn next_item<'a>(&self, lib: &'a Library, eof: bool) -> Option<&'a Value> {
        self.step(lib, eof, lib.index())
            .map(|(index, _)| &lib.queue[index])
    }

    fn step(&self, lib: &Library, eof: bool, current: Option<usize>) -> Option<(usize, Advance)> {
        let playback = lib.playback.get(&lib.active_playlist);
        if eof
            && let Some(index) = current
            && !media::unavailable(&lib.queue[index])
            && let Some(playback) = playback.filter(|p| p.repeat == "one")
        {
            return playback.can_repeat().then_some((index, Advance::RepeatOne));
        }
        let after = current.map_or(0, |index| index + 1);
        if let Some(offset) = lib.queue[after..]
            .iter()
            .position(|item| !media::unavailable(item))
        {
            return Some((after + offset, Advance::Next));
        }
        let playback = playback.filter(|p| p.repeat == "all" && p.can_repeat())?;
        let mut available = lib.queue[..after]
            .iter()
            .enumerate()
            .filter(|(_, item)| !media::unavailable(item))
            .map(|(index, _)| index);
        let index = if playback.reshuffle {
            available
                .filter(|&index| Some(index) != current)
                .choose(&mut StdRng::seed_from_u64(self.seed))
                .or_else(|| current.filter(|&index| !media::unavailable(&lib.queue[index])))
        } else {
            available.next()
        }?;
        Some((
            index,
            Advance::RepeatAll {
                reshuffle: playback.reshuffle,
            },
        ))
    }

    fn osd_step(&self, lib: &Library, current: Option<usize>) -> Option<(usize, Advance)> {
        self.step(lib, false, current).or_else(|| {
            // The suffix had no playable successor. This manual wrap is not
            // another automatic repeat pass.
            lib.queue[..=current?]
                .iter()
                .position(|item| !media::unavailable(item))
                .map(|index| (index, Advance::OsdWrap))
        })
    }

    fn reshuffle(&mut self, items: &mut [Value], first: usize) {
        items.swap(0, first);
        items[1..].shuffle(&mut rand::rng());
        self.seed = rand::random();
    }

    pub(super) fn previous(&self, lib: &Library, osd: bool) -> Option<String> {
        let current = lib.index();
        let index = if osd {
            Self::circular_index(lib, current, false).filter(|&index| Some(index) != current)
        } else {
            self.previous_index(lib, current)
        }?;
        Some(text(&lib.queue[index], "key").to_owned())
    }

    pub(super) fn circular_index(
        lib: &Library,
        from: Option<usize>,
        forward: bool,
    ) -> Option<usize> {
        let len = lib.queue.len();
        let playable = |&index: &usize| !media::unavailable(&lib.queue[index]);
        if forward {
            let after = from.map_or(0, |index| index + 1);
            (after..len).chain(0..after).find(playable)
        } else {
            let before = from.unwrap_or(len);
            (0..before).rev().chain((before..len).rev()).find(playable)
        }
    }

    fn previous_index(&self, lib: &Library, from: Option<usize>) -> Option<usize> {
        let before = from?;
        let wrap_from = if lib
            .playback
            .get(&lib.active_playlist)
            .is_some_and(|p| p.repeat == "all")
        {
            before + 1
        } else {
            lib.queue.len()
        };
        (0..before)
            .rev()
            .chain((wrap_from..lib.queue.len()).rev())
            .find(|&index| !media::unavailable(&lib.queue[index]))
    }
}

#[derive(Default)]
struct Slot {
    after: Option<String>,
    before: Option<String>,
    index: usize,
}

impl Slot {
    fn at(items: &[Value], index: usize) -> Self {
        Self {
            after: index
                .checked_sub(1)
                .map(|p| text(&items[p], "key").to_owned()),
            before: items.get(index).map(|i| text(i, "key").to_owned()),
            index,
        }
    }
    fn index(&self, items: &[Value]) -> usize {
        if let Some(after) = &self.after
            && self
                .index
                .checked_sub(1)
                .and_then(|i| items.get(i))
                .is_some_and(|item| item["key"] == *after)
        {
            return self.index;
        }
        self.after
            .as_deref()
            .and_then(|k| items.iter().position(|v| v["key"] == k).map(|i| i + 1))
            .or_else(|| {
                self.before
                    .as_deref()
                    .and_then(|k| items.iter().position(|v| v["key"] == k))
            })
            .unwrap_or(self.index.min(items.len()))
    }
    // Preserve the reserved boundary even when another add lands in the same slot.
    fn inserted(&mut self, items: &[Value], at: usize, key: &str, follows: bool) {
        let index = self.index(items);
        self.index = if index == at {
            if follows {
                self.after = Some(key.into());
                at + 1
            } else {
                self.before = Some(key.into());
                at
            }
        } else {
            index + usize::from(index > at)
        };
    }
}

pub(super) struct Import {
    key: String,
    url: String,
    slot: Slot,
    prefix: Vec<String>,
    first_playable: Option<String>,
    // Stable logical list, independent of which list is currently playing.
    playlist: String,
    auto_name: Option<String>,
    autoplay: Autoplay,
    front: bool,
    play_next: bool,
    task: Option<Job>,
    attempt: u64,
    error: Option<String>,
}

impl Import {
    pub(super) fn is_running(&self) -> bool {
        self.task.is_some()
    }

    pub(super) fn will_autoplay(&self, active_playlist: &str) -> bool {
        self.error.is_none()
            && match self.autoplay {
                Autoplay::Off => false,
                Autoplay::Switch => true,
                Autoplay::Active | Autoplay::ActivePlay => self.playlist == active_playlist,
            }
    }

    pub(super) fn history_weight(&self) -> usize {
        1 + self.prefix.len()
    }

    pub fn snapshot(&self) -> Value {
        json!({"key":self.key, "url":self.url, "target":self.playlist, "count":self.prefix.len(), "error":self.error,
            "status": if self.error.is_some() {"error"} else if self.task.is_some() {"importing"} else {"waiting"}})
    }

    pub(super) fn park(
        imports: &mut Vec<Self>,
        keys: &HashSet<&str>,
        playlists: &HashSet<&str>,
    ) -> Vec<(usize, Self)> {
        let mut parked = Vec::new();
        for index in (0..imports.len()).rev() {
            let job = &imports[index];
            if keys.contains(job.key.as_str()) || playlists.contains(job.playlist.as_str()) {
                let mut job = imports.remove(index);
                job.task = None;
                job.autoplay = Autoplay::Off;
                parked.push((index, job));
            }
        }
        parked.reverse();
        parked
    }

    pub(super) fn restore(imports: &mut Vec<Self>, parked: Vec<(usize, Self)>) {
        for (index, job) in parked {
            imports.insert(index.min(imports.len()), job);
        }
    }
}

fn notice(message: String) -> Option<(String, Instant)> {
    Some((message, Instant::now() + Duration::from_secs(5)))
}

fn queue_target(target: &str) -> bool {
    matches!(target, "now" | "next" | "queue")
}
fn target_list(target: &str) -> &str {
    if queue_target(target) { "" } else { target }
}

fn create_import_list(lib: &mut Library, command: &Value) -> Result<(String, Option<String>)> {
    let name = text(command, "name").trim();
    if !name.is_empty() {
        return Ok((lib.add_list(name, vec![])?, None));
    }
    let title = source::clean_playlist_title(text(command, "_playlist_title"));
    let owner = source::clean_playlist_title(text(command, "_playlist_owner"));
    let complete = title.is_some() && owner.is_some();
    let name = title.map(|title| source::playlist_import_name(title, owner));
    let key = lib.add_list(name.as_deref().unwrap_or("YouTube playlist"), vec![])?;
    let auto_name = if complete {
        None
    } else {
        Some(lib.list(&key)?.name.clone())
    };
    Ok((key, auto_name))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Autoplay {
    Off,
    Active,
    // Legacy "Play now" targets the current playlist, not a saved list.
    ActivePlay,
    Switch,
}

impl Autoplay {
    fn intentional(self) -> bool {
        matches!(self, Self::ActivePlay | Self::Switch)
    }
}

#[derive(Clone, Copy)]
enum InsertPosition {
    End,
    Next,
    LegacyNext,
}

impl InsertPosition {
    fn resolve(self, lib: &Library, selector: &str) -> Result<(usize, bool)> {
        let items = lib.items_view(selector)?;
        if !matches!(self, Self::End) {
            if let Some(key) = lib.list_cursor(selector)
                && let Some(i) = items.iter().position(|item| item["key"] == key)
            {
                return Ok((i + 1, true));
            }
            if matches!(self, Self::LegacyNext) {
                return Ok((0, true));
            }
        }
        Ok((items.len(), false))
    }
}

struct AddIntent<'a> {
    target: &'a str,
    position: InsertPosition,
    autoplay: Autoplay,
}

impl<'a> AddIntent<'a> {
    fn new(command: &Value, target: &'a str, legacy_autoplay: bool) -> Self {
        let position = match text(command, "position") {
            "next" => InsertPosition::Next,
            "end" => InsertPosition::End,
            _ if matches!(target, "now" | "next") => InsertPosition::LegacyNext,
            _ => InsertPosition::End,
        };
        let autoplay = match command["play"].as_bool() {
            Some(true) => Autoplay::Switch,
            None if target == "now" => Autoplay::ActivePlay,
            None if legacy_autoplay => Autoplay::Active,
            _ => Autoplay::Off,
        };
        Self {
            target,
            position,
            autoplay,
        }
    }

    fn play_next(&self) -> bool {
        matches!(self.position, InsertPosition::Next)
            || (self.target == "next" && matches!(self.position, InsertPosition::LegacyNext))
    }
}

fn place_item(
    lib: &mut Library,
    imports: &mut [Import],
    selector: &str,
    (at, front): (usize, bool),
    origin: Option<usize>,
    item: Value,
) -> Result<()> {
    let list = lib.playlist_key(selector);
    let items = lib.items_view(selector)?;
    for (index, job) in imports
        .iter_mut()
        .enumerate()
        .filter(|(_, job)| job.playlist == list)
    {
        let follows = match origin {
            Some(origin) if index == origin => true,
            Some(origin) if index > origin => !job.front,
            _ => front,
        };
        job.slot.inserted(items, at, text(&item, "key"), follows);
    }
    lib.items(selector)?.insert(at, item);
    Ok(())
}

pub(super) struct KodiAdds {
    at: usize,
    items: Vec<KodiAdd>,
}

enum KodiAdd {
    Video { id: String, start: f64 },
    Import(String),
    Resume(usize),
}

struct KodiAdded {
    clips: Vec<String>,
    imports: Vec<String>,
    play: Option<String>,
    resumed: bool,
}

impl KodiAdds {
    fn prepare(
        lib: &Library,
        imports: &[Import],
        urls: Vec<String>,
        position: KodiPosition,
    ) -> Result<Self> {
        ensure!(
            !urls.is_empty() && urls.len() <= MAX_KODI_ADD,
            "Invalid item count"
        );
        let inserting = matches!(position, KodiPosition::Insert { .. });
        let at = match position {
            KodiPosition::Insert { before: Some(key) } => lib
                .queue
                .iter()
                .position(|item| item["key"] == key)
                .context("Destination missing")?,
            _ => lib.queue.len(),
        };
        let mut items = Vec::with_capacity(urls.len());
        let mut videos = 0;
        let mut jobs = 0;
        for url in urls {
            ensure!(url.len() <= 4096, "Link is too long");
            // Kodi accepts YouTube links only; do not enter the live URL parser.
            let mut link = source::parse(&url, false)?;
            if link["list"] == true {
                ensure!(!inserting, "Insert only supports individual videos");
                let Value::String(url) = link["url"].take() else {
                    bail!("Invalid playlist link");
                };
                if let Some(index) = imports
                    .iter()
                    .position(|job| job.playlist == lib.active_playlist && job.url == url)
                {
                    if !items
                        .iter()
                        .any(|item| matches!(item, KodiAdd::Resume(i) if *i == index))
                    {
                        items.push(KodiAdd::Resume(index));
                    }
                } else if !items
                    .iter()
                    .any(|item| matches!(item, KodiAdd::Import(existing) if existing == &url))
                {
                    jobs += 1;
                    items.push(KodiAdd::Import(url));
                }
            } else {
                videos += 1;
                let Value::String(id) = link["id"].take() else {
                    bail!("Invalid video link");
                };
                items.push(KodiAdd::Video {
                    id,
                    start: number(&link, "start"),
                });
            }
        }
        ensure!(
            imports.len() + jobs <= MAX_IMPORTS,
            "Too many playlist imports; cancel one before adding another"
        );
        let size = lib.size() + videos;
        ensure!(
            size <= LIMIT && (jobs == 0 || size < LIMIT),
            "Library is full"
        );
        Ok(Self { at, items })
    }

    fn commit(self, lib: &mut Library, pending: &mut Vec<Import>) -> KodiAdded {
        let Self { mut at, items } = self;
        let mut clips = Vec::new();
        let mut imports = Vec::new();
        let mut autoplay = lib.index().is_none();
        let mut play = None;
        let mut resumed = false;
        for item in items {
            match item {
                KodiAdd::Video { id, start } => {
                    let item = youtube_entry(lib, &id, start);
                    let key = text(&item, "key").to_owned();
                    place_item(lib, pending, "", (at, false), None, item)
                        .expect("the active queue always exists");
                    if autoplay {
                        play = Some(key.clone());
                        autoplay = false;
                    }
                    at += 1;
                    clips.push(key);
                }
                KodiAdd::Import(url) => {
                    let key = library::key();
                    pending.push(Import {
                        key: key.clone(),
                        url,
                        slot: Slot::at(&lib.queue, at),
                        prefix: Vec::new(),
                        first_playable: None,
                        playlist: lib.active_playlist.clone(),
                        auto_name: None,
                        autoplay: if autoplay {
                            Autoplay::Active
                        } else {
                            Autoplay::Off
                        },
                        front: false,
                        play_next: false,
                        task: None,
                        attempt: 0,
                        error: None,
                    });
                    imports.push(key);
                }
                KodiAdd::Resume(index) => {
                    let job = &mut pending[index];
                    resumed |= job.error.take().is_some();
                    imports.push(job.key.clone());
                }
            }
        }
        KodiAdded {
            clips,
            imports,
            play,
            resumed,
        }
    }
}

impl Controller {
    pub(super) fn prepare_kodi_add(
        &self,
        urls: Vec<String>,
        position: KodiPosition,
    ) -> Result<KodiAdds> {
        KodiAdds::prepare(&self.lib, &self.imports, urls, position)
    }

    pub(super) async fn commit_kodi_add(&mut self, plan: KodiAdds) -> (Value, Result<()>) {
        let KodiAdded {
            clips,
            imports,
            play,
            resumed,
        } = plan.commit(&mut self.lib, &mut self.imports);
        if resumed {
            self.import_notice = notice("Resuming playlist import".into());
        }
        let starting = play.is_some();
        let playback = if let Some(key) = play {
            self.select(key, None, false).await
        } else {
            Ok(())
        };
        if !clips.is_empty() {
            self.structural();
            if !starting {
                self.prefetch_queue_intent(false);
            }
        }
        (json!({"added_keys":clips, "import_keys":imports}), playback)
    }

    pub(super) async fn add(&mut self, command: &Value) -> Result<Value> {
        let create = command["op"] == "playlist_import";
        let target = command["target"]
            .as_str()
            .filter(|target| !target.is_empty())
            .unwrap_or("queue");
        let legacy_autoplay = matches!(target, "next" | "queue") && self.lib.index().is_none();
        let intent = AddIntent::new(command, target, legacy_autoplay);
        let playlist = create || command["playlist"] == true;
        if !playlist && let Some(url) = crate::live::parse(text(command, "url"))? {
            let item = crate::live::item(url, text(command, "name"))?;
            return self.insert_entry(item, &intent).await;
        }
        let link = source::parse(text(command, "url"), playlist)?;
        if link["list"] == true {
            let url = text(&link, "url");
            // An explicit append is passive even if a legacy queue alias
            // would normally start playback on an empty queue.
            let append_only = command["position"] == "end"
                && target != "now"
                && intent.autoplay != Autoplay::Switch;
            let autoplay = if create || append_only {
                Autoplay::Off
            } else {
                intent.autoplay
            };
            let playlist = self.lib.playlist_key(target_list(target));
            if !create
                && let Some(index) = self
                    .imports
                    .iter()
                    .position(|job| job.url == url && job.playlist == playlist)
            {
                let existing = &mut self.imports[index];
                let key = existing.key.clone();
                if existing.error.take().is_some() {
                    if append_only {
                        existing.autoplay = Autoplay::Off;
                    }
                    self.import_notice = notice("Resuming playlist import".into());
                }
                if autoplay.intentional() {
                    let selector = target_list(target);
                    let first = existing
                        .first_playable
                        .as_ref()
                        .filter(|key| {
                            self.lib.items_view(selector).is_ok_and(|items| {
                                items.iter().any(|item| {
                                    item["key"] == key.as_str() && !media::unavailable(item)
                                })
                            })
                        })
                        .cloned();
                    self.disarm_import_autoplay();
                    if let Some(first) = first {
                        let result = self.play_added(selector, first, false, true).await;
                        self.structural();
                        result?;
                    } else {
                        self.imports[index].autoplay = autoplay;
                    }
                }
                return Ok(json!({"key":key, "list":true}));
            }
            ensure!(
                self.imports.len() < MAX_IMPORTS,
                "Too many playlist imports; cancel one before adding another"
            );
            ensure!(self.lib.size() < LIMIT, "Library is full");
            let created;
            let mut auto_name = None;
            let target = if create {
                (created, auto_name) = create_import_list(&mut self.lib, command)?;
                self.structural();
                created.as_str()
            } else {
                target
            };
            let selector = target_list(target);
            let (index, front) = intent.position.resolve(&self.lib, selector)?;
            let slot = Slot::at(self.lib.items_view(selector)?, index);
            if autoplay.intentional() {
                self.disarm_import_autoplay();
            }
            let key = library::key();
            self.imports.push(Import {
                key: key.clone(),
                url: url.into(),
                slot,
                prefix: Vec::new(),
                first_playable: None,
                playlist: self.lib.playlist_key(selector).to_owned(),
                auto_name,
                autoplay,
                front,
                play_next: intent.play_next(),
                task: None,
                attempt: 0,
                error: None,
            });
            if create {
                return Ok(json!({"key":key, "playlist_key":target, "list":true}));
            }
            return Ok(json!({"key":key,"list":true}));
        }
        let item = youtube_entry(&self.lib, text(&link, "id"), number(&link, "start"));
        self.insert_entry(item, &intent).await
    }

    pub(super) async fn immich_video(&mut self, command: &Value) -> Result<Value> {
        let asset = &command["asset"];
        let scope = self.options.photos.scope();
        let album = text(asset, "album");
        ensure!(
            command["epoch"].as_u64() == Some(self.options.photos.epoch())
                && asset["type"] == "video"
                && valid_id(album)
                && valid_id(text(asset, "id"))
                && self.options.photos.permits(&scope, album),
            "This Immich video is no longer available"
        );
        let target =
            if let Some(playlist) = command["playlist"].as_str().filter(|key| !key.is_empty()) {
                self.lib.items_view(playlist)?;
                playlist
            } else if command["enqueue"] == true {
                "queue"
            } else {
                "now"
            };
        let intent = AddIntent::new(command, target, false);
        self.insert_entry(library::immich_item(asset, &scope), &intent)
            .await
    }

    pub(super) fn import_playlist(&mut self, command: &Value) -> Result<Value> {
        let trusted = &command["immich_import"];
        if trusted.is_object() {
            ensure!(
                trusted["epoch"].as_u64() == Some(self.options.photos.epoch())
                    && text(trusted, "scope") == self.options.photos.scope(),
                "Immich settings changed. Try importing again."
            );
        }
        let confirm = command["confirm"] == true;
        let result = self.lib.import(
            command["text"]
                .as_str()
                .context("Supply a JSON or M3U playlist document")?,
            confirm,
            trusted,
        )?;
        if confirm {
            self.structural();
        }
        Ok(result)
    }

    pub(super) async fn immich_changed(&mut self) -> Result<()> {
        self.prune_history_photos();
        let purged = self.lib.prune_photos(&self.options.photos);
        if purged {
            let removed_selection = self.lib.current.is_some() && self.lib.index().is_none();
            self.structural();
            if removed_selection {
                self.select_none().await?;
            }
        }
        Ok(())
    }

    async fn insert_entry(&mut self, item: Value, intent: &AddIntent<'_>) -> Result<Value> {
        ensure!(self.lib.size() < LIMIT, "Library is full");
        let selector = target_list(intent.target);
        let position = intent.position.resolve(&self.lib, selector)?;
        let key = text(&item, "key").to_owned();
        let prefetch =
            youtube(&item) && self.lib.playlist_key(selector) == self.lib.active_playlist;
        let direct_video = (intent.target == "now" || intent.autoplay == Autoplay::Switch)
            && (library::immich(&item) || library::live(&item));
        place_item(
            &mut self.lib,
            &mut self.imports,
            selector,
            position,
            None,
            item,
        )?;
        if intent.autoplay != Autoplay::Off {
            let result = self
                .play_added(
                    selector,
                    key.clone(),
                    direct_video,
                    intent.autoplay.intentional(),
                )
                .await;
            self.structural();
            result?;
        } else {
            self.structural();
            if prefetch {
                self.prefetch_queue_intent(intent.play_next());
            }
        }
        Ok(json!({"key":key}))
    }

    async fn play_added(
        &mut self,
        selector: &str,
        key: String,
        direct_video: bool,
        wake_tv: bool,
    ) -> Result<()> {
        if self.lib.playlist_key(selector) != self.lib.active_playlist {
            if self.soundtrack.has_playlist() {
                self.stop_slides().await?;
            }
            self.remember_position();
            let playlist = self.lib.playlist_key(selector).to_owned();
            self.lib.switch_playlist(&playlist)?;
            // The player position still belongs to the outgoing list.
            self.lib.current = None;
            if let Some(state) = self.lib.playback.get_mut(&playlist)
                && state.repeat == "one"
            {
                state.repeats = 0;
            }
        }
        if direct_video {
            self.direct_video = Some(key.clone());
        }
        if wake_tv {
            self.wake_tv_for_play();
        }
        self.select(key, None, false).await
    }

    pub(super) fn preview(&self, command: &Value) -> Result<Value> {
        if command["playlist"] != true
            && let Some(url) = crate::live::parse(text(command, "url"))?
        {
            let item = crate::live::item(url, "")?;
            return Ok(json!({"item":library::PublicItem(&item)}));
        }
        let link = source::parse(text(command, "url"), command["playlist"] == true)?;
        if link["list"] == true {
            return Ok(json!({"list":true,"playlist_id":link["id"],"title":"YouTube playlist"}));
        }
        let id = text(&link, "id");
        let mut item = library::entry(id, number(&link, "start"));
        inherit_metadata(&self.lib, id, &mut item);
        Ok(json!({"item":item}))
    }

    pub(super) fn disarm_import_autoplay(&mut self) {
        for job in &mut self.imports {
            job.autoplay = Autoplay::Off;
        }
    }

    pub(super) fn start_import(&mut self) -> bool {
        if self.imports.iter().any(|job| job.task.is_some()) {
            return false;
        }
        let Some(tool) = self.tool.clone() else {
            return false;
        };
        let Some(job) = self.imports.iter_mut().find(|job| job.error.is_none()) else {
            return false;
        };
        let tx = self.updates.clone();
        let key = job.key.clone();
        let url = job.url.clone();
        let prefix = job.prefix.clone();
        job.attempt += 1;
        let attempt = job.attempt;
        job.task = Some(Job(tokio::spawn(async move {
            let (items, mut input) = mpsc::channel(16);
            let extract = source::playlist(&tool, &url, items);
            tokio::pin!(extract);
            let mut result = None;
            let mut seen = 0;
            let result = loop {
                tokio::select! {
                    finished = &mut extract, if result.is_none() => result = Some(finished),
                    item = input.recv() => match item {
                        Some(item) if seen < prefix.len() => {
                            if item["id"] != prefix[seen] { break Err(anyhow::anyhow!("Playlist changed since the interrupted import; cancel it and add the playlist again")); }
                            seen += 1;
                        }
                        Some(_) if seen >= MAX_ITEMS => break Ok(true),
                        Some(item) => {
                            seen += 1;
                            if tx.send(Update::ImportItem(key.clone(), attempt, item)).await.is_err() {return;}
                        }
                        None => {
                            let finished = match result.take() { Some(result) => result, None => extract.await };
                            break finished.and_then(|()| {
                                ensure!(seen >= prefix.len(), "Playlist changed since the interrupted import; cancel it and add it again");
                                ensure!(seen > 0, "Playlist contained no videos");
                                Ok(false)
                            });
                        }
                    }
                }
            };
            let _ = tx.send(Update::ImportDone(key, attempt, result)).await;
        })));
        true
    }

    pub(super) async fn import_item(
        &mut self,
        key: &str,
        attempt: u64,
        mut item: Value,
    ) -> Result<()> {
        let Some(index) = self
            .imports
            .iter()
            .position(|j| j.key == key && j.attempt == attempt && j.task.is_some())
        else {
            return Ok(());
        };
        if self.lib.size() >= LIMIT {
            self.import_done(
                key,
                attempt,
                Err(anyhow::anyhow!(
                    "Library is full. Free space and add the same link to resume."
                )),
            );
            return Ok(());
        }
        let entry_key = library::key();
        item["key"] = json!(entry_key);
        let id = text(&item, "id").to_owned();
        for known in known_items(&self.lib, &id) {
            fill_video_details(&mut item, known);
        }
        let job = &mut self.imports[index];
        let queue = job.playlist == self.lib.active_playlist;
        if let Some(Value::String(title)) = item
            .as_object_mut()
            .and_then(|item| item.remove("_playlist_name"))
            && let Some(placeholder) = job.auto_name.take()
        {
            self.lib
                .apply_import_title(&job.playlist, &placeholder, &title)?;
        }
        let play_next = job.play_next;
        let playable = !media::unavailable(&item);
        if playable && job.first_playable.is_none() {
            job.first_playable = Some(entry_key.clone());
        }
        let start = playable && job.will_autoplay(&self.lib.active_playlist);
        let wake_tv = job.autoplay.intentional();
        if start {
            job.autoplay = Autoplay::Off;
        }
        job.prefix.push(id);
        let playlist = job.playlist.clone();
        let position = (job.slot.index(self.lib.items_view(&playlist)?), job.front);
        let boundary = (job.slot.after.clone(), job.slot.before.clone());
        place_item(
            &mut self.lib,
            &mut self.imports,
            &playlist,
            position,
            Some(index),
            item,
        )?;
        let before = start.then(|| self.history_import_playback(&playlist));
        let selection = if start {
            self.play_added(&playlist, entry_key.clone(), false, wake_tv)
                .await
        } else {
            Ok(())
        };
        self.structural();
        self.history_import_item(key, &playlist, &entry_key, before, boundary);
        selection?;
        if queue && !start {
            self.prefetch_queue_intent(play_next);
        }
        Ok(())
    }

    pub(super) fn import_done(&mut self, key: &str, attempt: u64, result: Result<bool>) {
        let Some(index) = self
            .imports
            .iter()
            .position(|j| j.key == key && j.attempt == attempt && j.task.is_some())
        else {
            return;
        };
        let job = &mut self.imports[index];
        job.task = None;
        let message = match result {
            Ok(limited) => {
                let count = self.imports.remove(index).prefix.len();
                if limited {
                    format!("Import stopped at the {MAX_ITEMS}-video limit")
                } else {
                    format!("Imported {count} videos")
                }
            }
            Err(error) => {
                let error = media::diagnostic(&error);
                job.error = Some(error.clone());
                format!("Playlist import interrupted: {error}. Add the same link to resume.")
            }
        };
        self.import_notice = notice(message);
    }

    pub(super) fn cancel_import(&mut self, key: &str) -> Result<()> {
        let index = self
            .imports
            .iter()
            .position(|job| job.key == key)
            .context("Import not found")?;
        self.imports.remove(index);
        self.import_notice = notice("Import cancelled; any videos already added were kept".into());
        Ok(())
    }

    pub(super) async fn prepare_playlist_detach(&mut self) -> Result<()> {
        if self.soundtrack.has_playlist() {
            self.stop_slides().await?;
        }
        self.remember_position();
        self.unload().await
    }

    pub(super) fn finish_playlist_detach(&mut self) {
        self.reset_session();
        self.message.clear();
        self.direct_video = None;
        self.paused = true;
        let position = self
            .current()
            .and_then(|item| item["resume"].as_f64())
            .unwrap_or_else(|| self.start_offset());
        let status = if self.current().is_some() {
            Status::Paused
        } else {
            Status::Idle
        };
        self.passive(Phase::Selected, status, position);
    }

    pub(super) async fn clear_queue(&mut self, selector: &str) -> Result<()> {
        let playlist = self.lib.playlist_key(selector).to_owned();
        self.lib.items_view(selector)?;
        if playlist == self.lib.active_playlist {
            self.select_none().await?;
        }
        self.lib
            .items(selector)
            .expect("validated playlist")
            .clear();
        self.imports.retain(|job| job.playlist != playlist);
        if let Some(state) = self.lib.playback.get_mut(&playlist) {
            state.current = None;
            state.repeats = 0;
        }
        self.structural();
        Ok(())
    }

    fn reserve_before_append(&mut self, selector: &str, from: usize) -> Result<()> {
        let list = self.lib.playlist_key(selector);
        let items = self.lib.items_view(selector)?;
        if let Some(first) = items.get(from) {
            for job in self.imports.iter_mut().filter(|job| job.playlist == list) {
                job.slot
                    .inserted(&items[..from], from, text(first, "key"), false);
            }
        }
        Ok(())
    }

    pub(super) async fn edit_list(&mut self, command: &Value) -> Result<Value> {
        let op = text(command, "op");
        let key = text(command, "key");
        let playlist = text(command, "playlist");
        let mut old_index = self.lib.index();
        let wanted = self.phase.wants_media();
        let paused = self.paused;
        let result = match op {
            "move" => {
                let keys = move_keys(command)?;
                if !self.lib.reorder(
                    playlist,
                    &keys,
                    command["before"].as_str(),
                    command["revision"].as_u64(),
                )? {
                    return Ok(json!({}));
                }
                json!({})
            }
            "copy" => {
                let target = text(command, "target");
                ensure!(!target.is_empty(), "Choose a destination");
                let destination = if target == "queue" { "" } else { target };
                let keys = requested_keys(command)?;
                ensure!(
                    self.lib.playlist_key(playlist) != self.lib.playlist_key(destination),
                    "Choose a different playlist"
                );
                let from = self.lib.items_view(destination)?.len();
                if command["move"] == true {
                    let active = self.lib.playlist_key(playlist) == self.lib.active_playlist;
                    let before =
                        transfer_entries(&mut self.lib, playlist, destination, &keys, old_index)?;
                    if active && let Some(index) = &mut old_index {
                        *index -= before;
                    }
                } else {
                    copy_entries(&mut self.lib, playlist, destination, &keys)?;
                }
                self.reserve_before_append(destination, from)?;
                json!({"count":keys.len()})
            }
            "remove_many" => {
                let keys = requested_keys(command)?;
                let entries = remove_entries(&mut self.lib, playlist, &keys)?;
                if self.lib.playlist_key(playlist) == self.lib.active_playlist
                    && let Some(index) = &mut old_index
                {
                    *index -= entries.partition_point(|(p, _)| p < index);
                }
                json!({"count":keys.len()})
            }
            "remove" => {
                let items = self.lib.items(playlist)?;
                let index = items
                    .iter()
                    .position(|i| text(i, "key") == key)
                    .context("Entry missing")?;
                items.remove(index);
                json!({})
            }
            "playlist_delete" => {
                let active = self.lib.active_playlist == key;
                if active {
                    self.prepare_playlist_detach().await?;
                }
                self.lib.remove_playlist(key)?;
                if active {
                    self.finish_playlist_detach();
                }
                json!({})
            }
            "playlist_duplicate" => {
                let list = self.lib.list(key)?;
                let name = list.name.clone();
                let items = portable_copies(self.lib.items_view(key)?);
                json!({"key":self.lib.add_list(&name, items)?})
            }
            "playlist_enqueue" => {
                ensure!(
                    key != self.lib.active_playlist,
                    "This playlist is already active"
                );
                let incoming = portable_copies(self.lib.items_view(key)?);
                ensure!(!incoming.is_empty(), "Playlist is empty");
                let replace = command["replace"] == true;
                ensure!(
                    self.lib.size() + incoming.len()
                        <= LIMIT + if replace { self.lib.queue.len() } else { 0 },
                    "Library is full"
                );
                if replace {
                    self.imports
                        .retain(|job| job.playlist != self.lib.active_playlist);
                    self.lib.queue = incoming.into();
                    self.lib.active_playback_mut().repeats = 0;
                } else {
                    let from = self.lib.queue.len();
                    self.lib.queue.extend(incoming);
                    self.reserve_before_append("", from)?;
                }
                json!({})
            }
            "playlist_rename" => {
                let result = self.lib.edit(command)?;
                if let Some(job) = self
                    .imports
                    .iter_mut()
                    .find(|job| job.playlist == key && job.auto_name.is_some())
                {
                    job.auto_name = None;
                }
                result
            }
            _ => self.lib.edit(command)?,
        };
        if matches!(op, "remove" | "remove_many") || (op == "copy" && command["move"] == true) {
            self.lib.clear_missing_cursor(playlist)?;
        }
        let selection = if (self.lib.current.is_some() && self.lib.index().is_none())
            || (wanted && op == "playlist_enqueue" && command["replace"] == true)
        {
            let from = if op == "playlist_enqueue" {
                0
            } else {
                old_index.unwrap_or_default().min(self.lib.queue.len())
            };
            let next = self.lib.queue[from..]
                .iter()
                .chain(self.lib.queue[..from].iter().rev())
                .find(|i| !media::unavailable(i))
                .map(|i| text(i, "key").to_owned());
            match next {
                Some(key) if wanted => self.select(key, None, paused).await,
                _ => self.select_none().await,
            }
        } else {
            Ok(())
        };
        self.structural();
        selection?;
        if op == "playlist_enqueue"
            || (op == "copy"
                && self.lib.playlist_key(target_list(text(command, "target")))
                    == self.lib.active_playlist)
        {
            self.prefetch_queue_intent(false);
        }
        Ok(result)
    }

    pub(super) async fn next(&mut self, source: NextSource) -> Result<()> {
        let current = self.lib.index();
        let eof = source == NextSource::Eof;
        let chosen = match source {
            NextSource::Osd => self.order.osd_step(&self.lib, current),
            _ => self.order.step(&self.lib, eof, current),
        };
        if eof {
            if let Some(index) = current {
                let item = &mut self.lib.queue[index];
                let start = number(item, "start");
                library::set_resume(item, start);
            }
            // select() normally remembers the outgoing position. An ended clip
            // has no remaining position to resume, even when it repeats.
            self.lib.current = None;
        }
        let Some((index, advance)) = chosen else {
            if eof {
                let playback = self.lib.active_playback_mut();
                playback.current = None;
                playback.repeats = 0;
                self.disarm_import_autoplay();
                return self.select_none().await;
            }
            if source == NextSource::Osd {
                return Ok(());
            }
            bail!("There are no more playable entries in the queue");
        };
        let item = &self.lib.queue[index];
        let key = text(item, "key").to_owned();
        // Manual Next can also wrap (notably a single-item list). Starting
        // a new pass must never seek back to the just-interrupted position.
        let restart = advance != Advance::Next
            || (eof
                && self
                    .lib
                    .playback
                    .get(&self.lib.active_playlist)
                    .is_some_and(|p| p.repeat == "all" && p.repeats > 0));
        let position = restart.then(|| number(item, "start"));
        if matches!(advance, Advance::RepeatOne | Advance::RepeatAll { .. }) {
            let playback = self.lib.active_playback_mut();
            playback.repeats = playback.repeats.saturating_add(1);
        } else if advance == Advance::Next
            && let Some(playback) = self.lib.playback.get_mut(&self.lib.active_playlist)
            && playback.repeat == "one"
        {
            playback.repeats = 0;
        }
        let reshuffle = advance == (Advance::RepeatAll { reshuffle: true });
        if reshuffle {
            self.order.reshuffle(&mut self.lib.queue, index);
        }
        let result = self.select(key, position, false).await;
        if reshuffle {
            self.structural();
        }
        result
    }
}

fn known_items<'a>(lib: &'a Library, id: &'a str) -> impl Iterator<Item = &'a Value> {
    lib.all_items()
        .filter(move |item| item["id"] == id && youtube(item))
}

fn inherit_metadata(lib: &Library, id: &str, item: &mut Value) -> bool {
    let mut found = false;
    for known in known_items(lib, id) {
        if !found && known["title"] != id {
            copy_metadata(item, known);
            found = true;
        } else {
            fill_video_details(item, known);
        }
    }
    found
}

pub(super) fn youtube_entry(lib: &Library, id: &str, start: f64) -> Value {
    let mut item = library::entry(id, start);
    if !inherit_metadata(lib, id, &mut item) {
        crate::server::apply_cached_preview_metadata(&mut item);
    }
    item
}

pub(super) fn move_keys(command: &Value) -> Result<HashSet<&str>> {
    match (command["key"].as_str(), command["keys"].as_array()) {
        (Some(key), None) => Ok(HashSet::from([key])),
        (None, Some(_)) => requested_keys(command),
        _ => anyhow::bail!("Supply either key or keys"),
    }
}

fn requested_keys(command: &Value) -> Result<HashSet<&str>> {
    let keys = command["keys"].as_array().context("Expected entry keys")?;
    ensure!(!keys.is_empty(), "Select at least one entry");
    let mut selected = HashSet::with_capacity(keys.len());
    for key in keys {
        let key = key.as_str().context("Invalid entry key")?;
        ensure!(selected.insert(key), "Duplicate entry key");
    }
    Ok(selected)
}

fn copy_entries(
    lib: &mut Library,
    source: &str,
    destination: &str,
    keys: &HashSet<&str>,
) -> Result<()> {
    ensure!(lib.size() + keys.len() <= LIMIT, "Library is full");
    let selected = lib
        .items(source)?
        .iter()
        .filter(|item| keys.contains(text(item, "key")));
    let mut count = 0;
    for item in selected.clone() {
        ensure!(item["local"] != true, "Local entries cannot be copied");
        count += 1;
    }
    ensure!(count == keys.len(), "Entry missing");

    let mut copies = Vec::with_capacity(count);
    copies.extend(selected.map(|item| portable_copy(item, library::key())));
    lib.items(destination)?.append(&mut copies);
    Ok(())
}

// Validate both lists before removing anything. Moving preserves entry identity
// and requires no extra library capacity.
fn transfer_entries(
    lib: &mut Library,
    source: &str,
    destination: &str,
    keys: &HashSet<&str>,
    current: Option<usize>,
) -> Result<usize> {
    ensure!(
        lib.playlist_key(source) != lib.playlist_key(destination),
        "Choose a different playlist"
    );
    lib.items_view(destination)?;
    ensure!(
        !lib.items_view(source)?
            .iter()
            .any(|i| keys.contains(text(i, "key"))
                && (i["local"] == true || i["presentation_music"] == true)),
        "Temporary entries cannot be moved between playlists"
    );
    let removed = remove_entries(lib, source, keys)?;
    let before = removed.partition_point(|(index, _)| *index < current.unwrap_or(0));
    lib.items(destination)?
        .extend(removed.into_iter().map(|(_, item)| item));
    Ok(before)
}

fn remove_entries(
    lib: &mut Library,
    playlist: &str,
    keys: &HashSet<&str>,
) -> Result<Vec<(usize, Value)>> {
    let items = lib.items(playlist)?;
    ensure!(
        items
            .iter()
            .filter(|item| keys.contains(text(item, "key")))
            .count()
            == keys.len(),
        "Entry missing"
    );
    let mut removed = Vec::with_capacity(keys.len());
    let mut index = 0;
    items.retain_mut(|item| {
        let keep = !keys.contains(text(item, "key"));
        if !keep {
            removed.push((index, std::mem::take(item)));
        }
        index += 1;
        keep
    });
    Ok(removed)
}

fn portable_copies(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter(|i| i["local"] != true)
        .map(|item| portable_copy(item, library::key()))
        .collect()
}

pub(super) fn music_items(items: &[Value]) -> Vec<Value> {
    items
        .iter()
        .filter(|item| youtube(item) && !media::unavailable(item))
        .map(|item| portable_copy(item, library::key()))
        .collect()
}

fn portable_copy(item: &Value, key: String) -> Value {
    let mut copy = item.clone();
    copy["key"] = Value::String(key);
    for field in ["presentation_music", "resume", "plays"] {
        copy.as_object_mut().unwrap().remove(field);
    }
    if !media::unavailable(item) {
        copy["status"] = json!("queued");
    }
    copy
}

fn fill_video_details(item: &mut Value, known: &Value) {
    for key in VIDEO_DETAIL_FIELDS {
        if item[key].is_null()
            && let Some(value) = known.get(key).filter(|v| !v.is_null())
        {
            item[key] = value.clone();
        }
    }
}

pub(super) fn copy_metadata(item: &mut Value, known: &Value) {
    if !youtube(item) {
        return;
    }
    for key in ["title", "channel", "duration", "thumbnail", "status"] {
        if let Some(value) = known.get(key) {
            item[key] = value.clone();
        }
    }
    for key in VIDEO_DETAIL_FIELDS {
        if let Some(value) = known.get(key).filter(|v| !v.is_null()) {
            item[key] = value.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{immich::Photos, library::Playlist};

    #[test]
    fn kodi_middle_insert_rejects_the_whole_group_before_editing_a_saved_list() {
        let first = "https://www.youtube.com/watch?v=abcdefghijk";
        let second = "https://www.youtube.com/watch?v=bcdefghijkl";
        let list = "https://www.youtube.com/playlist?list=PLabcdefghij";
        let mut lib = Library::default();
        let original_list = lib.active_playlist.clone();
        let saved = lib
            .add_list(
                "Saved",
                vec![
                    json!({"key":"left","id":"left"}),
                    json!({"key":"right","id":"right"}),
                ],
            )
            .unwrap();
        lib.switch_playlist(&saved).unwrap();
        lib.current = Some("left".into());

        let mut jobs = Vec::new();
        let mut insert = |lib: &mut Library, second: &str, before: &str| -> Result<KodiAdded> {
            let position = KodiPosition::Insert {
                before: Some(before.into()),
            };
            let plan = KodiAdds::prepare(lib, &jobs, vec![first.into(), second.into()], position)?;
            Ok(plan.commit(lib, &mut jobs))
        };
        let original = lib.queue.as_slice().to_vec();
        *lib.items(&original_list).unwrap() = vec![Value::Null; LIMIT - 3].into();
        assert!(insert(&mut lib, second, "right").is_err());
        lib.items(&original_list).unwrap().clear();
        assert!(insert(&mut lib, list, "right").is_err());
        assert!(insert(&mut lib, "http://192.168.0.5/live", "right").is_err());
        assert!(insert(&mut lib, second, "missing").is_err());
        assert_eq!(lib.queue.as_slice(), original.as_slice());
        assert_eq!(lib.current.as_deref(), Some("left"));

        let added = insert(&mut lib, second, "right").unwrap();
        assert_eq!(
            lib.queue
                .iter()
                .map(|item| text(item, "id"))
                .collect::<Vec<_>>(),
            ["left", "abcdefghijk", "bcdefghijkl", "right"]
        );
        assert_eq!(lib.current.as_deref(), Some("left"));
        assert!(added.play.is_none());
        assert!(jobs.is_empty());
    }

    #[test]
    fn kodi_batch_imports_keep_their_slots_between_direct_additions() {
        let mut lib = Library::default();
        let mut jobs = Vec::new();
        let urls = [
            "https://www.youtube.com/playlist?list=PLabcdefghij",
            "https://www.youtube.com/watch?v=abcdefghijk",
            "https://www.youtube.com/playlist?list=PLbcdefghijk",
            "https://www.youtube.com/watch?v=bcdefghijkl",
        ];
        let plan = KodiAdds::prepare(
            &lib,
            &jobs,
            urls.map(str::to_owned).into(),
            KodiPosition::Append,
        )
        .unwrap();
        let added = plan.commit(&mut lib, &mut jobs);
        let first = text(&lib.queue[0], "key").to_owned();
        let second = text(&lib.queue[1], "key").to_owned();
        assert_eq!(added.play.as_deref(), Some(first.as_str()));

        import_clip(&mut lib, &mut jobs, 0, "from-first");
        import_clip(&mut lib, &mut jobs, 0, "from-first-again");
        import_clip(&mut lib, &mut jobs, 1, "from-second");
        assert_eq!(
            lib.queue
                .iter()
                .map(|item| text(item, "key"))
                .collect::<Vec<_>>(),
            [
                "from-first",
                "from-first-again",
                first.as_str(),
                "from-second",
                second.as_str(),
            ]
        );
    }

    #[test]
    fn preview_owner_and_title_name_empty_imports_with_bounded_unique_names() {
        let mut lib = Library::default();
        let owner = "日".repeat(120);
        let title = "🎵".repeat(120);
        let prefix = format!("{} - ", "日".repeat(59));
        lib.add_list(&format!("{prefix}{}", "🎵".repeat(58)), vec![])
            .unwrap();
        let (key, auto_name) = create_import_list(
            &mut lib,
            &json!({"_playlist_owner":owner,"_playlist_title":title}),
        )
        .unwrap();
        let list = lib.list(&key).unwrap();
        assert_eq!(list.name, format!("{prefix}{} (2)", "🎵".repeat(54)));
        assert!(list.items.is_empty());
        assert!(auto_name.is_none());

        let owner = "日".repeat(120);
        let command = json!({"_playlist_owner":owner,"_playlist_title":"音"});
        create_import_list(&mut lib, &command).unwrap();
        let (duplicate, _) = create_import_list(&mut lib, &command).unwrap();
        assert_eq!(
            lib.list(&duplicate).unwrap().name,
            format!("{} - 音 (2)", "日".repeat(110))
        );
    }

    #[test]
    fn preview_names_do_not_repeat_the_owner_and_partial_names_can_be_upgraded() {
        let mut lib = Library::default();
        let (key, _) = create_import_list(
            &mut lib,
            &json!({"_playlist_owner":"Artist","_playlist_title":"Artist - Albums"}),
        )
        .unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "Artist - Albums");

        let (key, auto_name) =
            create_import_list(&mut lib, &json!({"_playlist_title":"Songs"})).unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "Songs");
        lib.apply_import_title(&key, &auto_name.unwrap(), "Artist - Songs")
            .unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "Artist - Songs");
    }

    #[test]
    fn delayed_youtube_titles_are_unique_and_never_replace_a_user_rename() {
        let mut lib = Library::default();
        lib.add_list("Artist - Songs", vec![]).unwrap();
        let (key, auto_name) = create_import_list(&mut lib, &json!({})).unwrap();
        let auto_name = auto_name.unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "YouTube playlist");
        lib.apply_import_title(&key, &auto_name, "Artist - Songs")
            .unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "Artist - Songs (2)");

        let (key, auto_name) = create_import_list(
            &mut lib,
            &json!({"_playlist_title":"\t","_playlist_owner":"Artist"}),
        )
        .unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "YouTube playlist");
        lib.list(&key).unwrap().name = "My songs".into();
        lib.apply_import_title(&key, &auto_name.unwrap(), "Later")
            .unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "My songs");

        let (key, auto_name) = create_import_list(
            &mut lib,
            &json!({"name":"My label", "_playlist_title":"Songs", "_playlist_owner":"Artist"}),
        )
        .unwrap();
        assert_eq!(lib.list(&key).unwrap().name, "My label");
        assert!(auto_name.is_none());
    }

    #[test]
    fn sparse_metadata_combines_with_known_details_without_inventing_counts() {
        let mut item = json!({"upload_date":"2024-02-29","view_count":700});
        fill_video_details(
            &mut item,
            &json!({"view_count":650,"like_count":0,"dislike_count":2}),
        );
        assert_eq!(
            item,
            json!({"upload_date":"2024-02-29","view_count":700,"like_count":0,"dislike_count":2})
        );
        copy_metadata(&mut item, &json!({"view_count":720,"like_count":null}));
        assert_eq!(
            item,
            json!({"upload_date":"2024-02-29","view_count":720,"like_count":0,"dislike_count":2})
        );
    }

    #[test]
    fn copying_clips_appends_fresh_entries_in_source_order_without_selecting_them() {
        let original = vec![
            json!({"key":"first","id":"abcdefghijk","title":"Clip","channel":"Creator",
                "duration":120,"thumbnail":"https://i.ytimg.com/vi/abcdefghijk/mqdefault.jpg",
                "start":12.5,"status":"playing","upload_date":"2024-02-29","view_count":700,
                "like_count":60,"dislike_count":0}),
            json!({"key":"skipped","id":"ABCDEFGHIJK","status":"queued"}),
            json!({"key":"last","id":"01234567890","title":"A private video","status":"private"}),
        ];
        let existing = json!({"key":"current","id":"abcdefghijk"});
        let mut lib = Library {
            queue: vec![existing.clone()].into(),
            current: Some("current".into()),
            ..Library::default()
        };
        let saved = lib.add_list("Saved", original.clone()).unwrap();
        let request = json!({"keys":["last","first"]});
        copy_entries(&mut lib, &saved, "", &requested_keys(&request).unwrap()).unwrap();

        assert_eq!(lib.current.as_deref(), Some("current"));
        assert_eq!(lib.items_view(&saved).unwrap(), original);
        let mut first = original[0].clone();
        first["key"] = lib.queue[1]["key"].clone();
        first["status"] = json!("queued");
        let mut last = original[2].clone();
        last["key"] = lib.queue[2]["key"].clone();
        assert_eq!(lib.queue.as_slice(), [existing, first, last]);
        let all_keys: HashSet<_> = lib
            .queue
            .iter()
            .chain(&original)
            .map(|item| text(item, "key"))
            .collect();
        assert_eq!(all_keys.len(), 6);
    }

    #[test]
    fn private_videos_can_be_enqueued_but_never_used_as_youtube_background_music() {
        let photo = library::immich_item(
            &json!({"album":"f8ba57e0-1c9a-410e-8a8b-7990af171afb",
                   "id":"bf0aad72-7ecb-4996-a4de-225820a00848","title":"Home video"}),
            "current_scope",
        );
        let mut song = library::entry("0123456789A", 9.);
        song["presentation_music"] = json!(true);
        let mut unavailable = library::entry("0123456789B", 0.);
        unavailable["status"] = json!("private");
        let playlist = [
            photo.clone(),
            song.clone(),
            unavailable,
            json!({"local":true}),
        ];
        let enqueued = portable_copies(&playlist);
        assert_eq!(enqueued[0]["album"], photo["album"]);
        assert_eq!(enqueued[0]["scope"], photo["scope"]);
        assert_ne!(enqueued[0]["key"], photo["key"]);
        let [music]: [Value; 1] = music_items(&playlist).try_into().unwrap();
        assert_eq!(music["id"], song["id"]);
        assert_eq!(music["start"], 9.);
        assert_ne!(music["key"], song["key"]);
        assert!(music.get("presentation_music").is_none());
    }

    #[test]
    fn disconnect_removes_only_private_entries() {
        let photo = library::immich_item(
            &json!({"album":"f8ba57e0-1c9a-410e-8a8b-7990af171afb",
                   "id":"bf0aad72-7ecb-4996-a4de-225820a00848"}),
            "disconnected_scope",
        );
        let youtube = library::entry("0123456789A", 0.);
        let mut lib = Library::default();
        lib.queue = vec![photo.clone(), youtube.clone()].into();
        let list = lib
            .add_list("Mixed", vec![photo.clone(), youtube.clone()])
            .unwrap();
        let photos = Photos::default();
        assert!(lib.prune_photos(&photos));
        assert_eq!(lib.queue.as_slice(), [youtube.clone()]);
        assert_eq!(lib.list(&list).unwrap().items.as_slice(), [youtube]);
    }

    #[test]
    fn transfer_is_atomic_at_capacity_and_preserves_order() {
        let original = vec![
            json!({"key":"a","start":32}),
            json!({"key":"b"}),
            json!({"key":"c"}),
        ];
        let mut lib = Library {
            queue: original.clone().into(),
            active_playlist: "from".into(),
            playlists: vec![
                Playlist {
                    key: "from".into(),
                    name: "From".into(),
                    items: Default::default(),
                },
                Playlist {
                    key: "to".into(),
                    name: "To".into(),
                    items: Default::default(),
                },
                Playlist {
                    key: "full".into(),
                    name: "Full".into(),
                    items: vec![Value::Null; LIMIT - original.len()].into(),
                },
            ],
            ..Library::default()
        };
        let keys = HashSet::from(["c", "a"]);
        assert!(
            transfer_entries(
                &mut lib,
                "from",
                "to",
                &HashSet::from(["a", "missing"]),
                None
            )
            .is_err()
        );
        assert!(transfer_entries(&mut lib, "from", "missing", &keys, None).is_err());
        assert_eq!(lib.queue.as_slice(), original);
        assert_eq!(
            transfer_entries(&mut lib, "from", "to", &keys, Some(2)).unwrap(),
            1
        );
        assert_eq!(lib.queue.as_slice(), [original[1].clone()]);
        assert_eq!(
            lib.playlists[1].items.as_slice(),
            [original[0].clone(), original[2].clone()]
        );
    }

    #[test]
    fn a_failed_copy_does_not_append_any_of_the_requested_clips() {
        let original = vec![json!({"key":"video"}), json!({"key":"local","local":true})];
        let mut lib = Library {
            queue: original.clone().into(),
            ..Library::default()
        };
        let saved = lib.add_list("Saved", vec![]).unwrap();
        for (request, destination, message) in [
            (
                json!({"keys":["video","missing"]}),
                saved.as_str(),
                "Entry missing",
            ),
            (
                json!({"keys":["video","local"]}),
                saved.as_str(),
                "Local entries cannot be copied",
            ),
            (json!({"keys":["video"]}), "missing", "Playlist not found"),
        ] {
            let keys = requested_keys(&request).unwrap();
            assert_eq!(
                copy_entries(&mut lib, "", destination, &keys)
                    .unwrap_err()
                    .to_string(),
                message
            );
            assert!(lib.items_view(&saved).unwrap().is_empty());
            assert_eq!(lib.queue.as_slice(), original);
        }

        // Two selected clips but room for only one.
        lib.queue[1] = json!({"key":"second"});
        lib.queue.resize_with(LIMIT - 1, || Value::Null);
        let request = json!({"keys":["video","second"]});
        let keys = requested_keys(&request).unwrap();
        assert_eq!(
            copy_entries(&mut lib, "", &saved, &keys)
                .unwrap_err()
                .to_string(),
            "Library is full"
        );
        assert_eq!(lib.queue.len(), LIMIT - 1);
        assert!(lib.items_view(&saved).unwrap().is_empty());
        let request = json!({"keys":["video"]});
        copy_entries(&mut lib, "", &saved, &requested_keys(&request).unwrap()).unwrap();
        assert_eq!(lib.size(), LIMIT);
    }

    #[test]
    fn batch_removal_validates_all_keys_before_removing_from_the_selected_list() {
        let original: Vec<_> = ["a", "b", "c", "d", "e"]
            .map(|key| json!({"key":key}))
            .into();
        let mut lib = Library {
            queue: vec![json!({"key":"a"})].into(),
            current: Some("a".into()),
            ..Library::default()
        };
        let saved = lib.add_list("Saved", original.clone()).unwrap();
        let duplicated = json!({"keys":["a","a"]});
        assert_eq!(
            requested_keys(&duplicated).unwrap_err().to_string(),
            "Duplicate entry key"
        );
        let missing = json!({"keys":["a","missing"]});
        let keys = requested_keys(&missing).unwrap();
        assert_eq!(
            remove_entries(&mut lib, &saved, &keys)
                .unwrap_err()
                .to_string(),
            "Entry missing"
        );
        assert_eq!(lib.items_view(&saved).unwrap(), original);

        let selected = json!({"keys":["e","b","a"]});
        let keys = requested_keys(&selected).unwrap();
        let removed = remove_entries(&mut lib, &saved, &keys).unwrap();
        assert_eq!(lib.current.as_deref(), Some("a"));
        assert_eq!(lib.queue.as_slice(), &original[..1]);
        assert_eq!(lib.items_view(&saved).unwrap(), &original[2..4]);
        assert_eq!(removed.iter().map(|e| e.0).collect::<Vec<_>>(), [0, 1, 4]);
    }

    fn reserve_import(lib: &Library, selector: &str, position: InsertPosition) -> Import {
        let (at, front) = position.resolve(lib, selector).unwrap();
        Import {
            key: String::new(),
            url: String::new(),
            slot: Slot::at(lib.items_view(selector).unwrap(), at),
            prefix: Vec::new(),
            first_playable: None,
            playlist: lib.playlist_key(selector).into(),
            auto_name: None,
            autoplay: Autoplay::Off,
            front,
            play_next: false,
            task: None,
            attempt: 0,
            error: None,
        }
    }

    fn import_clip(lib: &mut Library, jobs: &mut [Import], index: usize, key: &str) {
        let playlist = jobs[index].playlist.clone();
        let at = jobs[index].slot.index(lib.items_view(&playlist).unwrap());
        let front = jobs[index].front;
        place_item(
            lib,
            jobs,
            &playlist,
            (at, front),
            Some(index),
            json!({"key":key}),
        )
        .unwrap();
    }

    #[test]
    fn explicit_next_uses_only_the_destination_cursor_and_defaults_to_end() {
        let clips = |keys: &[&str]| {
            keys.iter()
                .map(|key| json!({"key":key}))
                .collect::<Vec<_>>()
        };
        let mut lib = Library {
            active_playlist: "playing".into(),
            current: Some("a".into()),
            queue: clips(&["a", "b"]).into(),
            playlists: vec![Playlist {
                key: "playing".into(),
                name: "Playing".into(),
                items: Default::default(),
            }],
            ..Library::default()
        };
        let other = lib.add_list("Other", clips(&["c", "d", "e"])).unwrap();
        let saved = lib.add_list("Saved", clips(&["f", "g"])).unwrap();
        lib.playback.entry(other.clone()).or_default().current = Some("d".into());
        lib.playback.entry(saved.clone()).or_default().current = Some("missing".into());

        let position = |lib: &Library, target| {
            let intent = AddIntent::new(&json!({"position":"next"}), target, false);
            assert!(intent.autoplay == Autoplay::Off);
            intent.position.resolve(lib, target).unwrap().0
        };
        assert_eq!(position(&lib, "playing"), 1);
        assert_eq!(position(&lib, &other), 2);
        assert_eq!(position(&lib, &saved), 2);

        lib.switch_playlist(&other).unwrap();
        assert_eq!(position(&lib, &other), 2);
        let explicit = AddIntent::new(&json!({"play":true}), &saved, false);
        assert!(explicit.autoplay == Autoplay::Switch);
        assert_eq!(explicit.position.resolve(&lib, &saved).unwrap().0, 2);
        lib.current = None;
        let legacy = AddIntent::new(&Value::Null, "next", true);
        assert!(legacy.autoplay == Autoplay::Active);
        assert_eq!(legacy.position.resolve(&lib, "").unwrap().0, 0);
    }

    #[test]
    fn add_intent_distinguishes_play_now_from_legacy_empty_queue_autoplay() {
        for (command, target, legacy, explicit) in [
            (json!({}), "queue", true, false),
            (json!({}), "next", true, false),
            (json!({}), "now", false, true),
            (json!({"play":false}), "now", true, false),
            (json!({"play":true,"position":"end"}), "saved", false, true),
        ] {
            let intent = AddIntent::new(&command, target, legacy);
            assert_eq!(
                intent.autoplay.intentional(),
                explicit,
                "{target}: {command}"
            );
        }
    }

    #[test]
    fn parked_imports_restore_their_original_keys_and_insertion_boundaries() {
        let mut lib = Library::default();
        let original = lib.active_playlist.clone();
        lib.queue
            .extend([json!({"key":"already-imported"}), json!({"key":"later"})]);
        lib.current = Some("already-imported".into());
        let other = lib
            .add_list("Other", vec![json!({"key":"other-clip"})])
            .unwrap();
        let mut first = reserve_import(&lib, "", InsertPosition::Next);
        first.prefix.push("abcdefghijk".into());
        first.attempt = 2;
        first.error = Some("interrupted".into());
        let mut jobs = vec![first, reserve_import(&lib, &other, InsertPosition::End)];

        let parked = Import::park(
            &mut jobs,
            &HashSet::new(),
            &HashSet::from([original.as_str()]),
        );
        lib.switch_playlist(&other).unwrap();
        assert_eq!(jobs[0].snapshot()["target"], other);
        Import::restore(&mut jobs, parked);
        assert_eq!(jobs[0].snapshot()["target"], original);
        assert_eq!(jobs[0].snapshot()["count"], 1);
        assert_eq!(jobs[0].snapshot()["status"], "error");
        assert_eq!(jobs[0].attempt, 2);
        import_clip(&mut lib, &mut jobs, 0, "resumed");
        assert_eq!(lib.queue[0]["key"], "other-clip");
        assert_eq!(
            lib.items_view(&original)
                .unwrap()
                .iter()
                .map(|item| text(item, "key"))
                .collect::<Vec<_>>(),
            ["already-imported", "resumed", "later"]
        );
    }

    #[test]
    fn incremental_end_imports_keep_reserved_order_and_precede_later_appends() {
        let mut lib = Library::default();
        lib.queue.push(json!({"key":"initial"}));
        let mut jobs = [
            reserve_import(&lib, "", InsertPosition::End),
            reserve_import(&lib, "", InsertPosition::End),
        ];
        place_item(
            &mut lib,
            &mut jobs,
            "",
            (1, false),
            None,
            json!({"key":"later"}),
        )
        .unwrap();
        // The second import starts while the first is interrupted.
        import_clip(&mut lib, &mut jobs, 1, "second-import");
        import_clip(&mut lib, &mut jobs, 0, "first");
        import_clip(&mut lib, &mut jobs, 0, "first-more");
        let keys: Vec<_> = lib.queue.iter().map(|item| text(item, "key")).collect();
        assert_eq!(
            keys,
            ["initial", "first", "first-more", "second-import", "later"]
        );
    }

    #[test]
    fn incremental_next_imports_and_clips_share_the_destination_anchor() {
        let mut lib = Library {
            queue: vec![json!({"key":"a"}), json!({"key":"b"})].into(),
            current: Some("a".into()),
            ..Library::default()
        };
        let mut jobs = [
            reserve_import(&lib, "", InsertPosition::Next),
            reserve_import(&lib, "", InsertPosition::Next),
        ];
        place_item(
            &mut lib,
            &mut jobs,
            "",
            (1, true),
            None,
            json!({"key":"clip"}),
        )
        .unwrap();
        import_clip(&mut lib, &mut jobs, 0, "older-import");
        import_clip(&mut lib, &mut jobs, 1, "newer-import");
        import_clip(&mut lib, &mut jobs, 0, "older-more");
        let keys: Vec<_> = lib.queue.iter().map(|item| text(item, "key")).collect();
        assert_eq!(
            keys,
            [
                "a",
                "clip",
                "newer-import",
                "older-import",
                "older-more",
                "b"
            ]
        );
    }

    #[test]
    fn repeat_one_stops_at_its_limit_and_manual_next_skips_unavailable_entries() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"a"}),
                json!({"key":"private","status":"private"}),
                json!({"key":"b"}),
            ]
            .into(),
            current: Some("a".into()),
            ..Library::default()
        };
        let playback = lib.active_playback_mut();
        playback.repeat = "one".into();
        playback.repeat_limit = 1;
        let order = Order { seed: 1 };
        assert_eq!(order.next(&lib, true), Some("a"));
        lib.active_playback_mut().repeats = 1;
        assert_eq!(order.next(&lib, true), None);
        assert_eq!(order.next(&lib, false), Some("b"));
    }

    #[test]
    fn repeat_all_counts_extra_passes_without_shortening_the_final_pass() {
        let mut lib = Library {
            queue: vec![json!({"key":"a"}), json!({"key":"c"}), json!({"key":"b"})].into(),
            current: Some("b".into()),
            ..Library::default()
        };
        let playback = lib.active_playback_mut();
        playback.repeat = "all".into();
        playback.repeat_limit = 2;
        playback.repeats = 1;
        let order = Order { seed: 1 };
        assert_eq!(order.next(&lib, true), Some("a"));
        lib.active_playback_mut().repeats = 2;
        assert_eq!(order.next(&lib, true), None);
        lib.current = Some("a".into());
        assert_eq!(order.next(&lib, true), Some("c"));
        assert_eq!(order.previous(&lib, false).as_deref(), Some("b"));
    }

    #[test]
    fn osd_next_wraps_without_adding_a_repeat_pass() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"private","status":"private"}),
                json!({"key":"a"}),
                json!({"key":"b"}),
            ]
            .into(),
            current: Some("b".into()),
            ..Library::default()
        };
        let order = Order { seed: 1 };
        assert_eq!(order.next(&lib, false), None);
        assert_eq!(order.next(&lib, true), None);
        assert!(matches!(
            order.osd_step(&lib, lib.index()),
            Some((1, Advance::OsdWrap))
        ));

        let playback = lib.active_playback_mut();
        playback.repeat = "all".into();
        playback.repeat_limit = 1;
        playback.reshuffle = true;
        assert!(matches!(
            order.osd_step(&lib, lib.index()),
            Some((1, Advance::RepeatAll { reshuffle: true }))
        ));

        lib.active_playback_mut().repeats = 1;
        assert_eq!(order.next(&lib, true), None);
        assert!(matches!(
            order.osd_step(&lib, lib.index()),
            Some((1, Advance::OsdWrap))
        ));
    }

    #[test]
    fn osd_next_wraps_a_single_playable_entry_but_not_an_empty_queue() {
        let mut lib = Library::default();
        let order = Order::default();
        assert!(order.osd_step(&lib, lib.index()).is_none());

        lib.queue = vec![json!({"key":"a"}), json!({"key":"b","status":"deleted"})].into();
        assert!(matches!(
            order.osd_step(&lib, lib.index()),
            Some((0, Advance::Next))
        ));
        lib.current = Some("a".into());
        assert!(matches!(
            order.osd_step(&lib, lib.index()),
            Some((0, Advance::OsdWrap))
        ));
        lib.queue[0]["status"] = json!("unavailable");
        assert!(order.osd_step(&lib, lib.index()).is_none());
    }

    #[test]
    fn reshuffle_only_changes_order_at_wrap_and_prefetch_matches_its_first_clip() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"a"}),
                json!({"key":"private","status":"private"}),
                json!({"key":"b"}),
                json!({"key":"c"}),
            ]
            .into(),
            current: Some("a".into()),
            ..Library::default()
        };
        let playback = lib.active_playback_mut();
        playback.repeat = "all".into();
        playback.reshuffle = true;
        let mut order = Order { seed: 1 };
        assert_eq!(order.next(&lib, true), Some("b"));
        lib.current = Some("c".into());
        let prefetched = order.next(&lib, true).unwrap().to_owned();
        assert!(matches!(prefetched.as_str(), "a" | "b"));
        let (index, advance) = order.step(&lib, true, lib.index()).unwrap();
        assert!(advance == (Advance::RepeatAll { reshuffle: true }));
        order.reshuffle(&mut lib.queue, index);
        assert_eq!(lib.queue[0]["key"], prefetched);
    }
}

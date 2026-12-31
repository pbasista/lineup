use serde_json::{Value, json};

use crate::osd::{self, CONTROL_TIMEOUT_MS, Control, Direction};

use super::layout::{Layout, MARGIN, MARK_COUNT, Viewport};

const PLAYLISTS: i32 = Control::Playlists as i32;
const PREVIOUS: i32 = Control::Previous as i32;
const BACK_TEN: i32 = Control::Rewind as i32;
const PLAY: i32 = Control::Toggle as i32;
const FORWARD_TEN: i32 = Control::Forward as i32;
const NEXT: i32 = Control::Next as i32;
const MODE: i32 = Control::Mode as i32;
const AUDIO_TRACK: i32 = Control::AudioTrack as i32;
const CAPTIONS: i32 = Control::SubtitleTrack as i32;
const CONNECT: i32 = Control::Qr as i32;
const SETTINGS: i32 = 10;
const STOP: i32 = 11;
const UNDO: i32 = 12;
const STOP_MUSIC: i32 = 13;
const PHOTO_LAYOUT: i32 = 14;
const VIDEO_QUALITY: i32 = 15;
const SEEK: i32 = 16;
const NONE: i32 = -1;
const BACKGROUND: i32 = -2;
const CLOSE: i32 = -3;
const SCENE_CELL: i32 = 20;
const LIST_ROW: i32 = 100;
pub(super) const IDLE_BUTTONS: [i32; 4] = [PLAYLISTS, PLAY, MODE, SETTINGS];
pub(super) const DIM_SECONDS: [i32; 5] = [0, 85, 300, 600, 1800];
const MARK_INTERVAL: u64 = 10_000;

// Model flags and menu order are mirrored by OverlayState.java. List metadata
// is just row counts and selected indices; localized labels stay with Canvas.
const IDLE: i32 = 1;
const AUDIO: i32 = 2;
const PLAYING: i32 = 4;
const LOADING: i32 = 8;
const PHOTO: i32 = 16;
const PHOTO_PAUSED: i32 = 32;
const PHOTO_LOADING: i32 = 64;
const PHOTO_MUSIC: i32 = 128;
const PHOTO_FILL: i32 = 256;
const LIVE: i32 = 512;
const UNDO_SKIP: i32 = 1024;
const PLAY_REQUESTED: i32 = 2048;
const PHOTO_INFO: i32 = 4096;
const QR: i32 = 8192;
const REDUCED_MOTION: i32 = 16384;
const YOUTUBE_VIDEO: i32 = 32768;

const ITEM_CHANGED: i32 = 1;
const PHOTO_CHANGED: i32 = 2;
const PLAYBACK_SAMPLE: i32 = 4;
const QUALITY_ROWS_CHANGED: i32 = 8;
const MODEL_LEN: usize = 3 + (Menu::DynamicRange as usize + 1) * 2;
pub(super) const SNAPSHOT_LEN: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Menu {
    None,
    Connect,
    Playlists,
    Queue,
    Audio,
    Subtitles,
    Settings,
    Language,
    Theme,
    Dim,
    VideoQuality,
    Resolution,
    DynamicRange,
}

const VIDEO_MENUS: [Menu; 2] = [Menu::Resolution, Menu::DynamicRange];

impl Menu {
    fn is_list(self) -> bool {
        !matches!(self, Self::None | Self::Connect)
    }

    fn is_video_quality(self) -> bool {
        matches!(
            self,
            Self::VideoQuality | Self::Resolution | Self::DynamicRange
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Scene {
    Hidden,
    Idle,
    Connect,
    Menu,
    Audio,
    AudioControls,
    Controls,
    Photos,
    PhotoInfo,
    Notice,
    Protected,
}

impl Scene {
    fn has_controls(self) -> bool {
        matches!(self, Self::AudioControls | Self::Controls | Self::Photos)
    }
}

pub(super) struct Model([i32; MODEL_LEN]);

impl Default for Model {
    fn default() -> Self {
        let mut fields = [0; MODEL_LEN];
        fields[0] = IDLE;
        fields[1] = 55;
        fields[2] = 85;
        Self(fields)
    }
}

impl Model {
    pub fn from_fields(fields: [i32; MODEL_LEN]) -> Self {
        Self(fields)
    }

    pub const LEN: usize = MODEL_LEN;

    fn has(&self, flag: i32) -> bool {
        self.0[0] & flag != 0
    }

    fn count(&self, menu: Menu) -> usize {
        match menu {
            Menu::VideoQuality => VIDEO_MENUS.len(),
            Menu::DynamicRange => 2,
            _ => self.0[3 + menu as usize * 2] as usize,
        }
    }

    fn selected(&self, menu: Menu) -> i32 {
        self.0[4 + menu as usize * 2]
    }

    fn dim(&self) -> u64 {
        self.0[2] as u64
    }

    fn volume(&self) -> i32 {
        self.0[1]
    }

    fn can_protect(&self) -> bool {
        if self.has(PHOTO) {
            self.has(PHOTO_PAUSED) && !self.has(PHOTO_LOADING)
        } else {
            self.has(AUDIO) || !(self.has(PLAYING) || self.has(PLAY_REQUESTED) && self.has(LOADING))
        }
    }

    fn can_adjust_video(&self) -> bool {
        self.has(YOUTUBE_VIDEO) && !self.has(IDLE | AUDIO | PHOTO | LIVE)
    }

    fn button_mask(&self) -> u32 {
        let available = |id| 1u32 << id;
        if self.has(PHOTO) {
            available(PREVIOUS)
                | available(PLAY)
                | available(NEXT)
                | available(CONNECT)
                | available(SETTINGS)
                | available(STOP)
                | available(PHOTO_LAYOUT)
                | if self.has(PHOTO_MUSIC) {
                    available(STOP_MUSIC)
                } else {
                    0
                }
        } else {
            let mut mask =
                Control::transport(self.has(LIVE)).fold(0, |mask, id| mask | available(id as i32));
            mask |= available(CONNECT) | available(SETTINGS) | available(STOP);
            if self.count(Menu::Audio) > 1 {
                mask |= available(AUDIO_TRACK);
            }
            if !self.has(AUDIO) && self.count(Menu::Subtitles) > 1 {
                mask |= available(CAPTIONS);
            }
            if self.has(UNDO_SKIP) {
                mask |= available(UNDO);
            }
            if self.can_adjust_video() {
                mask |= available(VIDEO_QUALITY);
            }
            mask
        }
    }
}

#[derive(Default)]
pub(super) struct Reply {
    // Consumed, completed touch tap, revealed by interact, moved protection mark.
    pub flags: u8,
    pub action: Option<Value>,
}

impl Reply {
    fn consume(&mut self, consumed: bool) {
        self.flags = (self.flags & !1) | u8::from(consumed);
    }

    fn action(&mut self, action: Value) {
        self.action = Some(action);
    }

    fn op(&mut self, op: &str) {
        self.action(json!({"op": op}));
    }

    fn photo(&mut self, action: &str) {
        self.action(json!({"op": "photo", "action": action}));
    }
}

pub(super) struct Overlay {
    model: Model,
    viewport: Viewport,
    pub scenes: Vec<f64>,
    pub projected: Option<Layout>,
    menu: Menu,
    focus: i32,
    idle_focus: i32,
    seek_return: i32,
    list_focus: usize,
    list_start: usize,
    controls: bool,
    dismissed: bool,
    buttons: u32,
    duration: f64,
    volume: i32,
    seek: Option<(f64, u64)>,
    scrub: Option<f64>,
    pressed: i32,
    dragged: bool,
    last_list_y: f32,
    reveal_touch: bool,
    reveal_key: Option<i32>,
    held: Vec<i32>,
    tv: bool,
    resumed: bool,
    hide_at: u64,
    protect_at: u64,
    protecting: bool,
    mark: Option<usize>,
}

impl Overlay {
    pub fn new(tv: bool) -> Self {
        Self {
            model: Model::default(),
            viewport: Viewport::default(),
            scenes: Vec::new(),
            projected: None,
            menu: Menu::None,
            focus: PLAY,
            idle_focus: PLAY,
            seek_return: PLAY,
            list_focus: 0,
            list_start: 0,
            controls: false,
            dismissed: false,
            buttons: 0,
            duration: 0.0,
            volume: 55,
            seek: None,
            scrub: None,
            pressed: NONE,
            dragged: false,
            last_list_y: 0.0,
            reveal_touch: false,
            reveal_key: None,
            held: Vec::new(),
            tv,
            resumed: false,
            hide_at: 0,
            protect_at: 0,
            protecting: false,
            mark: None,
        }
    }

    pub fn snapshot(&self, reply: &Reply) -> [f64; SNAPSHOT_LEN] {
        let wake = match (self.hide_at, self.protect_at) {
            (0, protect) => protect,
            (hide, 0) => hide,
            (hide, protect) => hide.min(protect),
        };
        let (mark_x, mark_y) = self.viewport.mark_position(self.mark);
        [
            self.menu as u8 as f64,
            self.scene() as u8 as f64,
            f64::from(self.focus),
            f64::from(self.idle_focus),
            self.list_focus as f64,
            self.list_start as f64,
            self.model.count(self.menu) as f64,
            f64::from(self.buttons),
            self.scrub.unwrap_or(-1.0),
            self.seek.map_or(-1.0, |(position, _)| position),
            f64::from(self.volume),
            wake as f64,
            f64::from(reply.flags),
            f64::from(mark_x),
            f64::from(mark_y),
            self.scene_count() as f64,
        ]
    }

    pub fn layout(&self) -> Layout {
        Layout {
            view: self.viewport,
            buttons: self.buttons.count_ones() as usize,
            list_count: self.model.count(self.menu),
            scenes: self.scene_count(),
            qr: self.model.has(QR),
            compact_video: !self.model.has(IDLE | AUDIO | PHOTO),
        }
    }

    pub fn update(
        &mut self,
        next: Model,
        reset: i32,
        highlight: i32,
        position: f64,
        duration: f64,
        now: u64,
        elapsed: u64,
    ) {
        let item = reset & ITEM_CHANGED != 0;
        let screen =
            self.model.has(IDLE) != next.has(IDLE) || self.model.has(AUDIO) != next.has(AUDIO);
        let play = self.model.has(PLAYING) != next.has(PLAYING);
        let photo = self.model.has(PHOTO) != next.has(PHOTO);
        let dim = self.model.dim() != next.dim()
            || self.model.has(REDUCED_MOTION) != next.has(REDUCED_MOTION);
        let eligible = self.model.can_protect() != next.can_protect();
        if self.seek.is_some_and(|(target, deadline)| {
            item || screen
                || reset & PLAYBACK_SAMPLE != 0
                    && ((position - target).abs() <= 1.1 || elapsed >= deadline)
        }) {
            self.seek = None;
        }
        if photo {
            self.menu = Menu::None;
            self.controls = false;
            self.dismissed = false;
            self.focus = PLAY;
            self.pressed = NONE;
            self.scrub = None;
        }
        if self.model.has(PHOTO_PAUSED) != next.has(PHOTO_PAUSED) {
            self.dismissed = false;
        }
        self.duration = duration;
        self.volume = next.volume();
        self.model = next;
        if item || screen {
            if matches!(self.menu, Menu::Subtitles | Menu::Audio) {
                self.close(now);
            }
            self.dismissed = false;
            self.scrub = None;
            self.pressed = NONE;
            if is_scene_cell(self.focus) {
                self.focus = PLAY;
            }
            if item {
                self.scenes.clear();
            }
            if self.model.has(IDLE) {
                self.focus = PLAY;
                self.controls = false;
            }
        }
        if self.menu.is_video_quality() && (item || !self.model.can_adjust_video()) {
            self.close(now);
        } else if self.menu == Menu::Resolution && reset & QUALITY_ROWS_CHANGED != 0 {
            self.pressed = NONE;
        }
        if play && !self.model.has(AUDIO) {
            self.dismissed = false;
        }
        let cancelled = if self.can_seek() {
            false
        } else {
            if self.focus == SEEK {
                self.focus = self.seek_return;
            }
            self.cancel_scrub()
        };
        if cancelled || play || item || screen || reset & PHOTO_CHANGED != 0 {
            self.schedule_hide(now);
        }
        if self.menu.is_list() {
            self.move_list(if highlight >= 0 {
                highlight
            } else {
                self.list_focus as i32
            });
        }
        if dim || eligible {
            self.cancel_protection();
            self.interact(now);
        }
    }

    pub fn resize(&mut self, width: i32, height: i32, density: f32) {
        self.viewport.resize(width, height, density);
        if self.menu.is_list() {
            self.move_list(self.list_focus as i32);
        }
    }

    pub fn set_scenes(&mut self) {
        if !is_scene_cell(self.focus) {
            return;
        }
        if self.scenes.is_empty() {
            self.focus = PLAY;
        } else if !self.valid_scene(self.focus) {
            self.focus = SCENE_CELL + self.scenes.len() as i32 - 1;
        }
    }

    fn scene_count(&self) -> usize {
        if self.model.has(AUDIO)
            && !(self.model.has(IDLE) || self.model.has(PHOTO) || self.model.has(LIVE))
        {
            self.scenes.len()
        } else {
            0
        }
    }

    fn valid_scene(&self, id: i32) -> bool {
        is_scene_cell(id) && (id - SCENE_CELL) < self.scene_count() as i32
    }

    pub fn set_resumed(&mut self, resumed: bool, now: u64) {
        if self.resumed == resumed {
            return;
        }
        self.resumed = resumed;
        if resumed {
            self.interact(now);
        } else {
            self.held.clear();
            self.reveal_key = None;
            self.pressed = NONE;
            self.reveal_touch = false;
            self.scrub = None;
            self.cancel_protection();
            self.schedule_hide(now);
        }
    }

    pub fn interact(&mut self, now: u64) -> bool {
        if !self.tv || !self.resumed || !self.model.can_protect() || self.model.dim() == 0 {
            return false;
        }
        let revealed = self.protecting;
        self.protecting = false;
        self.protect_at = now + self.model.dim() * 1000;
        revealed
    }

    fn cancel_protection(&mut self) {
        self.protect_at = 0;
        self.protecting = false;
    }

    pub fn tick(&mut self, now: u64, reply: &mut Reply) {
        if self.hide_at != 0 && now >= self.hide_at {
            self.hide_at = 0;
            self.set_controls(false, now);
        }
        if self.protect_at != 0 && now >= self.protect_at {
            self.protect_at = 0;
            // Don't cover a gesture that began while the controls were visible.
            if self.pressed != NONE || self.reveal_touch {
                return;
            }
            self.protecting = true;
            self.mark = Some(self.mark.map_or(0, |mark| (mark + 1) % MARK_COUNT));
            reply.flags |= 8;
            if !self.model.has(REDUCED_MOTION) {
                self.protect_at = now + MARK_INTERVAL;
            }
        }
    }

    pub fn key_down(
        &mut self,
        code: i32,
        repeat: bool,
        physical_navigation: bool,
        action: &str,
        position: f64,
        now: u64,
        elapsed: u64,
        reply: &mut Reply,
    ) {
        let revealed = self.interact(now);
        if self.reveal_key == Some(code) && repeat {
            reply.consume(true);
            return;
        }
        if revealed && physical_navigation {
            self.reveal_key = Some(code);
            self.hold(code);
            reply.consume(true);
            return;
        }
        if self.reveal_key == Some(code) {
            self.reveal_key = None;
        }
        if repeat && self.held.contains(&code) {
            if self.menu.is_list() && matches!(action, "up" | "down")
                || matches!(
                    action,
                    "volume_up" | "volume_down" | "channel_up" | "channel_down"
                )
            {
                self.handle(action, position, now, elapsed, reply);
            }
            reply.consume(true);
        } else {
            self.handle(action, position, now, elapsed, reply);
            if reply.flags & 1 != 0 {
                self.hold(code);
            }
        }
    }

    fn hold(&mut self, code: i32) {
        if !self.held.contains(&code) {
            self.held.push(code);
        }
    }

    pub fn key_up(&mut self, code: i32, reply: &mut Reply) {
        if self.reveal_key == Some(code) {
            self.reveal_key = None;
        }
        if let Some(index) = self.held.iter().position(|&held| held == code) {
            self.held.swap_remove(index);
            reply.consume(true);
        }
    }

    pub fn navigate(
        &mut self,
        action: &str,
        position: f64,
        now: u64,
        elapsed: u64,
        reply: &mut Reply,
    ) {
        if self.interact(now)
            && (matches!(action, "back" | "ok") || Direction::from_key(action).is_some())
        {
            reply.consume(true);
        } else {
            self.handle(action, position, now, elapsed, reply);
        }
    }

    fn handle(&mut self, action: &str, position: f64, now: u64, elapsed: u64, reply: &mut Reply) {
        let direction = Direction::from_key(action);
        match action {
            "toggle" => self.activate(PLAY, position, now, elapsed, reply),
            "play" | "resume" => {
                if self.model.has(PHOTO) {
                    reply.photo("resume");
                } else {
                    reply.op(if self.model.has(IDLE) {
                        "play"
                    } else {
                        "resume"
                    });
                }
            }
            "pause" => {
                if self.model.has(PHOTO) {
                    reply.photo("pause");
                } else {
                    reply.op("pause");
                }
            }
            "stop" => self.activate(STOP, position, now, elapsed, reply),
            "previous" | "previous_track" | "next" => {
                if self.model.has(PHOTO) && !self.model.has(PHOTO_MUSIC) {
                    reply.photo(if action == "next" { "next" } else { "previous" });
                } else {
                    reply.action(osd::playback_command(action, false));
                }
            }
            "channel_up" | "channel_down" => {
                let op = if action == "channel_up" {
                    "next"
                } else {
                    "previous"
                };
                if self.model.has(PHOTO) && self.model.count(Menu::Queue) == 0 {
                    reply.photo(op);
                } else {
                    reply.action(osd::playback_command(op, true));
                }
            }
            "rewind" | "back_ten" => self.seek_by(position, -10.0, elapsed, reply),
            "fast_forward" | "forward" => self.seek_by(position, 10.0, elapsed, reply),
            "volume_up" | "volume_down" => {
                self.volume =
                    (self.volume + if action == "volume_up" { 5 } else { -5 }).clamp(0, 100);
                reply.action(json!({"op": "volume", "volume": self.volume}));
            }
            "mute" => reply.action(json!({"op": "set_mute", "muted": self.volume != 0})),
            "mode" => self.activate(MODE, position, now, elapsed, reply),
            "audio_track" => {
                if !self.model.has(IDLE)
                    && !self.model.has(PHOTO)
                    && self.model.count(Menu::Audio) > 1
                {
                    if self.menu == Menu::Audio {
                        self.close(now);
                    } else {
                        self.open(Menu::Audio, now);
                    }
                }
            }
            "subtitle_track" => {
                if !self.model.has(IDLE) && !self.model.has(PHOTO) {
                    if self.menu == Menu::Subtitles {
                        self.close(now);
                    } else {
                        self.open(Menu::Subtitles, now);
                    }
                }
            }
            "playlists" => self.open(Menu::Playlists, now),
            "menu" => {
                if self.menu != Menu::None {
                    self.back_modal(now);
                } else if self.model.has(PHOTO) {
                    self.open(Menu::Connect, now);
                } else if self.model.has(IDLE) {
                    self.open(Menu::Settings, now);
                } else if self.controls_visible() {
                    self.dismiss(now);
                } else {
                    self.set_controls(true, now);
                }
            }
            "info" => {
                if self.menu != Menu::None {
                    self.close(now);
                } else if !self.model.has(IDLE) || self.model.has(PHOTO) {
                    self.set_controls(true, now);
                }
            }
            "back" => {
                if self.interact(now) {
                    reply.consume(true);
                    return;
                }
                if self.model.has(IDLE) && !self.model.has(PHOTO) && self.menu == Menu::None {
                    return;
                }
                self.pressed = NONE;
                self.scrub = None;
                if self.menu != Menu::None {
                    self.back_modal(now);
                } else if self.controls_visible() {
                    self.dismiss(now);
                } else {
                    self.set_controls(true, now);
                }
            }
            "ok" => self.dpad(None, position, now, elapsed, reply),
            _ if direction.is_some() => self.dpad(direction, position, now, elapsed, reply),
            _ => return,
        }
        reply.consume(true);
    }

    fn dpad(
        &mut self,
        direction: Option<Direction>,
        position: f64,
        now: u64,
        elapsed: u64,
        reply: &mut Reply,
    ) {
        let enter = direction.is_none();
        let horizontal = direction.is_some_and(Direction::horizontal);
        let right = horizontal && direction.is_some_and(Direction::forward);
        let up = direction == Some(Direction::Up);
        if self.menu == Menu::Connect {
            if enter {
                self.close(now);
            }
        } else if self.menu.is_list() {
            if enter {
                self.select(self.list_focus, now, reply);
            } else if !horizontal {
                self.move_list(self.list_focus as i32 + if up { -1 } else { 1 });
            } else if !right && self.menu == Menu::Playlists && self.model.count(Menu::Queue) > 0 {
                self.open(Menu::Queue, now);
            } else if right && self.menu == Menu::Queue {
                self.open(Menu::Playlists, now);
            }
        } else if self.model.has(IDLE) && !self.model.has(PHOTO) {
            if enter {
                self.activate(self.idle_focus, position, now, elapsed, reply);
            } else if horizontal {
                self.idle_focus =
                    osd::step_row(IDLE_BUTTONS.into_iter(), self.idle_focus, right).unwrap_or(PLAY);
            } else {
                self.open(Menu::Queue, now);
            }
        } else if !self.controls_visible() {
            self.focus = PLAY;
            self.set_controls(true, now);
        } else {
            let index = buttons(self.buttons)
                .position(|id| id == self.focus)
                .unwrap_or(0);
            if self.valid_scene(self.focus) {
                if enter {
                    self.seek_scene(self.focus, elapsed, reply);
                } else if horizontal {
                    self.focus = SCENE_CELL
                        + osd::step_index(
                            (self.focus - SCENE_CELL) as usize,
                            self.scenes.len(),
                            right,
                        ) as i32;
                } else if !up {
                    self.focus = self.seek_return;
                } else if self.can_seek() {
                    self.focus = SEEK;
                }
            } else if enter {
                if self.focus != SEEK {
                    self.activate(self.focus, position, now, elapsed, reply);
                }
            } else if self.focus == SEEK {
                if horizontal {
                    self.seek_by(position, if right { 10.0 } else { -10.0 }, elapsed, reply);
                } else if up {
                    self.open(Menu::Queue, now);
                } else if self.scene_count() > 0 {
                    self.focus = self.closest_scene(position);
                } else {
                    self.focus = self.seek_return;
                }
            } else if horizontal {
                let focused = buttons(self.buttons).nth(index).unwrap_or(PLAY);
                self.focus = osd::step_row(buttons(self.buttons), focused, right).unwrap_or(PLAY);
            } else if let Some(control) = self
                .layout()
                .vertical_button(index, up)
                .and_then(|next| buttons(self.buttons).nth(next))
            {
                self.focus = control;
            } else if up && self.scene_count() > 0 {
                self.seek_return = self.focus;
                self.focus = self.closest_scene(position);
            } else if up && self.can_seek() {
                self.seek_return = self.focus;
                self.focus = SEEK;
            } else if !self.model.has(PHOTO) {
                self.open(Menu::Queue, now);
            } else if !self.viewport.stacked {
                reply.photo(if up { "previous" } else { "next" });
            }
            self.schedule_hide(now);
        }
    }

    fn activate(&mut self, control: i32, position: f64, now: u64, elapsed: u64, reply: &mut Reply) {
        let photo = self.model.has(PHOTO);
        match control {
            PREVIOUS | NEXT => {
                let op = if control == PREVIOUS { "previous" } else { "next" };
                if photo { reply.photo(op); } else { reply.action(osd::playback_command(op, true)); }
            }
            PLAY => {
                if photo { reply.photo("toggle"); }
                else { reply.op(if self.model.has(IDLE) { "play" } else { "toggle" }); }
            }
            STOP => { if photo { reply.photo("stop"); } else { reply.op("stop"); } }
            BACK_TEN => self.seek_by(position, -10.0, elapsed, reply),
            FORWARD_TEN => self.seek_by(position, 10.0, elapsed, reply),
            MODE => reply.action(json!({"op": "mode", "mode": if self.model.has(AUDIO) { "video" } else { "audio" }})),
            CAPTIONS => self.open(Menu::Subtitles, now),
            AUDIO_TRACK => self.open(Menu::Audio, now),
            CONNECT => self.open(Menu::Connect, now),
            PLAYLISTS => self.open(Menu::Playlists, now),
            SETTINGS => self.open(Menu::Settings, now),
            VIDEO_QUALITY if self.model.can_adjust_video() => self.open(Menu::VideoQuality, now),
            UNDO => reply.op("undo_skip"),
            STOP_MUSIC => reply.photo("stop_music"),
            PHOTO_LAYOUT => reply.action(json!({"op": "photo", "action": "layout", "layout": if self.model.has(PHOTO_FILL) { "fit" } else { "fill" }})),
            _ => {}
        }
    }

    fn closest_scene(&self, position: f64) -> i32 {
        let position = self.shown_position(position);
        let mut best = 0;
        for i in 1..self.scenes.len() {
            if (self.scenes[i] - position).abs() < (self.scenes[best] - position).abs() {
                best = i;
            }
        }
        SCENE_CELL + best as i32
    }

    fn can_seek(&self) -> bool {
        !self.model.has(PHOTO)
            && !self.model.has(LIVE)
            && self.duration.is_finite()
            && self.duration > 0.0
    }

    fn shown_position(&self, position: f64) -> f64 {
        self.seek.map_or(position, |(target, _)| target)
    }

    fn seek_by(&mut self, position: f64, delta: f64, elapsed: u64, reply: &mut Reply) {
        self.seek(self.shown_position(position) + delta, elapsed, reply);
    }

    fn seek_scene(&mut self, id: i32, elapsed: u64, reply: &mut Reply) {
        self.seek(self.scenes[(id - SCENE_CELL) as usize], elapsed, reply);
    }

    fn seek(&mut self, seconds: f64, elapsed: u64, reply: &mut Reply) {
        if !self.can_seek() || !seconds.is_finite() {
            return;
        }
        // Some TV tunnel paths stall when asked to seek to the final sample.
        let target = seconds.clamp(0.0, (self.duration - 1.0).max(0.0));
        self.seek = Some((target, elapsed + 1600));
        reply.action(json!({"op": "seek", "position": target}));
    }

    fn open(&mut self, menu: Menu, now: u64) {
        self.pressed = NONE;
        self.scrub = None;
        self.menu = menu;
        self.list_start = 0;
        self.move_list(self.model.selected(menu));
        self.set_controls(true, now);
    }

    fn close(&mut self, now: u64) {
        self.pressed = NONE;
        self.menu = Menu::None;
        self.schedule_hide(now);
    }

    fn back_modal(&mut self, now: u64) {
        if matches!(self.menu, Menu::Language | Menu::Theme | Menu::Dim) {
            self.open(Menu::Settings, now);
        } else if let Some(row) = VIDEO_MENUS.iter().position(|&menu| menu == self.menu) {
            self.open(Menu::VideoQuality, now);
            self.move_list(row as i32);
        } else {
            self.close(now);
        }
    }

    fn move_list(&mut self, row: i32) {
        let count = self.model.count(self.menu);
        self.list_focus = (row.max(0) as usize).min(count);
        self.list_start = osd::list_window(
            count,
            self.viewport.list_rows(),
            self.list_focus,
            osd::Scroll::KeepStart(self.list_start),
        )
        .start;
    }

    fn select(&mut self, row: usize, now: u64, reply: &mut Reply) {
        if row >= self.model.count(self.menu) {
            self.back_modal(now);
            return;
        }
        // Rows carry localized data and opaque queue or track IDs. The adapter
        // only binds these IDs to the already resolved command, never picks it.
        match self.menu {
            Menu::Playlists => {
                if self.model.selected(Menu::Playlists) == row as i32 {
                    self.open(Menu::Queue, now);
                    return;
                }
                reply.action(json!({"op": "playlist_play", "_row": row}));
            }
            Menu::Queue => reply.action(json!({"op": "play", "_row": row})),
            Menu::Audio => reply.action(json!({"op": "audio_track", "_row": row})),
            Menu::Subtitles => reply.action(json!({"op": "subtitle_track", "_row": row})),
            Menu::Settings => {
                self.open([Menu::Language, Menu::Theme, Menu::Dim][row], now);
                return;
            }
            Menu::Language => {
                reply.action(json!({"op": "settings", "_row": row}));
                self.back_modal(now);
                return;
            }
            Menu::Theme => {
                reply.action(json!({"op": "settings", "patch": {"tv_theme": if row == 0 { "dark" } else { "light" }}}));
                self.back_modal(now);
                return;
            }
            Menu::Dim => {
                if let Some(seconds) = DIM_SECONDS.get(row) {
                    reply.action(json!({"op": "settings", "patch": {"dim_seconds": seconds}}));
                }
                self.back_modal(now);
                return;
            }
            Menu::VideoQuality => {
                self.open(VIDEO_MENUS[row], now);
                return;
            }
            Menu::Resolution => {
                reply.action(if row < 2 {
                    json!({"op": "settings", "patch": {"max_height": 0, "prefer_fps": row == 1}})
                } else {
                    json!({"op": "settings", "patch": {"prefer_fps": false}, "_height_row": row})
                });
                self.back_modal(now);
                return;
            }
            Menu::DynamicRange => {
                reply.action(json!({"op": "settings", "patch": {"prefer_sdr": row == 1}}));
                self.back_modal(now);
                return;
            }
            _ => {}
        }
        self.close(now);
    }

    fn set_controls(&mut self, visible: bool, now: u64) {
        self.controls = visible;
        if visible {
            self.dismissed = false;
        } else {
            self.cancel_scrub();
        }
        self.schedule_hide(now);
    }

    fn dismiss(&mut self, now: u64) {
        self.dismissed = true;
        self.set_controls(false, now);
    }

    fn schedule_hide(&mut self, now: u64) {
        let transient = if self.model.has(PHOTO) {
            !self.model.has(PHOTO_PAUSED)
        } else {
            self.model.has(PLAYING) && !self.model.has(AUDIO)
        };
        self.hide_at =
            if self.controls && transient && self.menu == Menu::None && self.pressed == NONE {
                now + CONTROL_TIMEOUT_MS
            } else {
                0
            };
    }

    fn controls_visible(&self) -> bool {
        if self.model.has(PHOTO) {
            self.controls || !self.dismissed && self.model.has(PHOTO_PAUSED)
        } else {
            !self.model.has(IDLE)
                && (self.controls
                    || !self.dismissed
                        && (self.model.has(AUDIO)
                            || !(self.model.has(PLAYING) || self.model.has(LOADING))))
        }
    }

    fn scene(&self) -> Scene {
        if self.protecting {
            Scene::Protected
        } else if self.menu == Menu::Connect {
            Scene::Connect
        } else if self.menu.is_list() {
            Scene::Menu
        } else if self.model.has(PHOTO) {
            if self.controls_visible() {
                Scene::Photos
            } else if self.model.has(PHOTO_INFO) {
                Scene::PhotoInfo
            } else {
                Scene::Hidden
            }
        } else if self.model.has(IDLE) {
            Scene::Idle
        } else if self.model.has(AUDIO) {
            if self.controls_visible() {
                Scene::AudioControls
            } else {
                Scene::Audio
            }
        } else if self.controls_visible() {
            Scene::Controls
        } else if self.model.has(LOADING) {
            Scene::Notice
        } else {
            Scene::Hidden
        }
    }

    pub fn reconcile_focus(&mut self) {
        if self.scene().has_controls() {
            self.buttons = self.model.button_mask();
            if self.focus != SEEK
                && !self.valid_scene(self.focus)
                && !buttons(self.buttons).any(|id| id == self.focus)
            {
                self.focus = PLAY;
            }
        }
    }

    fn hit(&self, screen_x: f32, screen_y: f32) -> i32 {
        let (x, y) = self.viewport.to_design(screen_x, screen_y);
        let layout = self.layout();
        let width = self.viewport.width;
        let row = self.viewport.row;
        if self.menu == Menu::Connect
            || self.model.has(IDLE) && !self.model.has(PHOTO) && self.menu == Menu::None
        {
            let button_y = layout.idle_row_y();
            if (MARGIN..=width - MARGIN).contains(&x) && (button_y..=button_y + row).contains(&y) {
                if self.menu == Menu::Connect {
                    return CLOSE;
                }
                let offset = x - MARGIN;
                let w = layout.idle_button_width();
                let index = (offset / (w + 6.0)) as usize;
                if offset - index as f32 * (w + 6.0) <= w
                    && let Some(&id) = IDLE_BUTTONS.get(index)
                {
                    return id;
                }
            }
            return if self.menu == Menu::Connect {
                BACKGROUND
            } else {
                NONE
            };
        }
        if self.menu.is_list() {
            let w = layout.list_width();
            let left = (width - w) / 2.0;
            let top = layout.list_top();
            if (left..=left + w).contains(&x) && y >= top {
                let r = ((y - top) / (row + 4.0)) as usize;
                if y - top - r as f32 * (row + 4.0) <= row {
                    let visible = layout.visible_rows();
                    if r < visible {
                        return LIST_ROW + (r + self.list_start) as i32;
                    }
                    if r == visible.max(1) {
                        return CLOSE;
                    }
                }
            }
            return BACKGROUND;
        }
        if layout.scenes > 0
            && x >= layout.scene_x()
            && y >= layout.scene_y()
            && y < layout.scene_y() + layout.image_height() + 23.0
        {
            let offset = x - layout.scene_x();
            let w = layout.scene_width();
            let index = (offset / (w + 8.0)) as usize;
            if index < layout.scenes && offset - index as f32 * (w + 8.0) <= w {
                return SCENE_CELL + index as i32;
            }
        }
        if self.controls_visible() {
            if let Some(index) = layout.button_at(x, y) {
                return buttons(self.buttons).nth(index).unwrap_or(BACKGROUND);
            }
            if self.can_seek() && self.viewport.in_seek_strip(screen_x, screen_y) {
                return SEEK;
            }
        }
        BACKGROUND
    }

    fn time_at(&self, x: f32) -> f64 {
        self.duration * self.viewport.seek_fraction(x)
    }

    fn cancel_scrub(&mut self) -> bool {
        if self.pressed != SEEK {
            return false;
        }
        self.pressed = NONE;
        self.scrub = None;
        true
    }

    pub fn touch(
        &mut self,
        event: i32,
        x: f32,
        y: f32,
        position: f64,
        now: u64,
        elapsed: u64,
        reply: &mut Reply,
    ) {
        let revealed = self.interact(now);
        if event == 0 {
            self.reveal_touch = revealed;
        }
        if self.reveal_touch {
            if event == 1 || event == 3 {
                self.reveal_touch = false;
            }
            reply.consume(true);
            return;
        }
        match event {
            0 => {
                self.pressed = self.hit(x, y);
                self.dragged = false;
                self.last_list_y = y / self.viewport.scale;
                if self.pressed == SEEK {
                    self.scrub = Some(self.time_at(x));
                }
                self.schedule_hide(now);
                reply.consume(self.pressed != NONE);
            }
            2 => {
                if self.pressed == SEEK {
                    self.scrub = Some(self.time_at(x));
                } else if self.menu.is_list() && self.pressed != NONE {
                    let y = y / self.viewport.scale;
                    if (y - self.last_list_y).abs() >= self.viewport.row {
                        self.move_list(
                            self.list_focus as i32
                                + ((self.last_list_y - y) / self.viewport.row) as i32,
                        );
                        self.dragged = true;
                        self.last_list_y = y;
                    }
                }
                reply.consume(true);
            }
            1 => {
                let target = std::mem::replace(&mut self.pressed, NONE);
                let tap = target != NONE && !self.dragged && target == self.hit(x, y);
                if target == SEEK && self.scrub.take().is_some() {
                    self.seek(self.time_at(x), elapsed, reply);
                } else if tap && self.valid_scene(target) {
                    self.seek_return = PLAY;
                    self.focus = target;
                    self.set_controls(true, now);
                    self.seek_scene(target, elapsed, reply);
                } else if tap && target >= LIST_ROW {
                    self.select((target - LIST_ROW) as usize, now, reply);
                } else if tap
                    && (target == CLOSE || target == BACKGROUND && self.menu != Menu::None)
                {
                    self.back_modal(now);
                } else if tap && (PLAYLISTS..SEEK).contains(&target) {
                    if self.model.has(IDLE) && !self.model.has(PHOTO) {
                        self.idle_focus = target;
                    } else {
                        self.focus = target;
                    }
                    self.activate(target, position, now, elapsed, reply);
                } else if tap
                    && target == BACKGROUND
                    && (!self.model.has(IDLE) || self.model.has(PHOTO))
                {
                    if !self.controls_visible() {
                        self.set_controls(true, now);
                    } else if !self.model.has(AUDIO) || self.model.has(PHOTO) {
                        self.dismiss(now);
                    }
                }
                if tap {
                    reply.flags |= 2;
                }
                self.schedule_hide(now);
                reply.consume(true);
            }
            3 => {
                self.pressed = NONE;
                self.scrub = None;
                self.schedule_hide(now);
                reply.consume(true);
            }
            _ => reply.consume(true),
        }
    }
}

fn buttons(mask: u32) -> impl DoubleEndedIterator<Item = i32> {
    (0..SEEK).filter(move |id| mask & (1u32 << *id) != 0)
}

fn is_scene_cell(id: i32) -> bool {
    (SCENE_CELL..LIST_ROW).contains(&id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waking_a_dimmed_screen_consumes_the_entire_physical_press() {
        let mut overlay = Overlay::new(true);
        overlay.set_resumed(true, 1_000);
        overlay.tick(86_000, &mut Reply::default());
        assert!(overlay.scene() == Scene::Protected);

        let mut reply = Reply::default();
        overlay.key_down(23, false, true, "ok", 0.0, 87_000, 87_000, &mut reply);
        assert!(overlay.scene() == Scene::Idle);
        assert!(reply.action.is_none());
        overlay.key_down(23, true, true, "ok", 0.0, 87_500, 87_500, &mut reply);
        assert!(reply.action.is_none());

        overlay.key_up(23, &mut reply);
        assert_eq!(reply.flags & 1, 1);
        let mut reply = Reply::default();
        overlay.key_down(23, false, true, "ok", 0.0, 88_000, 88_000, &mut reply);
        assert_eq!(reply.action, Some(json!({"op":"play"})));
    }

    #[test]
    fn touching_the_visible_queue_uses_the_same_scrolled_rows_as_remote_navigation() {
        let mut overlay = Overlay::new(false);
        overlay.model.0[3 + Menu::Queue as usize * 2] = 50;
        overlay.model.0[4 + Menu::Queue as usize * 2] = 33;
        let mut reply = Reply::default();
        overlay.navigate("down", 0.0, 100, 100, &mut reply);
        assert!(overlay.menu == Menu::Queue);

        let top = overlay.layout().list_top();
        overlay.touch(0, 480.0, top + 20.0, 0.0, 101, 101, &mut reply);
        overlay.touch(1, 480.0, top + 20.0, 0.0, 102, 102, &mut reply);
        assert_eq!(reply.action, Some(json!({"op":"play","_row":28})));
        assert!(overlay.menu == Menu::None);
    }

    fn media_model(flags: i32) -> Model {
        let mut model = Model::default();
        model.0[0] = flags;
        model
    }

    fn youtube_model() -> Model {
        let mut model = media_model(PLAYING | YOUTUBE_VIDEO);
        model.0[3 + Menu::Resolution as usize * 2] = 4;
        model
    }

    fn remote(overlay: &mut Overlay, key: &str) -> Option<Value> {
        let mut reply = Reply::default();
        overlay.navigate(key, 25.0, 110, 110, &mut reply);
        overlay.reconcile_focus();
        assert_eq!(reply.flags & 1, 1);
        reply.action
    }

    #[test]
    fn osd_previous_wraps_but_media_previous_keys_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = crate::queue::Queue::open(dir.path()).unwrap();
        let first = queue
            .apply(json!({"op":"add","url":"https://youtu.be/ABCDEFGHIJK","play":true}))
            .unwrap()["plan"]["current"]["key"]
            .clone();
        let second = queue
            .apply(json!({"op":"add","url":"https://youtu.be/LMNOPQRSTUV","play":false}))
            .unwrap()["plan"]["next"]["key"]
            .clone();
        queue
            .apply(json!({"op":"tick","key":first,"position":25.0,"playing":true}))
            .unwrap();

        let mut overlay = Overlay::new(true);
        overlay.update(media_model(PLAYING), 0, NONE, 25.0, 100.0, 100, 100);
        for key in ["previous", "previous_track"] {
            queue.apply(remote(&mut overlay, key).unwrap()).unwrap();
            let status = queue.status();
            assert_eq!(status["current"], first);
            assert_eq!(status["position"], 25.0);
        }

        overlay.set_controls(true, 110);
        overlay.reconcile_focus();
        overlay.focus = PREVIOUS;
        let switched = queue.apply(remote(&mut overlay, "ok").unwrap()).unwrap();
        assert_eq!(switched["plan"]["current"]["key"], second);
        assert_eq!(queue.status()["queue"][0]["resume"], 25.0);
    }

    fn open_video_quality(overlay: &mut Overlay) {
        overlay.update(youtube_model(), 0, NONE, 25.0, 100.0, 100, 100);
        for key in ["ok", "left", "left", "left", "left", "ok"] {
            assert!(remote(overlay, key).is_none());
        }
        assert!(overlay.menu == Menu::VideoQuality);
    }

    #[test]
    fn video_quality_remote_actions_change_one_policy_and_return_to_their_parent_row() {
        let mut overlay = Overlay::new(true);
        open_video_quality(&mut overlay);

        let mut reply = Reply::default();
        overlay.key_down(23, false, true, "ok", 25.0, 120, 120, &mut reply);
        assert!(overlay.menu == Menu::Resolution);
        overlay.key_down(23, true, true, "ok", 25.0, 125, 125, &mut reply);
        assert!(reply.action.is_none());
        overlay.key_up(23, &mut reply);

        assert!(remote(&mut overlay, "down").is_none());
        assert_eq!(
            remote(&mut overlay, "ok"),
            Some(json!({"op":"settings","patch":{"max_height":0,"prefer_fps":true}}))
        );
        assert!(overlay.menu == Menu::VideoQuality);
        assert_eq!(overlay.list_focus, 0);

        assert!(remote(&mut overlay, "ok").is_none());
        assert_eq!(
            remote(&mut overlay, "ok"),
            Some(json!({"op":"settings","patch":{"max_height":0,"prefer_fps":false}}))
        );
        assert!(remote(&mut overlay, "down").is_none());
        assert!(remote(&mut overlay, "ok").is_none());
        assert!(overlay.menu == Menu::DynamicRange);
        assert!(remote(&mut overlay, "down").is_none());
        assert_eq!(
            remote(&mut overlay, "ok"),
            Some(json!({"op":"settings","patch":{"prefer_sdr":true}}))
        );
        assert_eq!(overlay.list_focus, 1);
        assert!(remote(&mut overlay, "ok").is_none());
        assert!(remote(&mut overlay, "back").is_none());
        assert!(overlay.menu == Menu::VideoQuality);
        assert_eq!(overlay.list_focus, 1);
        assert!(remote(&mut overlay, "back").is_none());
        assert!(overlay.menu == Menu::None);
        assert_eq!(overlay.focus, VIDEO_QUALITY);
    }

    #[test]
    fn a_resolution_touch_cannot_apply_a_replaced_tier_at_the_same_position() {
        let mut overlay = Overlay::new(false);
        open_video_quality(&mut overlay);
        assert!(remote(&mut overlay, "ok").is_none());

        let y = overlay.layout().list_top() + 2.0 * (overlay.viewport.row + 4.0) + 10.0;
        let mut reply = Reply::default();
        overlay.touch(0, 480.0, y, 25.0, 120, 120, &mut reply);
        overlay.update(
            youtube_model(),
            QUALITY_ROWS_CHANGED,
            2,
            25.0,
            100.0,
            125,
            125,
        );
        overlay.touch(1, 480.0, y, 25.0, 130, 130, &mut reply);
        assert!(reply.action.is_none());

        overlay.touch(0, 480.0, y, 25.0, 140, 140, &mut reply);
        overlay.touch(1, 480.0, y, 25.0, 145, 145, &mut reply);
        assert_eq!(
            reply.action,
            Some(json!({"op":"settings","patch":{"prefer_fps":false},"_height_row":2}))
        );
        assert!(overlay.menu == Menu::VideoQuality);
    }

    #[test]
    fn leaving_the_youtube_video_closes_its_policy_menu_before_a_remote_select() {
        for (flags, reset) in [
            (PLAYING | YOUTUBE_VIDEO, ITEM_CHANGED),
            (PLAYING, 0),
            (PLAYING | LIVE | YOUTUBE_VIDEO, 0),
            (PLAYING | AUDIO | YOUTUBE_VIDEO, 0),
            (PHOTO | PHOTO_PAUSED | YOUTUBE_VIDEO, 0),
        ] {
            let mut overlay = Overlay::new(true);
            open_video_quality(&mut overlay);
            assert!(remote(&mut overlay, "ok").is_none());
            assert!(remote(&mut overlay, "down").is_none());

            overlay.update(media_model(flags), reset, NONE, 25.0, 100.0, 120, 120);
            overlay.reconcile_focus();
            assert!(overlay.menu == Menu::None);
            assert_eq!(overlay.buttons & (1 << VIDEO_QUALITY) != 0, reset != 0);
            let action = remote(&mut overlay, "ok");
            assert!(action.is_none_or(|action| action["op"] != "settings"));
        }
    }

    #[test]
    fn switching_modes_reprojects_the_transport_without_a_resize() {
        let mut overlay = Overlay::new(true);
        for (flags, scene, height, first_button_y) in [
            (PLAYING, Scene::Controls, 104.0, 454.0),
            (AUDIO | PLAYING, Scene::AudioControls, 144.0, 448.0),
            (PLAYING, Scene::Controls, 104.0, 454.0),
            (PHOTO | PHOTO_PAUSED, Scene::Photos, 144.0, 448.0),
            (PLAYING, Scene::Controls, 104.0, 454.0),
        ] {
            overlay.update(media_model(flags), 0, NONE, 25.0, 100.0, 100, 100);
            overlay.set_controls(true, 100);
            overlay.reconcile_focus();
            assert!(overlay.scene() == scene);
            let layout = overlay.layout();
            let projected = layout.projection();
            assert_eq!((projected[30], projected[10]), (height, first_button_y));
            let x = layout.row_x(0) + layout.button_width() / 2.0;
            let first = if scene == Scene::Photos {
                PREVIOUS
            } else {
                PLAYLISTS
            };
            assert_eq!(
                overlay.hit(x, first_button_y + layout.view.row / 2.0),
                first
            );
        }
    }

    #[test]
    fn dpad_opens_video_playlists_and_touch_selects_a_visible_row() {
        let mut overlay = Overlay::new(true);
        let mut model = media_model(PLAYING);
        model.0[3 + Menu::Playlists as usize * 2] = 2;
        model.0[4 + Menu::Playlists as usize * 2] = 1;
        overlay.update(model, 0, NONE, 25.0, 100.0, 100, 100);
        let mut reply = Reply::default();
        for (i, (code, key)) in [
            (23, "ok"),
            (21, "left"),
            (21, "left"),
            (21, "left"),
            (23, "ok"),
        ]
        .into_iter()
        .enumerate()
        {
            let time = 110 + i as u64;
            overlay.key_down(code, false, true, key, 25.0, time, time, &mut reply);
            overlay.reconcile_focus();
            overlay.key_up(code, &mut reply);
        }
        assert!(overlay.menu == Menu::Playlists);
        assert!(reply.action.is_none());
        let y = overlay.layout().list_top() + 20.0;
        overlay.touch(0, 480.0, y, 25.0, 120, 120, &mut reply);
        overlay.touch(1, 480.0, y, 25.0, 121, 121, &mut reply);
        assert_eq!(reply.action, Some(json!({"op":"playlist_play","_row":0})));
    }

    #[test]
    fn touching_an_audio_scene_seeks_only_while_the_strip_is_visible() {
        let mut overlay = Overlay::new(false);
        overlay.resize(1080, 2400, 3.0);
        overlay.update(media_model(AUDIO | PLAYING), 0, NONE, 25.0, 100.0, 100, 100);
        overlay.scenes = vec![0.0, 40.0];
        overlay.reconcile_focus();
        let layout = overlay.layout();
        let x = layout.view.origin
            + (layout.scene_x() + 1.5 * layout.scene_width() + 8.0) * layout.view.scale;
        let y = (layout.scene_y() + layout.image_height() / 2.0) * layout.view.scale;
        let mut reply = Reply::default();
        overlay.touch(0, x, y, 25.0, 110, 110, &mut reply);
        overlay.touch(1, x, y, 25.0, 111, 111, &mut reply);
        assert_eq!(reply.action, Some(json!({"op":"seek","position":40.0})));

        overlay.update(media_model(PLAYING), 0, NONE, 25.0, 100.0, 120, 120);
        let mut reply = Reply::default();
        overlay.touch(0, x, y, 25.0, 130, 130, &mut reply);
        overlay.touch(1, x, y, 25.0, 131, 131, &mut reply);
        assert!(reply.action.is_none());
    }

    #[test]
    fn vertical_keys_follow_the_screen_from_controls_to_scenes_to_progress_and_back() {
        let mut overlay = Overlay::new(true);
        overlay.update(media_model(AUDIO | PLAYING), 0, NONE, 25.0, 100.0, 100, 100);
        overlay.set_controls(true, 100);
        overlay.scenes = vec![0.0, 20.0, 40.0];
        overlay.reconcile_focus();
        let mut reply = Reply::default();
        for (key, focus) in [
            ("up", SCENE_CELL + 1),
            ("up", SEEK),
            ("down", SCENE_CELL + 1),
            ("left", SCENE_CELL),
            ("down", PLAY),
        ] {
            overlay.navigate(key, 25.0, 110, 110, &mut reply);
            assert_eq!(overlay.focus, focus);
            assert!(reply.action.is_none());
        }
    }

    #[test]
    fn top_seek_uses_the_physical_width_and_a_density_scaled_touch_strip() {
        for (w, h, density) in [
            (1080, 2400, 3.0),
            (1920, 960, 3.0),
            (2560, 1600, 2.0),
            (2560, 1080, 1.0),
        ] {
            let mut overlay = Overlay::new(false);
            overlay.resize(w, h, density);
            overlay.update(media_model(PLAYING), 0, NONE, 25.0, 100.0, 100, 100);
            overlay.set_controls(true, 100);
            overlay.reconcile_focus();

            let w = w as f32;
            let y = density * 48.0 + overlay.viewport.rail_height_px() - 1.0;
            let mut reply = Reply::default();
            overlay.touch(0, 0.0, y, 25.0, 110, 110, &mut reply);
            assert_eq!(overlay.scrub, Some(0.0));
            overlay.touch(2, -20.0, y + 100.0, 25.0, 115, 115, &mut reply);
            assert_eq!(overlay.scrub, Some(0.0));
            overlay.touch(2, (w - 1.0) / 2.0, y + 100.0, 25.0, 120, 120, &mut reply);
            assert_eq!(overlay.scrub, Some(50.0));
            overlay.touch(2, w + 20.0, y + 100.0, 25.0, 130, 130, &mut reply);
            assert_eq!(overlay.scrub, Some(100.0));
            overlay.touch(1, w - 1.0, y + 100.0, 25.0, 140, 140, &mut reply);
            assert_eq!(reply.action, Some(json!({"op":"seek","position":99.0})));

            let mut reply = Reply::default();
            overlay.touch(0, w / 2.0, y + 2.0, 25.0, 150, 150, &mut reply);
            assert!(overlay.scrub.is_none());
            overlay.touch(3, w / 2.0, y + 2.0, 25.0, 160, 160, &mut reply);
            assert!(reply.action.is_none());
        }
    }

    #[test]
    fn top_touch_only_seeks_when_the_rail_is_available() {
        for (flags, duration, visible, menu) in [
            (PLAYING, 100.0, false, Menu::None),
            (IDLE, 100.0, true, Menu::None),
            (PLAYING | LIVE, 100.0, true, Menu::None),
            (PLAYING | PHOTO, 100.0, true, Menu::None),
            (PLAYING, 0.0, true, Menu::None),
            (PLAYING, 100.0, true, Menu::Queue),
            (PLAYING, 100.0, true, Menu::Connect),
        ] {
            let mut overlay = Overlay::new(false);
            overlay.update(media_model(flags), 0, NONE, 25.0, duration, 100, 100);
            overlay.set_controls(visible, 100);
            if menu != Menu::None {
                overlay.open(menu, 100);
            }
            overlay.reconcile_focus();
            let mut reply = Reply::default();
            overlay.touch(0, 630.0, 20.0, 25.0, 110, 110, &mut reply);
            assert!(overlay.scrub.is_none());
            overlay.touch(1, 630.0, 20.0, 25.0, 120, 120, &mut reply);
            assert!(reply.action.is_none());
            if !visible {
                assert!(overlay.controls_visible());
            }
        }
    }

    #[test]
    fn a_seek_gesture_does_not_leak_into_a_menu_or_a_live_stream() {
        for open_menu in [false, true] {
            let mut overlay = Overlay::new(false);
            overlay.update(media_model(PLAYING), 0, NONE, 25.0, 100.0, 100, 100);
            overlay.set_controls(true, 100);
            let mut reply = Reply::default();
            overlay.touch(0, 400.0, 20.0, 25.0, 110, 110, &mut reply);
            assert!(overlay.scrub.is_some());
            if open_menu {
                overlay.navigate("playlists", 25.0, 120, 120, &mut reply);
            } else {
                overlay.update(media_model(PLAYING | LIVE), 0, NONE, 25.0, 100.0, 120, 120);
            }
            overlay.touch(2, 700.0, 30.0, 25.0, 130, 130, &mut reply);
            assert!(overlay.scrub.is_none());
            overlay.touch(1, 800.0, 40.0, 25.0, 140, 140, &mut reply);
            assert!(reply.action.is_none());
            if open_menu {
                assert!(overlay.menu == Menu::Playlists);
            }
        }
    }

    #[test]
    fn a_seek_remains_optimistic_until_a_playback_sample_confirms_it() {
        let mut overlay = Overlay::new(false);
        let playback = || {
            let mut model = Model::default();
            model.0[0] = PLAYING;
            model
        };
        overlay.update(playback(), ITEM_CHANGED, NONE, 75.0, 100.0, 100, 100);
        let mut reply = Reply::default();
        overlay.navigate("fast_forward", 75.0, 110, 110, &mut reply);
        overlay.navigate("fast_forward", 75.0, 120, 120, &mut reply);
        overlay.navigate("fast_forward", 75.0, 130, 130, &mut reply);
        assert_eq!(reply.action, Some(json!({"op":"seek","position":99.0})));
        overlay.update(playback(), 0, NONE, 99.0, 100.0, 140, 140);
        assert_eq!(overlay.shown_position(75.0), 99.0);
        overlay.update(playback(), PLAYBACK_SAMPLE, NONE, 99.0, 100.0, 150, 150);
        assert_eq!(overlay.shown_position(75.0), 75.0);
    }
}

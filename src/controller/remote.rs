use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{
    i18n::Language,
    library::{Library, live, number, text},
};

use super::{
    CHANNEL_DELAY_MS, Controller, Phase, PlayerMedia, channel_clock_ms,
    intent::Target,
    media::{Prefetch, Tier, unavailable},
    playback::Status,
    playlists::{tv_playlist_action, tv_playlist_entry, tv_playlist_step, visible_index},
    power::hdmi_connector,
    queue::Order,
    tracks::Kind,
};

const HIGHLIGHT_DWELL: Duration = Duration::from_millis(900);
const CHANNEL_PREFETCH_DWELL: Duration = Duration::from_millis(350);
const TV_POWER_REPEAT: Duration = Duration::from_millis(600);

const CONTROLS: [&str; 7] = [
    "playlists",
    "previous",
    "rewind",
    "toggle",
    "forward",
    "next",
    "mode",
];

fn seeks(key: &str) -> bool {
    matches!(key, "rewind" | "forward" | "fast_forward")
}

#[derive(Clone, Copy, Default)]
struct TransportButtons {
    audio: bool,
    tracks: (bool, bool),
    power: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Focus {
    Transport(usize),
    Track(Kind),
    Qr,
    Pairing,
    PhotoMusic,
    Language,
    TvPower(Option<Instant>),
    Scene(usize),
    Queue(usize),
    Playlists(String),
}

impl Default for Focus {
    fn default() -> Self {
        Self::Transport(3)
    }
}

impl Focus {
    const PLAYLISTS_BUTTON: Self = Self::Transport(0);
    const MODE: Self = Self::Transport(CONTROLS.len() - 1);
    const TV_POWER: Self = Self::TvPower(None);

    pub(super) fn view(&self) -> (i64, Option<usize>, &'static str) {
        match *self {
            Self::Transport(index) => (-1, None, CONTROLS[index]),
            Self::Track(Kind::Audio) => (-1, None, "audio_track"),
            Self::Track(Kind::Subtitle) => (-1, None, "subtitle_track"),
            Self::Qr => (-1, None, "qr"),
            Self::Pairing => (-1, None, "pairing"),
            Self::PhotoMusic => (-1, None, "music"),
            Self::Language => (-1, None, "language"),
            Self::TvPower(_) => (-1, None, "power"),
            Self::Scene(index) => (-1, Some(index), "toggle"),
            Self::Queue(index) => (index as i64, None, "toggle"),
            Self::Playlists(_) => (-1, None, "playlists"),
        }
    }

    pub(super) fn clamp_scenes(&mut self, count: usize) {
        if matches!(*self, Self::Scene(i) if i >= count) {
            *self = Self::default();
        }
    }

    pub(super) fn clamp_queue(&mut self, count: usize) {
        if matches!(*self, Self::Queue(i) if i >= count) {
            *self = count.checked_sub(1).map(Self::Queue).unwrap_or_default();
        }
    }

    pub(super) fn clamp_tracks(&mut self, available: (bool, bool)) {
        match *self {
            Self::Track(Kind::Audio) if !available.0 => {
                *self = Self::MODE;
            }
            Self::Track(Kind::Subtitle) if !available.1 => {
                *self = if available.0 {
                    Self::Track(Kind::Audio)
                } else {
                    Self::MODE
                };
            }
            _ => {}
        }
    }

    fn refresh_prefetch_deadline(
        &self,
        deadline: &mut Option<Instant>,
        op: &str,
        now: Instant,
        active_playlist: &str,
        channel_preview: bool,
    ) {
        if matches!(
            op,
            "channel_up"
                | "channel_down"
                | "up"
                | "down"
                | "left"
                | "right"
                | "ok"
                | "back"
                | "menu"
        ) {
            // Rearm on every navigation key, even if a repeated key did not
            // change rows. Extraction should not compete with browsing.
            *deadline = match self {
                Self::Queue(_) if channel_preview => Some(now + CHANNEL_PREFETCH_DWELL),
                Self::Queue(_) => Some(now + HIGHLIGHT_DWELL),
                Self::Playlists(key) if key != active_playlist => Some(now + HIGHLIGHT_DWELL),
                _ => None,
            };
        }
    }

    fn clamp_live(&mut self) {
        if matches!(*self, Self::Transport(i) if seeks(CONTROLS[i]))
            || matches!(*self, Self::Scene(_))
        {
            *self = Self::default();
        }
    }

    fn next_in_row(self, mut row: impl Iterator<Item = Self>) -> Self {
        let first = row.next().expect("control row is not empty");
        if self == first {
            row.next().unwrap_or(first)
        } else {
            row.skip_while(|button| *button != self)
                .nth(1)
                .unwrap_or(first)
        }
    }

    fn navigate(
        self,
        key: &str,
        current: usize,
        queue: usize,
        scenes: Option<usize>,
        buttons: TransportButtons,
    ) -> Self {
        // None means live: no seek buttons or scene column.
        let live = scenes.is_none();
        let scenes = scenes.unwrap_or(0);
        match (self, key) {
            (
                focus @ (Self::Transport(_)
                | Self::Track(_)
                | Self::Qr
                | Self::Language
                | Self::TvPower(_)),
                "left" | "right",
            ) => {
                let row = (0..CONTROLS.len())
                    .filter(|&i| !live || !seeks(CONTROLS[i]))
                    .map(Self::Transport)
                    .chain(buttons.tracks.0.then_some(Self::Track(Kind::Audio)))
                    .chain(buttons.tracks.1.then_some(Self::Track(Kind::Subtitle)))
                    .chain(buttons.audio.then_some(Self::Qr))
                    .chain([Self::Language])
                    .chain(buttons.power.then_some(Self::TV_POWER));
                let focus = if matches!(focus, Self::TvPower(_)) {
                    Self::TV_POWER
                } else {
                    focus
                };
                if key == "left" {
                    focus.next_in_row(row.rev())
                } else {
                    focus.next_in_row(row)
                }
            }
            (Self::Qr, "ok") => Self::Pairing,
            (Self::Pairing, "ok" | "back" | "menu") => Self::Qr,
            (Self::Transport(_) | Self::Track(_) | Self::Language | Self::TvPower(_), "up")
                if scenes > 0 =>
            {
                Self::Scene(scenes - 1)
            }
            (
                Self::Transport(_) | Self::Track(_) | Self::Qr | Self::Language | Self::TvPower(_),
                "up" | "down",
            ) if queue > 0 => Self::Queue(current),
            (Self::Queue(i), "up" | "down") => Self::Queue(vertical(i, queue, key == "down")),
            (Self::Scene(i), "up" | "down") => Self::Scene(vertical(i, scenes, key == "down")),
            (Self::Queue(_) | Self::Scene(_), "left") => Self::default(),
            (Self::Scene(_), "right") if queue > 0 => Self::Queue(current),
            (focus, _) => focus,
        }
    }

    fn photo_step(self, right: bool, music: bool, power: bool) -> Self {
        let focus = match self {
            Self::PhotoMusic if music => Self::PhotoMusic,
            Self::Language => Self::Language,
            Self::TvPower(_) if power => Self::TV_POWER,
            _ => Self::default(),
        };
        // Follow the left-to-right layout of the slideshow drawer.
        let row = [Self::default()]
            .into_iter()
            .chain(music.then_some(Self::PhotoMusic))
            .chain([Self::Language])
            .chain(power.then_some(Self::TV_POWER));
        if right {
            focus.next_in_row(row)
        } else {
            focus.next_in_row(row.rev())
        }
    }

    fn slideshow_action(
        &mut self,
        key: &str,
        visible: bool,
        music: bool,
        power: bool,
    ) -> Option<Value> {
        let music_focused = *self == Self::PhotoMusic && music;
        let action = match key {
            "left" | "right" => {
                *self = std::mem::take(self).photo_step(key == "right", music, power);
                return None;
            }
            "ok" if !visible => return None,
            "up" | "rewind" => "previous",
            "down" | "forward" | "fast_forward" => "next",
            "ok" if music_focused => return Some(json!({"op":"toggle"})),
            "play" | "pause" | "toggle" if music_focused => return Some(json!({"op":key})),
            "previous" | "previous_track" | "next" if music => return Some(playback_action(key)),
            "ok" | "toggle" => "toggle",
            "play" => "resume",
            "previous_track" => "previous",
            "pause" | "previous" | "next" | "stop" => key,
            _ => return None,
        };
        Some(json!({"op":"photo","action":action}))
    }

    fn tv_language_action(&self, settings: &Value) -> Option<Value> {
        if *self != Self::Language {
            return None;
        }
        let next = Language::from_settings(settings).next();
        Some(json!({"op":"settings","patch":{"tv_language":next.code()}}))
    }

    fn tv_power_action(&mut self, power: &str, now: Instant) -> Option<Value> {
        let Self::TvPower(last) = self else {
            return None;
        };
        // Leave focus on the control so repeats cannot hit Play or reverse a
        // completed transition. A remapped repeatable key can also act as OK.
        if last
            .replace(now)
            .is_some_and(|at| now.duration_since(at) < TV_POWER_REPEAT)
        {
            return None;
        }
        let action = match power {
            "on" => "standby",
            "standby" => "wake",
            _ => return None,
        };
        Some(json!({"op":"tv_power","action":action}))
    }
}

pub(super) fn vertical(index: usize, count: usize, down: bool) -> usize {
    if down {
        (index + 1) % count
    } else {
        index.checked_sub(1).unwrap_or(count - 1)
    }
}

fn seek(position: f64, delta: f64) -> Value {
    json!({"op":"seek", "position":(position + delta).max(0.)})
}

fn cec_action<'a>(key: &'a str, map: &'a Value) -> &'a str {
    map[key].as_str().unwrap_or(key)
}

pub(super) struct ChannelPreview {
    pub(super) key: String,
    pub(super) until_ms: u64,
}

impl ChannelPreview {
    fn index(&self, lib: &Library, focus: &Focus) -> Option<usize> {
        let Focus::Queue(hint) = *focus else {
            return None;
        };
        if lib.current.as_deref() == Some(&self.key) {
            return None;
        }
        let index = if lib
            .queue
            .get(hint)
            .is_some_and(|item| item["key"] == self.key)
        {
            hint
        } else {
            lib.queue.iter().position(|item| item["key"] == self.key)?
        };
        (!unavailable(&lib.queue[index])).then_some(index)
    }

    fn browse(
        pending: &mut Option<Self>,
        focus: &mut Focus,
        lib: &Library,
        forward: bool,
        now_ms: u64,
    ) {
        let from = match *focus {
            Focus::Queue(index) => Some(index),
            _ => lib.index(),
        };
        let Some(index) = Order::circular_index(lib, from, forward) else {
            return;
        };
        let key = text(&lib.queue[index], "key");
        *focus = Focus::Queue(index);
        if lib.current.as_deref() == Some(key) {
            *pending = None;
            return;
        }
        let until_ms = now_ms + CHANNEL_DELAY_MS;
        if let Some(preview) = pending {
            key.clone_into(&mut preview.key);
            preview.until_ms = until_ms;
        } else {
            *pending = Some(Self {
                key: key.to_owned(),
                until_ms,
            });
        }
    }
}

fn playback_action(op: &str) -> Value {
    match op {
        "previous_track" => json!({"op":"previous","skip_restart":true}),
        _ => json!({"op":op}),
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Previous {
    Restart(f64),
    Track(String),
}

pub(super) fn previous_target(
    lib: &Library,
    order: &Order,
    position: f64,
    skip_restart: bool,
    osd: bool,
) -> Option<Previous> {
    let current = || lib.index().map(|index| &lib.queue[index]);
    if !skip_restart && let Some(item) = current() {
        let start = number(item, "start");
        if position > start + 3. {
            return Some(Previous::Restart(start));
        }
    }
    if let Some(key) = order.previous(lib, osd) {
        return Some(Previous::Track(key));
    }
    let item = current().filter(|item| !live(item))?;
    Some(Previous::Restart(number(item, "start")))
}

impl Controller {
    pub(super) fn mode_target(&self) -> &'static str {
        // Honor the actual source over Auto's prediction (e.g. audio fallback).
        if self.phase == Phase::Loaded {
            return if self.tracks.video { "audio" } else { "video" };
        }
        let mode = &self.lib.settings["mode"];
        if mode == "audio"
            || self.tier == Tier::Audio
            || (mode == "auto" && self.device["recommended"] != "video")
        {
            "video"
        } else {
            "audio"
        }
    }

    pub(super) async fn cec(&mut self, key: String) -> Result<()> {
        // Device events are not keys. Never remap them or show the controls.
        match key.as_str() {
            "tv_ready" | "tv_unavailable" | "tv_power_failed" | "tv_standby" | "tv_on"
            | "tv_wait_input" => return self.tv_power_event(&key).await,
            "tv_hotplug" => {
                self.cancel_channel_preview();
                self.probe();
                return Ok(());
            }
            _ => {}
        }
        self.remote = key;
        let op = cec_action(&self.remote, &self.lib.settings["remote_map"]).to_owned();
        if let Some(action) = self.remote_action(&op) {
            let result = self.command(&action).await;
            self.options
                .activity
                .tv_action(&action, result.as_ref().ok());
            result?;
        }
        Ok(())
    }

    fn can_show_channel_preview(&self) -> bool {
        self.device["display"] == true
            && !self.tv_suspended()
            && self.benchmark.is_none()
            && self.wake.is_none()
            && self.slides.wake.is_none()
    }

    pub(super) fn cancel_channel_preview(&mut self) {
        if self.channel.take().is_some() && matches!(self.focus, Focus::Queue(_)) {
            self.focus = Focus::default();
        }
    }

    pub(super) fn sync_channel_preview(&mut self) -> bool {
        let Some(preview) = &self.channel else {
            return false;
        };
        if self.can_show_channel_preview()
            && Instant::now() < self.overlay_until
            && let Some(index) = preview.index(&self.lib, &self.focus)
        {
            let focus = Focus::Queue(index);
            if self.focus == focus {
                return false;
            }
            self.focus = focus;
        } else {
            self.cancel_channel_preview();
        }
        true
    }

    fn browse_channel(&mut self, forward: bool) -> Option<Value> {
        if self.slides.active() && !self.lib.queue.iter().any(|item| !unavailable(item)) {
            let action = if forward { "next" } else { "previous" };
            return Some(json!({"op":"photo","action":action}));
        }
        if !self.can_show_channel_preview() {
            self.cancel_channel_preview();
            return None;
        }
        self.sync_channel_preview();
        ChannelPreview::browse(
            &mut self.channel,
            &mut self.focus,
            &self.lib,
            forward,
            channel_clock_ms(),
        );
        None
    }

    fn channel_action(&mut self) -> Option<Value> {
        self.sync_channel_preview();
        let preview = self.channel.take()?;
        self.focus = Focus::default();
        // Browsing uses the playback order without playing or consuming a
        // repeat for the skipped entries. Confirm a direct entry selection.
        Some(json!({"op":"play","key":preview.key}))
    }

    pub(super) async fn commit_channel(&mut self) -> Result<()> {
        // Unplugging HDMI without CEC can happen between the periodic probes.
        if let Some(connector) = hdmi_connector(&self.device)
            && !tokio::fs::read_to_string(
                std::path::Path::new("/sys/class/drm")
                    .join(connector)
                    .join("status"),
            )
            .await
            .is_ok_and(|status| status.trim() == "connected")
        {
            self.cancel_channel_preview();
            self.probe();
            return Ok(());
        }
        if let Some(action) = self.channel_action() {
            let result = self.command_with_play_wake(&action, false).await;
            self.options
                .activity
                .tv_action(&action, result.as_ref().ok());
            result?;
        }
        Ok(())
    }

    fn slideshow_remote(
        &mut self,
        key: &str,
        visible: bool,
        now: Instant,
        power: bool,
    ) -> Option<Value> {
        if self.focus == Focus::Pairing && matches!(key, "ok" | "menu" | "back") {
            self.focus = Focus::default();
            return None;
        }
        match key {
            "menu" => {
                self.focus = Focus::Pairing;
                self.overlay_until = now + Duration::from_secs(60);
                None
            }
            "back" => {
                self.focus = Focus::default();
                self.overlay_until = now;
                None
            }
            _ => self
                .focus
                .slideshow_action(key, visible, !self.lib.queue.is_empty(), power),
        }
    }

    fn remote_controls(&self, live: bool, tracks: (bool, bool)) -> (bool, (bool, bool)) {
        if self.phase == Phase::Snapshots {
            return (false, (false, false));
        }
        let audio = match &self.player_media {
            PlayerMedia::Active { video, .. } => !video || self.tracks.audio_screen(),
            PlayerMedia::Transition => false,
            PlayerMedia::Idle if self.player.status() == Some(Status::Loading) => {
                let mode = &self.lib.settings["mode"];
                mode != "video" && (mode == "audio" || self.device["recommended"] != "video")
            }
            PlayerMedia::Idle if live && self.player.status() == Some(Status::Paused) => true,
            PlayerMedia::Idle => return (false, (false, false)),
        };
        (audio, (tracks.0, !audio && tracks.1))
    }

    pub(super) fn prefetch_highlight(&mut self, now: Instant) {
        let Some(at) = self.focus_prefetch_at else {
            return;
        };
        if now >= self.overlay_until
            || !self.can_show_channel_preview()
            || self
                .channel
                .as_ref()
                .is_some_and(|preview| preview.until_ms <= channel_clock_ms())
        {
            self.focus_prefetch_at = None;
            return;
        }
        if now < at
            || self.source_loading.is_some()
            || self.prefetch.as_ref().is_some_and(Prefetch::is_running)
        {
            return;
        }
        self.focus_prefetch_at = None;
        let (playlist, candidate) = match &self.focus {
            Focus::Queue(index) => {
                let item = match &self.channel {
                    Some(channel) => channel
                        .index(&self.lib, &self.focus)
                        .and_then(|index| self.lib.queue.get(index)),
                    None => self.lib.queue.get(*index),
                };
                let candidate =
                    item.map(|item| (Target::Entry(text(item, "key").to_owned()), item.clone()));
                (self.lib.active_playlist.clone(), candidate)
            }
            Focus::Playlists(key) => {
                let candidate = tv_playlist_entry(&self.lib, key)
                    .map(|item| (Target::Resume(text(item, "key").to_owned()), item.clone()));
                (key.clone(), candidate)
            }
            _ => return,
        };
        self.prepare_intent(playlist, candidate);
    }

    // Web D-pad presses use the same focus state, but never masquerade as
    // physical keys in CEC diagnostics or go through the user's key remap.
    pub(super) fn remote_action(&mut self, op: &str) -> Option<Value> {
        let now = Instant::now();
        let action = self.navigate_remote(op, now);
        self.focus.refresh_prefetch_deadline(
            &mut self.focus_prefetch_at,
            op,
            now,
            &self.lib.active_playlist,
            self.channel.is_some(),
        );
        action
    }

    fn navigate_remote(&mut self, op: &str, now: Instant) -> Option<Value> {
        let visible = now < self.overlay_until;
        if !visible {
            self.focus = Focus::default();
        }
        self.note_interaction(now);
        self.overlay_until = now + Duration::from_secs(8);
        match op {
            "channel_up" | "channel_down" => return self.browse_channel(op == "channel_up"),
            "ok" if self.channel.is_some() => return self.channel_action(),
            // Keep the focus, but let arrows navigate it without any timer.
            "up" | "down" | "left" | "right" | "back" | "menu" => self.channel = None,
            "play" | "pause" | "toggle" | "next" | "previous" | "previous_track" | "stop"
            | "rewind" | "forward" | "fast_forward" => self.cancel_channel_preview(),
            _ => {}
        }
        // The first Back only reveals controls, including during a slideshow.
        if op == "back" && !visible {
            return None;
        }
        let power = self.tv_power();
        if op == "ok" {
            if matches!(self.focus, Focus::TvPower(_)) {
                return self.focus.tv_power_action(power, now);
            }
            if let Some(action) = self.focus.tv_language_action(&self.lib.settings) {
                return Some(action);
            }
        }
        let power = power != "unavailable";
        if self.slides.active() && !matches!(op, "volume_up" | "volume_down" | "mute") {
            return self.slideshow_remote(op, visible, now, power);
        }
        if let Focus::Playlists(key) = &mut self.focus {
            match op {
                "up" | "down" => {
                    tv_playlist_step(&self.lib, key, op == "down");
                    return None;
                }
                "left" => {
                    self.focus = if self.lib.queue.is_empty() {
                        Focus::PLAYLISTS_BUTTON
                    } else {
                        Focus::Queue(self.lib.index().unwrap_or(0))
                    };
                    return None;
                }
                "back" => {
                    self.focus = Focus::PLAYLISTS_BUTTON;
                    return None;
                }
                "right" => return None,
                "ok" => {
                    let key = &self.lib.playlists[visible_index(&self.lib, key)].key;
                    if *key == self.lib.active_playlist {
                        if !self.lib.queue.is_empty() {
                            self.focus = Focus::Queue(self.lib.index().unwrap_or(0));
                        }
                        return None;
                    }
                    let action = tv_playlist_action(&self.lib, key)?;
                    self.focus = Focus::default();
                    return Some(action);
                }
                _ => {}
            }
        }
        if (op == "ok" && self.focus == Focus::PLAYLISTS_BUTTON)
            || (op == "right" && matches!(self.focus, Focus::Queue(_)))
        {
            self.focus = Focus::Playlists(self.lib.active_playlist.clone());
            return None;
        }
        let live = self.current().is_some_and(live);
        if live {
            self.focus.clamp_live();
            if seeks(op) {
                return None;
            }
        }
        let tracks = self.track_controls();
        let (audio, visible_tracks) = self.remote_controls(live, tracks);
        self.focus.clamp_tracks(visible_tracks);
        if !audio && matches!(self.focus, Focus::Qr | Focus::Pairing) {
            self.focus = Focus::default();
        }
        if matches!(op, "up" | "down" | "left" | "right")
            || (op == "ok" && self.focus == Focus::Qr)
            || (self.focus == Focus::Pairing && matches!(op, "ok" | "menu" | "back"))
        {
            let end = (!live).then(|| {
                // Enter the column on the screen, not at the end of a cached video.
                if matches!(self.focus, Focus::Scene(_)) {
                    self.player.scene_count()
                } else {
                    self.player.scene_window_end()
                }
            });
            self.focus = std::mem::take(&mut self.focus).navigate(
                op,
                self.lib.index().unwrap_or(0),
                self.lib.queue.len(),
                end,
                TransportButtons {
                    audio,
                    tracks: visible_tracks,
                    power,
                },
            );
            if self.focus == Focus::Pairing {
                self.overlay_until = now + Duration::from_secs(60);
            }
            return None;
        }
        let op = match op {
            "back" | "menu" => {
                if (op == "menu" && visible)
                    || (op == "back"
                        && matches!(
                            self.focus,
                            Focus::Transport(_)
                                | Focus::Track(_)
                                | Focus::Language
                                | Focus::TvPower(_)
                        ))
                {
                    self.overlay_until = now;
                }
                self.focus = Focus::default();
                return None;
            }
            "ok" => match self.focus {
                Focus::Transport(i) if matches!(CONTROLS[i], "next" | "previous") => {
                    return Some(json!({"op":CONTROLS[i], "_osd_wrap":true}));
                }
                Focus::Transport(i) => CONTROLS[i],
                Focus::Track(kind) => return self.remote_track(kind),
                Focus::Qr
                | Focus::Pairing
                | Focus::PhotoMusic
                | Focus::Playlists(_)
                | Focus::Language
                | Focus::TvPower(_) => unreachable!(),
                Focus::Scene(i) => {
                    self.focus = Focus::default();
                    let position = self.player.scene_position(i)?;
                    return Some(json!({"op":"seek", "position":position}));
                }
                Focus::Queue(i) => {
                    self.focus = Focus::default();
                    let item = self.lib.queue.get(i)?;
                    return Some(json!({"op":"play", "key":item["key"]}));
                }
            },
            "audio_track" if tracks.0 => return self.remote_track(Kind::Audio),
            "subtitle_track" if tracks.1 => return self.remote_track(Kind::Subtitle),
            // Direct media buttons do not depend on the selected on-screen control.
            "play" | "pause" | "toggle" | "next" | "previous" | "previous_track" | "stop"
            | "rewind" | "fast_forward" => {
                self.focus = Focus::default();
                op
            }
            "volume_up" | "volume_down" | "mute" => op,
            _ => return None,
        };
        Some(match op {
            "mode" => {
                self.focus = Focus::default();
                json!({"op":"settings","patch":{"mode":self.mode_target()}})
            }
            "rewind" => seek(self.position(), -10.),
            "forward" | "fast_forward" => seek(self.position(), 10.),
            "volume_up" | "volume_down" | "mute" => {
                let volume = self.lib.settings["volume"].as_u64().unwrap_or(55);
                let volume = match op {
                    "volume_up" => (volume + 5).min(100),
                    "volume_down" => volume.saturating_sub(5),
                    _ if volume > 0 => 0,
                    _ => self.last_volume,
                };
                json!({"op":"settings","patch":{"volume":volume}})
            }
            _ => playback_action(op),
        })
    }

    fn remote_track(&mut self, kind: Kind) -> Option<Value> {
        self.focus = Focus::Track(kind);
        Some(json!({"op":kind.op(), "key":self.current()?["key"], "cycle":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport(audio: bool, tracks: (bool, bool)) -> TransportButtons {
        TransportButtons {
            audio,
            tracks,
            power: false,
        }
    }

    #[test]
    fn channel_defaults_use_physical_key_mappings_not_transport_mappings() {
        let settings = json!({"next":"mute","previous":"stop"});
        assert_eq!(cec_action("channel_up", &settings), "channel_up");
        assert_eq!(cec_action("channel_down", &settings), "channel_down");
        assert_eq!(cec_action("next", &settings), "mute");
        assert_eq!(cec_action("previous", &settings), "stop");

        let settings = json!({"channel_up":"mute","channel_down":"next","next":"channel_up"});
        assert_eq!(cec_action("channel_up", &settings), "mute");
        assert_eq!(cec_action("channel_down", &settings), "next");
        assert_eq!(cec_action("next", &settings), "channel_up");
    }

    #[test]
    fn previous_track_still_selects_the_prior_entry_past_the_restart_threshold() {
        let lib = Library {
            queue: vec![json!({"key":"first"}), json!({"key":"second","start":20})].into(),
            current: Some("second".into()),
            ..Library::default()
        };
        let order = Order::default();
        let empty = json!({});
        let mapped = json!({"channel_down":"previous_track"});
        for (key, map, expected) in [
            ("channel_down", &mapped, Previous::Track("first".into())),
            ("previous", &empty, Previous::Restart(20.)),
        ] {
            let command = playback_action(cec_action(key, map));
            assert_eq!(command["op"], "previous");
            assert_eq!(
                previous_target(&lib, &order, 24., command["skip_restart"] == true, false),
                Some(expected)
            );
        }
        assert_eq!(
            previous_target(&lib, &order, 23., false, false),
            Some(Previous::Track("first".into()))
        );
    }

    #[test]
    fn osd_previous_wraps_without_overriding_the_restart_threshold() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"first","start":10}),
                json!({"key":"last-playable"}),
                json!({"key":"private","status":"private"}),
            ]
            .into(),
            current: Some("first".into()),
            ..Library::default()
        };
        let order = Order::default();
        assert_eq!(
            previous_target(&lib, &order, 13., false, true),
            Some(Previous::Track("last-playable".into()))
        );
        assert_eq!(
            previous_target(&lib, &order, 14., false, true),
            Some(Previous::Restart(10.))
        );
        assert_eq!(
            previous_target(&lib, &order, 13., false, false),
            Some(Previous::Restart(10.))
        );
        lib.queue.truncate(1);
        assert_eq!(
            previous_target(&lib, &order, 13., false, true),
            Some(Previous::Restart(10.))
        );
        lib.queue.clear();
        lib.current = None;
        assert_eq!(previous_target(&lib, &order, 0., false, true), None);
    }

    #[test]
    fn channel_browsing_wraps_past_unavailable_entries_independent_of_repeat() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"head","status":"deleted"}),
                json!({"key":"first"}),
                json!({"key":"private","status":"private"}),
                json!({"key":"second"}),
                json!({"key":"tail","status":"unavailable"}),
            ]
            .into(),
            current: Some("first".into()),
            ..Library::default()
        };
        for repeat in ["off", "one", "all"] {
            let playback = lib.active_playback_mut();
            playback.repeat = repeat.into();
            playback.repeat_limit = 1;
            playback.repeats = 1;
            playback.reshuffle = true;
            assert_eq!(Order::circular_index(&lib, lib.index(), false), Some(3));
            assert_eq!(Order::circular_index(&lib, Some(3), true), Some(1));
            assert_eq!(Order::circular_index(&lib, Some(1), true), Some(3));
            assert_eq!(Order::circular_index(&lib, Some(3), false), Some(1));
        }
    }

    #[test]
    fn channel_browsing_does_not_arm_a_timer_for_empty_or_unchanged_selection() {
        let mut lib = Library::default();
        let mut pending = None;
        let mut focus = Focus::default();
        ChannelPreview::browse(&mut pending, &mut focus, &lib, false, 100);
        assert_eq!(focus, Focus::default());
        assert!(pending.is_none());

        lib.queue.push(json!({"key":"only"}));
        ChannelPreview::browse(&mut pending, &mut focus, &lib, false, 200);
        assert_eq!(focus, Focus::Queue(0));
        assert_eq!(
            pending.take().map(|preview| preview.key),
            Some("only".into())
        );

        lib.current = Some("only".into());
        for forward in [true, false] {
            ChannelPreview::browse(&mut pending, &mut focus, &lib, forward, 300);
            assert_eq!(focus, Focus::Queue(0));
            assert!(pending.is_none());
        }
    }

    #[test]
    fn repeated_navigation_postpones_preparation_until_the_picker_settles() {
        let start = Instant::now();
        let mut deadline = None;
        let active = "playing";
        let picked = Focus::Playlists("picked".into());

        for step in 0..4 {
            let press = start + Duration::from_millis(step * 500);
            picked.refresh_prefetch_deadline(&mut deadline, "down", press, active, false);
            assert!(deadline.is_some_and(|at| at > press + Duration::from_millis(500)));
        }
        let last = start + Duration::from_millis(1_500);
        assert!(deadline.is_some_and(|at| at <= last + Duration::from_secs(1)));

        Focus::Playlists(active.into()).refresh_prefetch_deadline(
            &mut deadline,
            "down",
            last,
            active,
            false,
        );
        assert_eq!(deadline, None);

        Focus::Queue(1).refresh_prefetch_deadline(&mut deadline, "channel_up", last, active, true);
        assert!(deadline.is_some_and(|at| at < last + Duration::from_millis(500)));
    }

    #[test]
    fn rapid_channel_presses_replace_the_deadline_and_retreat_to_current() {
        let lib = Library {
            queue: vec![
                json!({"key":"first"}),
                json!({"key":"second"}),
                json!({"key":"third"}),
            ]
            .into(),
            current: Some("first".into()),
            ..Library::default()
        };
        let mut pending = None;
        let mut focus = Focus::default();
        for (now, forward, index, key) in [
            (100, true, 1, Some("second")),
            (200, true, 2, Some("third")),
            (300, true, 0, None),
            (400, false, 2, Some("third")),
            (500, false, 1, Some("second")),
            (600, false, 0, None),
        ] {
            ChannelPreview::browse(&mut pending, &mut focus, &lib, forward, now);
            assert_eq!(focus, Focus::Queue(index));
            assert_eq!(
                pending
                    .as_ref()
                    .map(|preview| (preview.key.as_str(), preview.until_ms)),
                key.map(|key| (key, now + 2_000))
            );
        }
    }

    #[test]
    fn channel_target_follows_key_but_cannot_select_missing_or_current_entry() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"current"}),
                json!({"key":"target"}),
                json!({"key":"other"}),
            ]
            .into(),
            current: Some("current".into()),
            ..Library::default()
        };
        let preview = ChannelPreview {
            key: "target".into(),
            until_ms: CHANNEL_DELAY_MS,
        };
        lib.queue.swap(1, 2);
        assert_eq!(preview.index(&lib, &Focus::Queue(1)), Some(2));

        lib.queue[2]["status"] = json!("deleted");
        assert_eq!(preview.index(&lib, &Focus::Queue(2)), None);
        lib.queue[2]["status"] = json!("ready");
        lib.current = Some("target".into());
        assert_eq!(preview.index(&lib, &Focus::Queue(2)), None);
        lib.current = Some("current".into());
        lib.queue.pop();
        assert_eq!(preview.index(&lib, &Focus::Queue(2)), None);
    }

    #[test]
    fn navigate_transport_scenes_and_queue_with_arrows_only() {
        let mut focus = Focus::default();
        for (key, view) in [
            ("left", (-1, None, "rewind")),
            ("left", (-1, None, "previous")),
            ("left", (-1, None, "playlists")),
            ("up", (-1, Some(1), "toggle")),
            ("up", (-1, Some(0), "toggle")),
            ("up", (-1, Some(1), "toggle")),
            ("down", (-1, Some(0), "toggle")),
            ("right", (4, None, "toggle")),
            ("down", (5, None, "toggle")),
            ("down", (0, None, "toggle")),
            ("up", (5, None, "toggle")),
            ("left", (-1, None, "toggle")),
            ("down", (4, None, "toggle")),
            ("left", (-1, None, "toggle")),
            ("right", (-1, None, "forward")),
            ("right", (-1, None, "next")),
        ] {
            focus = focus.navigate(key, 4, 6, Some(2), transport(true, (false, false)));
            assert_eq!(focus.view(), view);
        }
    }

    #[test]
    fn live_transport_arrows_skip_seek_and_still_reach_the_queue() {
        let mut focus = Focus::default();
        for (key, target) in [
            ("left", "previous"),
            ("left", "playlists"),
            ("left", "language"),
            ("left", "qr"),
            ("right", "language"),
            ("right", "playlists"),
            ("right", "previous"),
            ("right", "toggle"),
            ("right", "next"),
            ("right", "mode"),
            ("right", "qr"),
            ("left", "mode"),
            ("left", "next"),
            ("left", "toggle"),
        ] {
            focus = focus.navigate(key, 1, 3, None, transport(true, (false, false)));
            assert_eq!(focus.view().2, target);
        }
        let buttons = transport(true, (false, false));
        assert_eq!(focus.navigate("up", 1, 3, None, buttons), Focus::Queue(1));
        assert_eq!(
            Focus::Queue(1).navigate("left", 1, 3, None, buttons),
            Focus::default()
        );
    }

    #[test]
    fn pairing_is_audio_only_and_does_not_consume_a_playback_action() {
        let video = TransportButtons::default();
        let button = Focus::MODE.navigate("right", 0, 0, Some(0), video);
        assert_eq!(button, Focus::Language);
        assert_eq!(button.navigate("left", 0, 0, Some(0), video), Focus::MODE);

        let audio = transport(true, (false, false));
        let button = Focus::MODE.navigate("right", 0, 1, Some(0), audio);
        assert_eq!(button, Focus::Qr);
        assert_eq!(
            Focus::Qr.navigate("left", 0, 1, Some(0), audio),
            Focus::MODE
        );
        let code = button.navigate("ok", 0, 1, Some(0), audio);
        assert_eq!(code.view().2, "pairing");
        for key in ["ok", "back", "menu"] {
            assert_eq!(
                Focus::Pairing.navigate(key, 0, 1, Some(0), audio),
                Focus::Qr
            );
        }
    }

    #[test]
    fn track_and_qr_buttons_wrap_with_their_transport_row() {
        for (is_audio, tracks, last) in [
            (false, (true, true), "subtitle_track"),
            (true, (true, false), "qr"),
        ] {
            let mut focus = Focus::MODE;
            for (key, target) in [
                ("right", "audio_track"),
                ("right", last),
                ("right", "language"),
                ("right", "playlists"),
                ("left", "language"),
                ("left", last),
                ("left", "audio_track"),
                ("left", "mode"),
            ] {
                focus = focus.navigate(key, 1, 3, Some(2), transport(is_audio, tracks));
                assert_eq!(focus.view().2, target);
            }
        }

        let mut focus = Focus::Track(Kind::Subtitle);
        focus.clamp_tracks((true, false));
        assert_eq!(focus, Focus::Track(Kind::Audio));
        focus.clamp_tracks((false, false));
        assert_eq!(focus, Focus::MODE);
    }

    #[test]
    fn power_wraps_with_visible_controls_and_is_skipped_when_unsupported() {
        for (mut buttons, last, scenes) in [
            (TransportButtons::default(), Focus::MODE, Some(0)),
            (
                transport(false, (true, true)),
                Focus::Track(Kind::Subtitle),
                Some(2),
            ),
            (transport(true, (true, false)), Focus::Qr, None),
        ] {
            assert_eq!(
                Focus::PLAYLISTS_BUTTON.navigate("left", 0, 1, scenes, buttons),
                Focus::Language
            );
            assert_eq!(
                Focus::Language.navigate("left", 0, 1, scenes, buttons),
                last
            );

            buttons.power = true;
            let power = Focus::Language.navigate("right", 0, 1, scenes, buttons);
            assert_eq!(power.view(), (-1, None, "power"));
            assert_eq!(
                power.navigate("right", 0, 1, scenes, buttons),
                Focus::PLAYLISTS_BUTTON
            );
            assert_eq!(
                Focus::PLAYLISTS_BUTTON.navigate("left", 0, 1, scenes, buttons),
                Focus::TV_POWER
            );
            assert_eq!(
                Focus::TvPower(Some(Instant::now())).navigate("left", 0, 1, scenes, buttons),
                Focus::Language
            );

            buttons.power = false;
            assert_eq!(
                Focus::TV_POWER.navigate("left", 0, 1, scenes, buttons),
                Focus::Language
            );
        }
    }

    #[test]
    fn power_ok_uses_an_explicit_target_and_held_presses_cannot_reverse_it() {
        let now = Instant::now();
        for (state, target) in [("on", "standby"), ("standby", "wake")] {
            let mut focus = Focus::TV_POWER;
            assert_eq!(
                focus.tv_power_action(state, now),
                Some(json!({"op":"tv_power","action":target}))
            );
            let (settled, reverse) = if state == "on" {
                ("standby", "wake")
            } else {
                ("on", "standby")
            };
            for ms in [350, 470, 590, 710] {
                assert_eq!(
                    focus.tv_power_action(settled, now + Duration::from_millis(ms)),
                    None
                );
            }
            assert_eq!(
                focus.tv_power_action(settled, now + Duration::from_millis(1_500)),
                Some(json!({"op":"tv_power","action":reverse}))
            );
        }
        for state in ["unavailable", "sleeping", "waking"] {
            let mut focus = Focus::TV_POWER;
            assert_eq!(focus.tv_power_action(state, now), None);
        }
        assert_eq!(Focus::default().tv_power_action("on", now), None);
    }

    #[test]
    fn language_ok_cycles_through_supported_languages_and_wraps() {
        let mut lib = Library::default();
        let focus = Focus::MODE.navigate("right", 0, 0, Some(0), TransportButtons::default());
        for code in ["fr", "es", "sk", "cs", "pl", "uk", "hu", "de", "en"] {
            let action = focus.tv_language_action(&lib.settings).unwrap();
            assert_eq!(action["op"], "settings");
            lib.configure(&action["patch"]).unwrap();
            assert_eq!(lib.settings["tv_language"], code);
            assert_eq!(focus.view().2, "language");
        }
    }

    #[test]
    fn slideshow_horizontal_arrows_move_and_wrap_from_the_default_control() {
        for (music, power, controls) in [
            (false, false, &["toggle", "language"][..]),
            (false, true, &["toggle", "language", "power"][..]),
            (true, false, &["toggle", "music", "language"][..]),
            (true, true, &["toggle", "music", "language", "power"][..]),
        ] {
            let mut focus = Focus::default();
            for (step, target) in controls.iter().skip(1).chain(controls.first()).enumerate() {
                assert_eq!(
                    focus.slideshow_action("right", step > 0, music, power),
                    None
                );
                assert_eq!(focus.view().2, *target);
            }
            for (step, target) in controls.iter().rev().enumerate() {
                assert_eq!(focus.slideshow_action("left", step > 0, music, power), None);
                assert_eq!(focus.view().2, *target);
            }
        }
        assert_eq!(
            Focus::TvPower(Some(Instant::now())).photo_step(false, true, true),
            Focus::Language
        );
        assert_eq!(
            Focus::TV_POWER.photo_step(false, false, false),
            Focus::Language
        );
    }

    #[test]
    fn slideshow_vertical_arrows_browse_slides_without_changing_focus() {
        let mut focus = Focus::PhotoMusic;
        for (key, action) in [
            ("up", "previous"),
            ("down", "next"),
            ("rewind", "previous"),
            ("forward", "next"),
            ("fast_forward", "next"),
            ("stop", "stop"),
        ] {
            assert_eq!(
                focus.slideshow_action(key, true, true, true),
                Some(json!({"op":"photo","action":action}))
            );
            assert_eq!(focus, Focus::PhotoMusic);
        }
        assert_eq!(
            focus.slideshow_action("ok", true, true, true),
            Some(json!({"op":"toggle"}))
        );
        assert_eq!(
            focus.slideshow_action("previous_track", true, true, true),
            Some(json!({"op":"previous","skip_restart":true}))
        );

        let mut focus = Focus::default();
        assert_eq!(focus.slideshow_action("ok", false, false, false), None);
        assert_eq!(
            focus.slideshow_action("ok", true, false, false),
            Some(json!({"op":"photo","action":"toggle"}))
        );
    }

    #[test]
    fn long_scene_history_scrolls_to_both_ends_and_back_to_transport() {
        let mut focus = Focus::default();
        let controls = transport(true, (false, false));
        for index in (0..24).rev() {
            focus = focus.navigate("up", 1, 2, Some(24), controls);
            assert_eq!(focus, Focus::Scene(index));
        }
        focus = focus.navigate("up", 1, 2, Some(24), controls);
        assert_eq!(focus, Focus::Scene(23));
        for index in 0..24 {
            focus = focus.navigate("down", 1, 2, Some(24), controls);
            assert_eq!(focus, Focus::Scene(index));
        }
        assert_eq!(
            focus.navigate("left", 1, 2, Some(24), controls),
            Focus::default()
        );
    }

    #[test]
    fn vertical_arrows_stay_on_a_single_row_and_skip_empty_columns() {
        let controls = TransportButtons::default();
        assert_eq!(Focus::default().view().2, "toggle");
        for key in ["up", "down"] {
            assert_eq!(
                Focus::default().navigate(key, 0, 0, Some(0), controls),
                Focus::default()
            );
            assert_eq!(
                Focus::Queue(0).navigate(key, 0, 1, Some(1), controls),
                Focus::Queue(0)
            );
            assert_eq!(
                Focus::Scene(0).navigate(key, 0, 1, Some(1), controls),
                Focus::Scene(0)
            );
        }
    }

    #[test]
    fn web_edits_and_seek_cannot_leave_a_missing_target_focused() {
        let mut focus = Focus::default().navigate("up", 2, 4, Some(0), TransportButtons::default());
        focus.clamp_queue(1);
        assert_eq!(focus.view().0, 0);
        focus.clamp_queue(0);
        assert_eq!(focus, Focus::default());
        focus = focus.navigate("up", 0, 0, Some(3), transport(true, (false, false)));
        focus.clamp_scenes(0);
        assert_eq!(focus, Focus::default());
        assert_eq!(seek(3., -10.)["position"], 0.);
    }
}

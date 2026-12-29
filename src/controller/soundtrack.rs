//! A presentation never makes a family clip the current music queue entry.
//! In shows with clips, music uses a separate audio clock from the start so
//! changing to muted video never interrupts music to move it off the display.
use super::{Controller, Job, Phase, Tier, Update, media, playback::Status, player, queue};
use crate::library::{LIMIT, immich, immich_item, live, number, text};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time,
};

// The display player sends events to the same channel as music. Reserve the
// high half of the sequence space so late EOFs cannot advance the wrong list.
pub(super) const VIDEO_GENERATION: u64 = 1 << 63;

struct Clip {
    generation: u64,
    epoch: u64,
    item: Value,
    silent: bool,
    audio_sink: Option<String>,
    paused: bool,
    position: f64,
    pending: Option<Job>,
    ready: bool,
}

impl Clip {
    fn observe(&mut self, state: &Value) {
        if !self.silent {
            let sink = state["audio_sink"].as_str();
            if self.audio_sink.as_deref() != sink {
                self.audio_sink = sink.map(str::to_owned);
            }
        }
        if matches!(text(state, "status"), "playing" | "paused" | "buffering")
            && let Some(position) = state["position"].as_f64()
        {
            self.position = position;
        }
    }
}

struct Bookmark {
    key: Option<String>,
    position: f64,
    playing: bool,
    paused: bool,
    order: queue::Order,
}

impl Bookmark {
    fn reopen_paused(&self, display: bool, suspended: bool) -> Option<bool> {
        (self.playing && display && !suspended).then_some(self.paused)
    }
}

#[derive(Default)]
pub(super) struct Soundtrack {
    pub active: bool,
    pub audio: Option<mpsc::Sender<player::Control>>,
    bookmark: Option<Bookmark>,
    clip: Option<Clip>,
    held_for_clip: bool,
    serial: u64,
}

impl Soundtrack {
    pub(super) fn has_playlist(&self) -> bool {
        self.bookmark.is_some()
    }

    pub fn using_display_audio(&self) -> bool {
        self.held_for_clip || self.clip.as_ref().is_some_and(|clip| !clip.silent)
    }

    pub(super) fn display_sink(&self) -> Option<&str> {
        self.clip.as_ref()?.audio_sink.as_deref()
    }

    pub(super) fn clip_position(&self) -> Option<f64> {
        self.clip.as_ref().map(|clip| clip.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_a_muted_clip_can_use_its_last_playback_position() {
        let mut clip = Clip {
            generation: VIDEO_GENERATION,
            epoch: 1,
            item: Value::Null,
            silent: true,
            audio_sink: None,
            paused: true,
            position: 13.,
            pending: None,
            ready: true,
        };
        clip.observe(&json!({"status":"paused","position":18.75,"audio_sink":"HDMI"}));
        clip.observe(&json!({"status":"idle","position":0}));
        assert_eq!(clip.position, 18.75);
        assert_eq!(clip.audio_sink, None);
    }

    #[test]
    fn stopping_a_soundtrack_in_standby_never_reopens_pre_show_playback() {
        let mut bookmark = Bookmark {
            key: Some("video".into()),
            position: 37.,
            playing: true,
            paused: false,
            order: queue::Order::default(),
        };
        // A TV can keep its HDMI connection during standby despite
        // pre-show playback still being suspended.
        assert_eq!(bookmark.reopen_paused(true, true), None);
        assert_eq!(bookmark.reopen_paused(true, false), Some(false));
        bookmark.paused = true;
        assert_eq!(bookmark.reopen_paused(true, false), Some(true));
    }
}

pub(super) async fn deliver(
    tx: &mpsc::Sender<player::Control>,
    control: player::Control,
) -> Result<()> {
    time::timeout(Duration::from_secs(1), tx.send(control))
        .await
        .context("Media player is busy")?
        .context("Media player stopped unexpectedly")?;
    Ok(())
}

async fn wait_for_audio_release(tx: &mpsc::Sender<player::Control>) -> Result<()> {
    let (release, released) = oneshot::channel();
    deliver(tx, player::Control::AudioRelease(release)).await?;
    time::timeout(Duration::from_secs(3), released)
        .await
        .context("The audio output did not become available")?
        .context("Media player stopped unexpectedly")?;
    Ok(())
}

impl Controller {
    pub(super) fn playback_settings(&self, item: &Value, tier: Tier) -> Value {
        let mut settings = media::effective(&self.lib.settings, &self.device, tier);
        if self.soundtrack.active {
            settings["mode"] = json!("audio");
            settings["scenes"] = json!("off");
        } else if (immich(item) || live(item))
            && tier != Tier::Audio
            && self.device["display"] == true
        {
            // These sources offer a single representation, not a YouTube codec ladder.
            if self.lib.settings["mode"] != "audio"
                || self.direct_video.as_deref() == Some(text(item, "key"))
            {
                settings["mode"] = json!("video");
            }
        }
        settings
    }

    pub(super) async fn send_photo(&mut self, frame: Option<player::photos::Frame>) -> Result<()> {
        self.send(player::Control::Photo(frame)).await
    }

    pub(super) async fn sync_soundtrack_output(&mut self) -> Result<()> {
        let Some(audio) = &self.soundtrack.audio else {
            return Ok(());
        };
        // The music player needs the same sink inventory, but must never
        // open the display already owned by the silent slideshow player.
        let state = json!({
            "device": {
                "display": false,
                "audio_devices": self.device["audio_devices"],
                "auto_audio_device": self.device["auto_audio_device"],
            },
            "settings": { "audio_device": self.lib.settings["audio_device"] }
        });
        deliver(audio, player::Control::View { state, queue: None }).await
    }

    pub(super) async fn play_photo_music(&mut self, playlist: &str, parallel: bool) -> Result<()> {
        let mut incoming = if playlist.is_empty() {
            Vec::new()
        } else {
            let items = queue::music_items(self.lib.items_view(playlist)?);
            ensure!(
                !items.is_empty(),
                "Choose a playlist with playable YouTube music"
            );
            ensure!(
                self.lib.size() + items.len() <= LIMIT,
                "Not enough queue space for this soundtrack"
            );
            items
        };
        let restart = self.phase.wants_media()
            && (parallel || self.phase != Phase::Loaded || self.tracks.video);
        let position = self.position();
        if restart || !incoming.is_empty() {
            self.unload().await?;
        }
        if parallel && let Err(error) = wait_for_audio_release(&self.controls).await {
            if restart {
                self.paused = true;
                self.passive(Phase::Selected, Status::Paused, position);
            }
            return Err(error);
        }
        self.prefetch = None;
        self.preview_job = None;
        self.prefetch_attempted = false;
        self.soundtrack.active = true;
        if parallel {
            // Start lazily at the first audio load and exit on sender drop.
            let (tx, rx) = mpsc::channel(16);
            self.soundtrack.audio = Some(tx);
            tokio::spawn(player::run(
                rx,
                self.player_tx.clone(),
                self.options.runtime.clone(),
                self.cache.clone(),
                mpsc::channel(1).1,
            ));
            self.sync_soundtrack_output().await?;
        }
        if !incoming.is_empty() {
            self.soundtrack.bookmark = Some(Bookmark {
                key: self.lib.current.clone(),
                position,
                playing: self.phase.wants_media(),
                paused: self.paused,
                order: std::mem::take(&mut self.order),
            });
            let first = text(&incoming[0], "key").to_owned();
            for entry in &mut incoming {
                entry["presentation_music"] = json!(true);
            }
            self.lib.queue.append(&mut incoming);
            self.structural();
            self.select(first, None, false).await?;
        } else if restart {
            self.begin(position, false, None).await?;
        }
        Ok(())
    }

    pub(super) fn photo_music_active(&self) -> bool {
        self.soundtrack.active && (self.phase.wants_media() || self.wake.is_some())
    }

    pub(super) async fn stop_photo_music(&mut self) -> Result<()> {
        if self.photo_music_active() {
            // Queue transport owns only the music. Leave the display player
            // and its current/future family videos attached to the show.
            self.stop().await?;
            if let Some(bookmark) = &mut self.soundtrack.bookmark {
                // Leaving the show can restore the old selection, but not its audio.
                bookmark.playing = false;
            }
        }
        Ok(())
    }

    pub(super) async fn end_photo_music(&mut self) -> Result<()> {
        if !self.soundtrack.active {
            return Ok(());
        }
        let temporary = self
            .current()
            .is_some_and(|item| item["presentation_music"] == true);
        let suspended = self.tv_suspended() || self.wake.is_some();
        self.soundtrack.active = false;
        let restart = self.phase.wants_media()
            && (self.soundtrack.audio.is_some()
                || self.current().is_some_and(|item| {
                    self.playback_settings(item, self.tier)["mode"] != "audio"
                }));
        if temporary || restart {
            self.unload().await?;
        }
        let released = if let Some(audio) = self.soundtrack.audio.take() {
            wait_for_audio_release(&audio).await
        } else {
            Ok(())
        };
        self.preview_job = None;
        self.prefetch = None;
        self.prefetch_attempted = false;
        if let Some(bookmark) = self.soundtrack.bookmark.take() {
            self.lib.queue.retain(|i| i["presentation_music"] != true);
            self.structural();
            if temporary {
                // The bookmark was displaced before standby, so it isn't
                // eligible to play now or be resumed when this TV wakes.
                let reopen = bookmark.reopen_paused(self.device["display"] == true, suspended);
                self.reset_session();
                self.order = bookmark.order;
                self.lib.current = bookmark.key;
                self.lib.active_playback_mut().current = self.lib.current.clone();
                if self.lib.index().is_none() {
                    return self.select_none().await;
                }
                if let Some(paused) = reopen.filter(|_| released.is_ok()) {
                    self.paused = paused;
                    return self.begin(bookmark.position, false, None).await;
                }
                self.paused = true;
                self.passive(Phase::Selected, Status::Paused, bookmark.position);
                return released;
            }
        }
        if restart {
            if released.is_err() {
                self.paused = true;
                self.passive(Phase::Selected, Status::Paused, self.position());
            } else if suspended {
                self.park_output().await?;
            } else {
                self.begin(self.position(), false, None).await?;
            }
        }
        released
    }

    pub(super) async fn play_photo_video(
        &mut self,
        silent: bool,
        paused: bool,
        start: f64,
    ) -> Result<()> {
        ensure!(
            self.soundtrack.clip.is_none(),
            "A slideshow video is already active"
        );
        let asset = self.slides.clip_asset();
        let photos = self.options.photos.clone();
        let album = text(asset, "album").to_owned();
        let id = text(asset, "id").to_owned();
        let item = immich_item(asset, &photos.scope());
        let epoch = photos.epoch();
        if !silent && self.phase.wants_media() {
            // A paused ALSA stream can still own the selected sink. Queue
            // a stop now; audio release is confirmed before loading the clip.
            let position = self.position();
            self.unload().await?;
            self.passive(Phase::Resolving, Status::Paused, position);
        }
        self.soundtrack.serial = self.soundtrack.serial.wrapping_add(1);
        let generation = VIDEO_GENERATION | self.soundtrack.serial;
        let updates = self.updates.clone();
        let audio = self.soundtrack.audio.as_ref().filter(|_| !silent).cloned();
        let task = tokio::spawn(async move {
            let release = async {
                if let Some(audio) = audio {
                    wait_for_audio_release(&audio).await?;
                }
                Ok(())
            };
            let result = tokio::try_join!(photos.video(&album, &id), release).map(|(url, ())| url);
            let _ = updates.send(Update::SlideVideo(generation, result)).await;
        });
        self.soundtrack.clip = Some(Clip {
            generation,
            epoch,
            item,
            silent,
            audio_sink: None,
            paused,
            position: start,
            pending: Some(Job(task)),
            ready: false,
        });
        self.soundtrack.held_for_clip = false;
        Ok(())
    }

    pub(super) async fn load_photo_video(
        &mut self,
        generation: u64,
        result: Result<String>,
    ) -> Result<()> {
        let Some(clip) = self
            .soundtrack
            .clip
            .as_mut()
            .filter(|clip| clip.generation == generation)
        else {
            return Ok(());
        };
        let Ok(url) = result else {
            self.slide_video_failed();
            return Ok(());
        };
        if clip.epoch != self.options.photos.epoch() || self.device["display"] != true {
            self.slide_video_failed();
            return Ok(());
        }
        let command = json!({"op":"load","generation":generation,"item":clip.item,"video":url,
            "settings":self.lib.settings,"paused":clip.paused,"silent":clip.silent,
            "start":clip.position});
        deliver(&self.controls, command.into()).await?;
        clip.pending = None;
        Ok(())
    }

    pub(super) async fn pause_photo_video(&mut self, paused: bool) -> Result<()> {
        if let Some(clip) = self
            .soundtrack
            .clip
            .as_mut()
            .filter(|clip| clip.paused != paused)
        {
            clip.paused = paused;
            if clip.pending.is_none() {
                deliver(&self.controls, json!({"op":"pause","paused":paused}).into()).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn suspend_photo_video(&mut self) -> Result<()> {
        // A disappearing display causes the display player to restart headless.
        // It must never reopen a family video as a music source.
        if self.soundtrack.clip.is_some() {
            self.remember_slide_clip_position();
            self.slide_video_failed();
            self.end_photo_video(true).await?;
        }
        Ok(())
    }

    async fn detach_photo_video(&mut self) -> Result<()> {
        if let Some(clip) = self.soundtrack.clip.take()
            && clip.pending.is_none()
        {
            deliver(&self.controls, json!({"op":"stop"}).into()).await?;
        }
        Ok(())
    }

    pub(super) async fn chain_photo_video(&mut self) -> Result<()> {
        // Keep the music parked while the next audible clip's poster and
        // source load. Only the display player will need the PCM again.
        self.soundtrack.held_for_clip = self.soundtrack.using_display_audio();
        self.detach_photo_video().await
    }

    pub(super) async fn end_photo_video(&mut self, resume_music: bool) -> Result<()> {
        let used_audio = self.soundtrack.using_display_audio();
        self.detach_photo_video().await?;
        self.soundtrack.held_for_clip = false;
        if used_audio && self.wake.is_none() && !self.tv_suspended() {
            wait_for_audio_release(&self.controls).await?;
            if resume_music && self.phase.wants_media() {
                self.begin(self.position(), false, None).await?;
            }
        }
        Ok(())
    }

    pub(super) fn photo_video_event(&mut self, event: &Value) {
        let Some(clip) = self
            .soundtrack
            .clip
            .as_mut()
            .filter(|clip| event["generation"].as_u64() == Some(clip.generation))
        else {
            return;
        };
        if event["event"] == "state" {
            clip.observe(&event["player"]);
        }
        match text(event, "event") {
            "state"
                if !clip.ready
                    && number(&event["player"], "width") > 0.
                    && matches!(text(&event["player"], "status"), "playing" | "paused") =>
            {
                clip.ready = true;
                self.slide_video_ready();
            }
            "end" if clip.ready => self.slide_video_finished(),
            "end" | "error" => self.slide_video_failed(),
            _ => (),
        }
    }
}

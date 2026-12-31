//! Public controller snapshots and the subset delivered to the display player.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::{sync::watch, time::Instant};

use super::{Controller, Focus, Phase, Wake, playback::Status, playlists};
use crate::{library::text, player::Control, snapshot::Snapshot};

/// Cache probes can cover every clip. Project a map once, not once per clock
/// tick, and keep the published identity when a probe returns the same data.
pub(super) struct PublishedMap<T> {
    entries: HashMap<String, T>,
    projection: OnceLock<Arc<Value>>,
}

impl<T> From<HashMap<String, T>> for PublishedMap<T> {
    fn from(entries: HashMap<String, T>) -> Self {
        Self {
            entries,
            projection: OnceLock::new(),
        }
    }
}

impl<T: PartialEq + serde::Serialize> PublishedMap<T> {
    pub(super) fn replace(&mut self, entries: HashMap<String, T>) {
        if self.entries != entries {
            *self = Self::from(entries);
        }
    }

    pub(super) fn retain_ids(&mut self, ids: &HashSet<String>) {
        let before = self.entries.len();
        self.entries.retain(|id, _| ids.contains(id));
        if self.entries.len() != before {
            self.projection.take();
        }
    }

    fn snapshot(&self) -> Arc<Value> {
        self.projection
            .get_or_init(|| Arc::new(json!(self.entries)))
            .clone()
    }
}

impl Controller {
    fn message(&self) -> &str {
        if [self.wake, self.slides.wake].contains(&Some(Wake::Input)) {
            "Waiting for the TV to select LineUp’s HDMI input"
        } else if self.wake.is_some() || self.slides.wake.is_some() {
            "Paused until the TV is back on"
        } else if self.phase == Phase::WaitingTools && !text(&self.tools, "error").is_empty() {
            text(&self.tools, "error")
        } else if self.refreshed && self.phase == Phase::Resolving {
            "Refreshing the media source and resuming playback"
        } else if let Some((notice, _)) = &self.import_notice
            && self.phase != Phase::Failed
        {
            notice
        } else {
            &self.message
        }
    }

    fn overlay_visible(&self, interacting: bool) -> bool {
        interacting || matches!(self.player.status(), Some(Status::Idle | Status::Error))
    }

    fn tv_view(&self, message: &str) -> Value {
        let interacting = Instant::now() < self.overlay_until;
        let default_focus = Focus::default();
        let tv_focus = if interacting {
            &self.focus
        } else {
            &default_focus
        };
        let (focus, scene_focus, control) = tv_focus.view();
        let (audio_track, subtitle_track) = self.track_controls();
        let mut tv = json!({
            "visible": self.overlay_visible(interacting),
            "interacting": interacting,
            "focus": focus,
            "scene_focus": scene_focus,
            "control": control,
            "notice": if self.phase == Phase::Loaded { "" } else { message },
            "power": self.tv_power(),
            "power_error": self.tv_power.error(),
            "channel_until_ms": self.channel.as_ref().map(|preview| preview.until_ms),
            "mode_target": self.mode_target(),
            "audio_track": audio_track,
            "subtitle_track": subtitle_track,
            "track_notice": self.track_notice(),
            "dimmed": self.tv_dimmed()
        });
        playlists::tv_playlist_view(&self.lib, tv_focus, &mut tv);
        self.quality_view(tv_focus, &mut tv);
        tv
    }

    fn device_view(&self) -> Value {
        let mut device = self.device.clone();
        if self.options.tv_power_tx.is_none() {
            device["cec"] = json!("Disabled by --no-cec");
        }
        device
    }

    fn snapshot(&self, previous: &Snapshot) -> Snapshot {
        let message = self.message();
        let mut snapshot = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "base_url": self.options.base_url,
            "hostname": self.options.hostname,
            "local_hostname": self.options.local_hostname,
            "address": self.options.controller_listen,
            "revision": self.lib.revision,
            "current": self.lib.current,
            "active_playlist": self.lib.active_playlist,
            "playback": self.lib.playback,
            "playback_active": self.phase.wants_media(),
            "segments": self.skips.segments(),
            "undo_skip": self.skips.can_undo(),
            "cpu": self.cpu,
            "benchmark_running": self.benchmark.is_some(),
            "benchmark_error": self.benchmark_error,
            "remote": self.remote,
            "message": message
        });
        // Insert existing JSON values directly. Putting them inside json! would
        // walk and serialize every nested object again on each clock update.
        snapshot["history"] = self.history.snapshot();
        snapshot["settings"] = self.lib.settings.clone();
        snapshot["device"] = self.device_view();
        snapshot["player"] = self.player.snapshot();
        snapshot["cache"] = self.stats.clone();
        snapshot["tools"] = self.tools.clone();
        snapshot["immich"] = self.options.photos.status();
        snapshot["presentation"] = self.slides.view();
        if self.slides.active() {
            snapshot["presentation"]["music_active"] = json!(self.photo_music_active());
        }
        if let Some(sink) = self.soundtrack.display_sink() {
            snapshot["presentation"]["audio_sink"] = json!(sink);
        }
        snapshot["tracks"] = if self.phase.wants_media() {
            self.tracks.snapshot()
        } else {
            Value::Null
        };
        snapshot["imports"] = self.imports.iter().map(|job| job.snapshot()).collect();
        snapshot["tv"] = self.tv_view(message);
        Snapshot::new(snapshot, &self.lib, previous)
            .with_benchmark_history(self.benchmark_history.clone())
            .with_cache(
                self.cache_coverage.snapshot(),
                self.cache_downloads.snapshot(),
            )
    }

    pub(super) async fn publish(
        &mut self,
        state: &watch::Sender<Arc<Snapshot>>,
        changed: bool,
    ) -> Result<()> {
        if !self.sync_channel_preview() && !changed {
            // Inactivity can change the TV even in the absence of a player clock.
            let old = state.borrow();
            let interacting = Instant::now() < self.overlay_until;
            if old["tv"]["visible"] == self.overlay_visible(interacting)
                && old["tv"]["interacting"] == interacting
                && old["tv"]["dimmed"] == self.tv_dimmed()
            {
                return Ok(());
            }
        }
        if self.cache_scope.is_none()
            && !(self.cache_coverage.entries.is_empty() && self.cache_downloads.entries.is_empty())
        {
            self.cache_scope();
        }
        // Reuse unchanged lists without holding the watch lock during projection.
        let previous = state.borrow().clone();
        let snapshot = self.snapshot(&previous);
        if *previous != snapshot {
            let snapshot = Arc::new(snapshot);
            drop(state.send_replace(snapshot.clone()));
            drop(previous);
            self.send_view(Some(&snapshot)).await?;
        }
        Ok(())
    }

    /// Some output handoffs must reach the player before the next publication.
    /// They don't need saved playlists, history, downloads or other web state.
    pub(super) async fn send_view(&mut self, snapshot: Option<&Snapshot>) -> Result<()> {
        let mut view = json!({
            "base_url": self.options.base_url,
            "controller_listen": self.options.controller_listen,
            "client_count": self.client_count,
            "loading": self.phase == Phase::Resolving
        });
        view["device"] = self.device_view();
        view["settings"] = self.lib.settings.clone();
        view["tv"] = snapshot.map_or_else(|| self.tv_view(self.message()), |s| s["tv"].clone());
        view["presentation"] =
            snapshot.map_or_else(|| self.slides.view(), |s| s["presentation"].clone());
        let queue = if self.benchmark.is_some() {
            // The benchmark owns the display until the player gets it back.
            view["device"]["display"] = json!(false);
            view["benchmark_handoff"] = json!(self.benchmark_token);
            None
        } else if self.device["display"] == true {
            view["current"] = json!(self.lib.current);
            // Use the same prediction as playback, including unavailable clips,
            // repeat limits and the pinned first clip of a reshuffle.
            if self.lib.current.is_some()
                && self.player.height_pixels().unwrap_or_default() == 0
                && let Some(next) = self.order.next_item(&self.lib, true)
            {
                view["next_title"] = json!(text(next, "title"));
            }
            view["player"] =
                snapshot.map_or_else(|| self.player.snapshot(), |s| s["player"].clone());
            view["segments"] = json!(self.skips.segments());
            view["skip_ranges"] = json!(self.skips.ranges());
            Some(snapshot.map_or_else(|| self.lib.queue.public(), |s| s.queue().clone()))
        } else {
            None
        };
        self.send(Control::View { state: view, queue }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::Coverage;

    #[test]
    fn pruning_a_cache_report_does_not_change_an_older_clients_snapshot() {
        let entries = HashMap::from([
            ("retained".to_owned(), Coverage::Full),
            ("removed".to_owned(), Coverage::Partial),
        ]);
        let mut report = PublishedMap::from(entries.clone());
        let published = report.snapshot();
        report.replace(entries);
        assert!(Arc::ptr_eq(&published, &report.snapshot()));

        report.retain_ids(&HashSet::from(["retained".to_owned()]));
        assert_eq!(*report.snapshot(), json!({"retained":"full"}));
        assert_eq!(published["removed"], "partial");
        report.replace(HashMap::new());
        assert_eq!(*report.snapshot(), json!({}));
    }
}

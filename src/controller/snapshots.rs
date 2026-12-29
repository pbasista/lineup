use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use bytes::Bytes;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{
    Controller, Job, Phase, PlayerMedia, Update,
    playback::{Status, StillStatus},
};
use crate::{
    library::{PublicItem, text},
    live, player,
};

// Measure cadence from capture start. A slow keyframe should neither add a
// whole interval to every frame nor trigger a burst of catch-up requests.
#[derive(Default)]
pub(super) struct Snapshots {
    job: Option<Job>,
    audio_job: Option<Job>,
    source: live::still::Source,
    started: Option<Instant>,
    interval: Duration,
    failures: u32,
    pressured: bool,
}

impl Snapshots {
    fn due(&self, now: Instant) -> bool {
        self.job.is_none()
            && self
                .started
                .is_none_or(|at| now.duration_since(at) >= self.interval)
    }

    fn period(&self, seconds: u64) -> Duration {
        let penalty = self.failures.max(u32::from(self.pressured)).min(6);
        Duration::from_secs((seconds << penalty).min(300))
    }
}

// Linux PSI reports the percentage of time tasks waited for each resource,
// unlike a load average which also counts productive work on other cores.
fn pressured() -> bool {
    let waiting = |resource, threshold: f32| {
        std::fs::read_to_string(resource).ok().is_some_and(|text| {
            text.strip_prefix("some avg10=")
                .and_then(|line| line.split_ascii_whitespace().next())
                .and_then(|v| v.parse::<f32>().ok())
                .is_some_and(|v| v >= threshold)
        })
    };
    waiting("/proc/pressure/cpu", 50.) || waiting("/proc/pressure/memory", 1.)
}

impl Controller {
    pub(super) async fn start_snapshots(&mut self, warning: String) -> Result<()> {
        // Stop the decoder and drop the original relay before requesting the
        // first still. A snapshot session is active transport, not an error.
        self.unload().await?;
        self.prefetch = None;
        self.message.clear();
        self.passive(
            Phase::Snapshots,
            if self.paused {
                Status::Paused
            } else {
                Status::Playing
            },
            0.,
        );
        self.player.start_still(warning);
        self.schedule_snapshots();
        if !self.paused {
            self.capture_still();
            self.open_snapshot_audio();
        }
        self.checkpoint()
    }

    pub(super) fn schedule_snapshots(&mut self) {
        if let Some(item) = self.current() {
            self.snapshots.interval = self.snapshots.period(live::still_seconds(item));
            self.player.still_mut().interval = Some(self.snapshots.interval.as_secs());
        }
    }

    pub(super) async fn pause_snapshots(&mut self, paused: bool) -> Result<()> {
        if paused == self.paused {
            return Ok(());
        }
        if paused {
            // Stop rather than pause mpv so resume opens at live edge. Reject
            // queued replies from both jobs, but keep the displayed frame.
            self.retire_player(false).await?;
            self.generation = self.generation.wrapping_add(1);
            self.snapshots.job = None;
            self.snapshots.audio_job = None;
            self.player.still_mut().refreshing = false;
            self.player.update_still_audio(None);
        } else {
            self.capture_still();
            self.open_snapshot_audio();
        }
        self.paused = paused;
        self.player.set_status(if paused {
            Status::Paused
        } else {
            Status::Playing
        });
        Ok(())
    }

    fn open_snapshot_audio(&mut self) {
        if self.device["display"] != true
            || self.wake.is_some()
            || self.slides.active()
            || !self.can_play_audio()
        {
            return;
        }
        let Some(item) = self.current().cloned() else {
            return;
        };
        let generation = self.generation;
        let updates = self.updates.clone();
        // One attempt per entry/resume. A missing track, a failed open, or a
        // disconnect must not interfere with the independent still cadence.
        self.snapshots.audio_job = Some(Job(tokio::spawn(async move {
            let source = live::open(&item).await.ok();
            let _ = updates
                .send(Update::SnapshotAudio(generation, source))
                .await;
        })));
    }

    pub(super) async fn snapshot_audio_opened(
        &mut self,
        source: Option<(String, Option<live::Relay>)>,
    ) {
        self.snapshots.audio_job = None;
        let (Some((endpoint, relay)), Some(item)) = (source, self.current()) else {
            return;
        };
        let command = json!({
            "op":"load", "generation":self.generation, "audio":endpoint, "snapshot_audio":true,
            "settings":self.lib.settings, "item":PublicItem(item)
        });
        if self.send(command).await.is_ok() {
            self.player_media = PlayerMedia::Active {
                video: false,
                v4l2_candidate: false,
                replacing: false,
                pin: None,
                _relay: relay,
            };
        }
    }

    pub(super) fn snapshot_audio_event(&mut self, event: &mut Value) {
        if !matches!(self.player_media, PlayerMedia::Active { .. }) {
            return;
        }
        match text(event, "event") {
            "state" => self
                .player
                .update_still_audio(event["player"].as_object_mut()),
            "error" | "end" => {
                // mpv has retired this entry. Drop its HTTP relay without
                // advancing the queue or replacing the snapshot status.
                self.player_media = PlayerMedia::Idle;
                self.player.update_still_audio(None);
            }
            _ => (),
        }
    }

    pub(super) fn refresh_snapshot(&mut self) -> Result<()> {
        ensure!(
            self.phase == Phase::Snapshots && self.wake.is_none() && self.device["display"] == true,
            "No camera snapshot is active"
        );
        self.capture_still();
        Ok(())
    }

    pub(super) fn tick_snapshots(&mut self, now: Instant) -> bool {
        self.phase == Phase::Snapshots
            && !self.paused
            && self.snapshots.due(now)
            && self.capture_still()
    }

    fn capture_still(&mut self) -> bool {
        if self.snapshots.job.is_some()
            || self.device["display"] != true
            || self.slides.active()
            || self.wake.is_some()
        {
            return false;
        }
        let Some(item) = self.current().cloned() else {
            return false;
        };
        let generation = self.generation;
        let updates = self.updates.clone();
        self.player.still_mut().refreshing = true;
        self.snapshots.started = Some(Instant::now());
        let mut source = std::mem::take(&mut self.snapshots.source);
        self.snapshots.job = Some(Job(tokio::spawn(async move {
            let frame = source.capture(item).await;
            let _ = updates
                .send(Update::LiveStill(generation, source, frame, pressured()))
                .await;
        })));
        true
    }

    pub(super) async fn snapshot_captured(
        &mut self,
        source: live::still::Source,
        frame: Option<Bytes>,
        pressured: bool,
    ) -> Result<()> {
        self.snapshots.job = None;
        self.snapshots.source = source;
        self.player.still_mut().refreshing = false;
        self.snapshots.pressured = pressured;
        if let Some(bytes) = frame {
            let captured = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let captured = captured.max(self.player.still_mut().at.unwrap_or_default() + 1);
            self.send(player::Control::Still(player::photos::Frame {
                images: vec![bytes],
                layout: "camera".into(),
                transition: String::new(),
                caption: String::new(),
                interval: None,
            }))
            .await?;
            let still = self.player.still_mut();
            still.status = StillStatus::Ready;
            still.at = Some(captured);
            still.source = Some(self.snapshots.source.label());
            self.snapshots.failures = 0;
        } else {
            let still = self.player.still_mut();
            if still.status != StillStatus::Ready {
                still.status = StillStatus::Unavailable;
            }
            self.snapshots.failures = self.snapshots.failures.saturating_add(1);
        }
        self.player.still_mut().failed = self.snapshots.failures > 0;
        self.schedule_snapshots();
        // Give the machine at least two seconds off even at a short setting.
        if let Some(started) = self.snapshots.started {
            self.snapshots.started = Some(
                started.max(Instant::now() + Duration::from_secs(2) - self.snapshots.interval),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::playback::PlaybackReport;

    #[test]
    fn snapshot_audio_diagnostics_leave_the_still_and_transport_intact() {
        let mut player = PlaybackReport::passive(Status::Playing, 0., 0., Some(38.into()));
        player.start_still("Camera warning".into());
        let still = player.still_mut();
        still.status = StillStatus::Ready;
        still.at = Some(123);
        still.source = Some("ONVIF");
        still.refreshing = true;
        let before = player.snapshot();

        player.update_still_audio(
            json!({
                "status":"playing", "audio":"alsa", "audio_codec":"aac", "position":77,
                "volume":100, "still_at":0, "still_failed":true
            })
            .as_object_mut(),
        );
        let playing = player.snapshot();
        assert_eq!(playing["audio"], "alsa");
        assert_eq!(playing["audio_codec"], "aac");

        player.update_still_audio(
            json!({"status":"playing", "audio":null, "audio_codec":"aac"}).as_object_mut(),
        );
        let stopped = player.snapshot();
        for field in [
            "audio",
            "audio_codec",
            "audio_channels",
            "audio_device",
            "audio_sink",
            "output_channels",
            "output_rate",
        ] {
            assert_eq!(stopped.get(field), Some(&Value::Null), "{field}");
        }
        for (field, value) in before.as_object().unwrap() {
            if field != "audio" {
                assert_eq!(playing[field], *value, "{field}");
                assert_eq!(stopped[field], *value, "{field}");
            }
        }
        assert_eq!(stopped["live_still"], "ready");
        assert_eq!(stopped["still_at"], 123);
        assert!(stopped.get("still_interval").is_none());
    }

    #[test]
    fn retries_slow_down_and_normal_refresh_recovers() {
        let start = Instant::now();
        let mut schedule = Snapshots {
            started: Some(start),
            ..Snapshots::default()
        };
        schedule.pressured = true;
        schedule.interval = schedule.period(15);
        assert!(!schedule.due(start + Duration::from_secs(15)));
        assert!(schedule.due(start + Duration::from_secs(30)));
        schedule.failures = 2;
        assert_eq!(schedule.period(15), Duration::from_secs(60));
        schedule.failures = 100;
        assert_eq!(schedule.period(15), Duration::from_secs(300));
        schedule.failures = 0;
        schedule.pressured = false;
        schedule.interval = schedule.period(15);
        assert!(schedule.due(start + Duration::from_secs(15)));
    }
}

use std::{sync::atomic::Ordering, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{sync::mpsc, time::Instant};

use super::{Controller, Phase, media, playback::Status};
use crate::server::TvPowerAction::{self, Standby, Wake as WakeTv};

// The CEC worker has its own, shorter deadlines. This backstop also covers
// a missing result from the worker or a queued command it never handled.
const STANDBY_TIMEOUT: Duration = Duration::from_secs(15);
const WAKE_TIMEOUT: Duration = Duration::from_secs(40);
const CEC_BUSY: &str = "HDMI-CEC is busy. Try again.";
const CEC_UNAVAILABLE: &str = "HDMI-CEC TV power control is unavailable. Use the TV remote.";

enum Failure {
    Unconfirmed(TvPowerAction),
    Busy,
    Disconnected,
}

struct Request {
    action: TvPowerAction,
    until: Instant,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TvOutput {
    #[default]
    On,
    Standby,
    WaitingInput,
}

#[derive(Default)]
enum IdleStandby {
    #[default]
    Blocked,
    Waiting(Instant),
    Attempted,
}

#[derive(Default)]
pub(super) struct TvPower {
    idle: IdleStandby,
    available: bool,
    output: TvOutput,
    request: Option<Request>,
    play_wake_pending: bool,
    failure: Option<Failure>,
    resume_without_display: bool,
}

impl TvPower {
    pub(super) fn reset_idle(&mut self) {
        self.idle = IdleStandby::Blocked;
    }

    fn observe_idle(&mut self, now: Instant, idle: bool) {
        let target = self.target();
        if !idle || !self.available || self.output != TvOutput::On || target == Some(WakeTv) {
            self.reset_idle();
        } else if target.is_none() && matches!(self.idle, IdleStandby::Blocked) {
            self.idle = IdleStandby::Waiting(now);
        }
    }

    fn standby_due(&mut self, now: Instant, seconds: u64) -> bool {
        if seconds == 0
            || self.target().is_some()
            || !matches!(self.idle, IdleStandby::Waiting(since) if now >= since + Duration::from_secs(seconds))
        {
            return false;
        }
        // Latch before attempting CEC. A busy bus or an unconfirmed request
        // must not send another command until a new idle window starts.
        self.idle = IdleStandby::Attempted;
        true
    }

    fn status(&self) -> &'static str {
        if !self.available {
            return "unavailable";
        }
        match self.target() {
            Some(Standby) => "sleeping",
            Some(WakeTv) => "waking",
            None if self.output == TvOutput::Standby => "standby",
            None => "on",
        }
    }

    fn suspended(&self) -> bool {
        self.output != TvOutput::On || self.target() == Some(Standby)
    }

    fn target(&self) -> Option<TvPowerAction> {
        self.request.as_ref().map(|request| request.action)
    }

    fn started(&mut self, action: TvPowerAction, now: Instant) {
        let timeout = match action {
            Standby => STANDBY_TIMEOUT,
            WakeTv => WAKE_TIMEOUT,
        };
        self.play_wake_pending = false;
        self.request = Some(Request {
            action,
            until: now + timeout,
        });
        self.failure = None;
    }

    fn wake_for_play(&mut self, tx: Option<&mpsc::Sender<bool>>, now: Instant) -> bool {
        self.play_wake_pending = false;
        if !self.available {
            return false;
        }
        match self.target() {
            Some(WakeTv) => return false,
            Some(Standby) => {
                // Finish observing the older standby request before reversing it.
                self.play_wake_pending = true;
                return false;
            }
            None => {}
        }
        if tx.is_some_and(|tx| tx.try_send(true).is_ok()) {
            self.started(WakeTv, now);
            true
        } else {
            false
        }
    }

    fn expired(&self, now: Instant) -> bool {
        self.request
            .as_ref()
            .is_some_and(|request| now >= request.until)
    }

    fn fail(&mut self) -> Option<TvPowerAction> {
        let action = self.request.take()?.action;
        self.failure = Some(Failure::Unconfirmed(action));
        Some(action)
    }

    fn report(&mut self, output: TvOutput) -> bool {
        let action = if output == TvOutput::Standby {
            Standby
        } else {
            WakeTv
        };
        // Reject a report that contradicts a newer local request.
        if let Some(target) = self.target()
            && target != action
        {
            return false;
        }
        self.output = output;
        // The TV is physically on, but waking hasn't succeeded until the
        // LineUp input is selected. Keep the request and its deadline.
        if output == TvOutput::WaitingInput {
            return true;
        }
        self.request = None;
        if matches!(self.failure, Some(Failure::Unconfirmed(target)) if target == action) {
            self.failure = None;
        }
        true
    }

    pub(super) fn error(&self) -> Option<&'static str> {
        Some(match self.failure.as_ref()? {
            Failure::Unconfirmed(Standby) => {
                "The TV did not confirm standby. Try again or use the TV remote."
            }
            Failure::Unconfirmed(WakeTv) if self.output == TvOutput::WaitingInput => {
                "The TV is on. Use the TV remote to select LineUp’s HDMI input."
            }
            Failure::Unconfirmed(WakeTv) => {
                "The TV did not wake on LineUp’s input. Try again, or turn on the TV and select LineUp’s HDMI input."
            }
            Failure::Busy => CEC_BUSY,
            Failure::Disconnected => CEC_UNAVAILABLE,
        })
    }
}

// A power report and DRM hotplug can arrive in either order. Once the TV
// explicitly reports standby, a returning HDMI link alone isn't proof of wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wake {
    Power,
    Input,
    Display,
}

impl Wake {
    fn after(self, signal: Self, display: bool) -> Option<Self> {
        if signal == Self::Input {
            Some(Self::Input)
        } else if signal == Self::Display && self != Self::Display {
            Some(self)
        } else if !display {
            Some(Self::Display)
        } else {
            None
        }
    }
}

pub(super) fn hdmi_connector(device: &Value) -> Option<&str> {
    device["connector"]
        .as_str()
        .filter(|name| device["output"] == "drm" && name.contains("-HDMI-"))
}

pub(super) fn hdmi_lost(before: &Value, after: &Value) -> bool {
    hdmi_connector(before).is_some() && after["display"] == false
}

impl Controller {
    pub(super) fn tv_power(&self) -> &'static str {
        self.tv_power.status()
    }

    pub(super) fn tv_suspended(&self) -> bool {
        self.tv_power.suspended()
    }

    pub(super) fn observe_idle_standby(&mut self, now: Instant) -> u64 {
        let seconds = self.lib.settings["sleep_seconds"]
            .as_u64()
            .unwrap_or_default();
        let idle = seconds > 0
            && (self.paused || !self.phase.wants_media())
            && self.source_loading.is_none()
            && !self.player_media.transitioning()
            && !matches!(
                self.player.status(),
                Some(Status::Playing | Status::Buffering | Status::Loading)
            )
            && self.wake.is_none()
            && self.slides.wake.is_none()
            && !self.slides.blocks_idle_standby()
            && self.benchmark.is_none()
            && self.channel.is_none()
            && !self
                .imports
                .iter()
                .any(|job| job.will_autoplay(&self.lib.active_playlist));
        self.tv_power.observe_idle(now, idle);
        seconds
    }

    pub(super) async fn tick_idle_standby(&mut self, now: Instant) -> Result<bool> {
        let seconds = self.observe_idle_standby(now);
        if !self.tv_power.standby_due(now, seconds) {
            return Ok(false);
        }
        self.tv_power_command("standby").await?;
        self.options
            .activity
            .tv("TV standby requested after inactivity");
        Ok(true)
    }

    pub(super) async fn play_intentionally(&mut self, command: &Value) -> Result<()> {
        self.play(command).await?;
        if self.current().is_some_and(|item| !media::unavailable(item)) {
            self.wake_tv_for_play();
        }
        Ok(())
    }

    pub(super) fn wake_tv_for_play(&mut self) {
        if self.lib.settings["wake_on_play"] == true {
            // Keep CEC off the transport's critical path, including when a
            // TV never answers or an adapter disconnects.
            self.tv_power
                .wake_for_play(self.options.tv_power_tx.as_ref(), Instant::now());
        }
    }

    pub(super) async fn tv_power_command(&mut self, action: &str) -> Result<()> {
        let action = match action {
            "standby" => Standby,
            "wake" => WakeTv,
            _ => bail!("Choose standby or wake"),
        };
        if let Some(target) = self.tv_power.target() {
            ensure!(
                target == action,
                "Wait for the current TV power request to finish"
            );
            return Ok(());
        }
        let tx = self
            .options
            .tv_power_tx
            .as_ref()
            .filter(|_| self.tv_power.available)
            .context(CEC_UNAVAILABLE)?;
        if action == Standby && self.tv_power.output == TvOutput::Standby {
            self.tv_power.failure = None;
            return self.suspend_for_tv(Wake::Power, true).await;
        }
        let permit = match tx.clone().try_reserve_owned() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.tv_power.failure = Some(Failure::Busy);
                bail!("{CEC_BUSY}");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.tv_power.failure = Some(Failure::Disconnected);
                self.tv_power_event("tv_unavailable").await?;
                bail!("{CEC_UNAVAILABLE}");
            }
        };
        self.tv_power.started(action, Instant::now());
        if action == Standby {
            let playback = self.suspend_for_tv(Wake::Power, true).await;
            let benchmark = self.cancel_benchmark().await;
            if let Err(error) = playback.and(benchmark) {
                drop(permit);
                self.fail_tv_power().await?;
                return Err(error);
            }
        }
        permit.send(action == WakeTv);
        Ok(())
    }

    pub(super) async fn tv_power_event(&mut self, key: &str) -> Result<()> {
        match key {
            "tv_ready" => {
                self.tv_power.available = self.options.tv_power_tx.is_some();
                if matches!(self.tv_power.failure, Some(Failure::Disconnected)) {
                    self.tv_power.failure = None;
                }
            }
            "tv_unavailable" => {
                self.tv_power.available = false;
                self.tv_power.play_wake_pending = false;
                self.tv_power.output = TvOutput::On;
                let failure = self.fail_tv_power().await;
                let paused = self.abandon_tv_resume().await;
                failure.and(paused)?;
            }
            "tv_power_failed" => self.fail_tv_power().await?,
            "tv_standby" => {
                let sleeping = self.tv_power.target() == Some(Standby);
                if self.tv_power.report(TvOutput::Standby) && !sleeping {
                    // The explicit request already suspended local playback.
                    self.tv_sleep(Wake::Power).await?;
                }
            }
            "tv_wait_input" if self.tv_power.report(TvOutput::WaitingInput) => {
                self.probe();
                self.tv_wake(Wake::Input).await?;
            }
            "tv_on" if self.tv_power.report(TvOutput::On) => {
                self.probe();
                self.tv_wake(Wake::Power).await?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn tick_tv_power(&mut self, now: Instant) -> Result<bool> {
        if self.tv_power.available
            && self
                .options
                .tv_power_tx
                .as_ref()
                .is_some_and(mpsc::Sender::is_closed)
        {
            self.tv_power_event("tv_unavailable").await?;
            return Ok(true);
        }
        let expired = self.tv_power.expired(now);
        if expired {
            self.fail_tv_power().await?;
        }
        if self.tv_power.play_wake_pending && self.tv_power.target().is_none() {
            // Do not fire a deferred wake after playback stops or is opted out.
            if self.lib.settings["wake_on_play"] != true
                || !((self.phase.wants_media() && !self.paused)
                    || self.wake.is_some()
                    || self.slides.blocks_idle_standby())
            {
                self.tv_power.play_wake_pending = false;
            } else if self
                .tv_power
                .wake_for_play(self.options.tv_power_tx.as_ref(), now)
            {
                return Ok(true);
            }
        }
        Ok(expired)
    }

    async fn fail_tv_power(&mut self) -> Result<()> {
        if let Some(action) = self.tv_power.fail() {
            self.options
                .activity
                .tv_power_failed(self.tv_power.error().unwrap());
            if action == Standby && self.tv_power.output != TvOutput::Standby {
                // Keep media paused, but don't leave a power hold that later
                // resumes on an unrelated input change or blocks manual play.
                self.abandon_tv_resume().await?;
            }
        }
        Ok(())
    }

    async fn abandon_tv_resume(&mut self) -> Result<()> {
        let slides = if matches!(self.slides.wake, Some(Wake::Power | Wake::Input)) {
            let result = self.slides_command(&json!({"action":"pause"})).await;
            self.set_slide_wake(None);
            result
        } else {
            Ok(())
        };
        let playback = if matches!(self.wake, Some(Wake::Power | Wake::Input)) {
            self.set_wake(None);
            self.park_output().await
        } else {
            Ok(())
        };
        slides.and(playback)
    }

    pub(super) fn set_wake(&mut self, pending: Option<Wake>) {
        self.wake = pending;
        if pending.is_none() {
            self.tv_power.resume_without_display = false;
        }
        self.sync_resume_request();
    }

    pub(super) fn set_slide_wake(&mut self, pending: Option<Wake>) {
        self.slides.wake = pending;
        self.sync_resume_request();
    }

    fn sync_resume_request(&self) {
        self.options.resume_requested.store(
            [self.wake, self.slides.wake]
                .into_iter()
                .any(|wake| matches!(wake, Some(Wake::Power | Wake::Input))),
            Ordering::Release,
        );
    }

    pub(super) async fn tv_sleep(&mut self, wake: Wake) -> Result<()> {
        self.suspend_for_tv(wake, false).await
    }

    async fn suspend_for_tv(&mut self, wake: Wake, explicit: bool) -> Result<()> {
        self.cancel_channel_preview();
        self.cancel_prefetch();
        if wake == Wake::Power {
            self.disarm_import_autoplay();
        }
        let slides = self.slides.active();
        let presentation = if slides
            && (self.slides.wake.is_none()
                || (wake == Wake::Power && self.slides.wake != Some(wake)))
        {
            self.set_slide_wake(Some(wake));
            self.update_slide_pause().await
        } else {
            Ok(())
        };
        let replacing = self.player_media.transitioning();
        let playback = if self.wake.is_some() {
            if wake == Wake::Power {
                self.set_wake(Some(wake));
            }
            Ok(())
        } else if !self.paused
            && self.phase.wants_media()
            && (explicit || slides || self.device["display"] == true)
        {
            self.set_wake(Some(wake));
            // An explicit request can suspend headless music. It still needs
            // CEC input confirmation on wake, but not a display it never used.
            self.tv_power.resume_without_display =
                explicit && !slides && self.device["display"] != true;
            self.options.activity.tv("Paused playback for TV standby");
            if replacing {
                Ok(())
            } else {
                self.set_paused(true).await
            }
        } else {
            Ok(())
        };
        let output = if replacing {
            // Standby must discard the preceding picture, including while
            // the next source is still being resolved or is priming its VO.
            self.park_output().await
        } else {
            Ok(())
        };
        presentation.and(playback).and(output)
    }

    pub(super) async fn tv_wake(&mut self, signal: Wake) -> Result<()> {
        self.tv_power.reset_idle();
        self.cancel_channel_preview();
        let display = self.device["display"] == true;
        let presentation = if let Some(pending) = self.slides.wake {
            self.set_slide_wake(pending.after(signal, display));
            if self.slides.wake.is_none() {
                self.update_slide_pause().await
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if let Some(pending) = self.wake {
            self.set_wake(pending.after(signal, display || self.tv_power.resume_without_display));
            if self.wake.is_none() {
                // With hotplug the old mpv output may be gone, so play()
                // reopens at the checkpoint instead of resuming that session.
                self.play(&Value::Null).await?;
                self.options
                    .activity
                    .tv("Resumed playback after the TV woke");
            }
        }
        if !self.tv_suspended() {
            self.request_prime();
        }
        presentation
    }

    pub(super) async fn park_output(&mut self) -> Result<()> {
        let position = self.position();
        self.unload().await?;
        self.paused = true;
        self.passive(Phase::Selected, Status::Paused, position);
        self.checkpoint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn power_and_hotplug_resume_only_once_both_are_ready() {
        let linked = Wake::Power.after(Wake::Display, true).unwrap();
        assert_eq!(linked.after(Wake::Power, true), None);
        let awake = Wake::Power.after(Wake::Power, false).unwrap();
        assert_eq!(awake.after(Wake::Display, true), None);
        assert_eq!(Wake::Power.after(Wake::Power, true), None);
        assert_eq!(Wake::Display.after(Wake::Display, true), None);
        let waiting = Wake::Power.after(Wake::Input, true).unwrap();
        assert_eq!(waiting.after(Wake::Display, true), Some(Wake::Input));
        assert_eq!(waiting.after(Wake::Power, true), None);
        assert_eq!(waiting.after(Wake::Power, false), Some(Wake::Display));
    }

    #[test]
    fn play_wake_is_nonblocking_and_coalesces_with_power_requests() {
        let now = Instant::now();
        let (tx, mut rx) = mpsc::channel(1);
        let mut power = TvPower::default();
        assert!(!power.wake_for_play(Some(&tx), now), "adapter not ready");
        assert!(rx.try_recv().is_err());

        power.available = true;
        tx.try_send(false).unwrap();
        assert!(!power.wake_for_play(Some(&tx), now), "worker queue full");
        assert_eq!(power.status(), "on");
        assert!(!rx.try_recv().unwrap(), "do not replace queued standby");

        power.started(Standby, now);
        assert!(!power.wake_for_play(Some(&tx), now));
        assert!(rx.try_recv().is_err());
        assert!(power.play_wake_pending);
        assert!(power.report(TvOutput::Standby));
        assert!(power.wake_for_play(Some(&tx), now));
        assert!(rx.try_recv().unwrap());
        assert!(!power.wake_for_play(Some(&tx), now), "already waking");
        assert!(rx.try_recv().is_err());

        assert!(power.report(TvOutput::On));
        drop(rx);
        assert!(!power.wake_for_play(Some(&tx), now), "worker disconnected");
        assert_eq!(power.status(), "on");
    }

    #[tokio::test]
    #[ignore = "requires a private display, mpv and LINEUP_NULL_AUDIO=1"]
    async fn tv_power_preserves_position_but_never_overrides_a_user_pause_or_stop() {
        use crate::{Options, controller};
        use std::{sync::Arc, time::Duration};
        use tokio::sync::{mpsc, oneshot, watch};

        let root = tempfile::tempdir().unwrap();
        let (tv_power_tx, mut tv_power_rx) = mpsc::channel(1);
        let options = Options {
            data: root.path().join("data"),
            cache: root.path().join("cache"),
            download_cache: Arc::default(),
            photos: Default::default(),
            runtime: root.path().join("runtime"),
            tools: root.path().join("tools"),
            base_url: "http://127.0.0.1:8080".into(),
            hostname: None,
            local_hostname: None,
            resolve_hostname: false,
            controller_listen: ([127, 0, 0, 1], 8080).into(),
            sample: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/h264-360p30.mp4").into()),
            activity: Default::default(),
            resume_requested: Arc::default(),
            tv_power_tx: Some(tv_power_tx),
        };
        let resume_requested = options.resume_requested.clone();
        let (commands, requests) = mpsc::channel(8);
        let (state, mut snapshots) = watch::channel(Arc::new(crate::snapshot::Snapshot::default()));
        let (_screen, captures) = mpsc::channel(1);
        let (keys, cec) = mpsc::channel(16);
        let task = controller::run(options, requests, state, captures, cec, watch::channel(0).1);
        let exercise = async move {
            let send = async |key: &str| keys.send(key.to_owned()).await.unwrap();
            let power = async |action: &str| {
                let (reply, result) = oneshot::channel();
                commands
                    .send((json!({"op":"tv_power","action":action}).into(), reply))
                    .await
                    .unwrap();
                result.await.unwrap()
            };
            send("tv_ready").await;
            snapshots
                .wait_for(|s| {
                    s["tv"]["power"] == "on"
                        && s["player"]["status"] == "playing"
                        && s["player"]["position"].as_f64().unwrap_or_default() > 0.3
                })
                .await
                .unwrap();
            let current = snapshots.borrow()["current"].clone();
            assert!(
                tv_power_rx.try_recv().is_err(),
                "startup playback is passive"
            );
            let command = async |value: Value| {
                let (reply, result) = oneshot::channel();
                commands.send((value.into(), reply)).await.unwrap();
                result.await.unwrap().unwrap()
            };
            command(json!({"op":"pause"})).await;
            command(json!({"op":"play"})).await;
            assert!(tv_power_rx.try_recv().unwrap());
            snapshots
                .wait_for(|s| s["tv"]["power"] == "waking" && s["player"]["status"] == "playing")
                .await
                .unwrap();
            send("tv_on").await;
            snapshots
                .wait_for(|s| s["tv"]["power"] == "on" && s["player"]["status"] == "playing")
                .await
                .unwrap();
            power("standby").await.unwrap();
            power("standby").await.unwrap();
            assert!(power("wake").await.is_err());
            assert_eq!(tv_power_rx.recv().await, Some(false));
            assert!(tv_power_rx.try_recv().is_err());
            let position = {
                let state = snapshots.borrow();
                assert_eq!(state["tv"]["power"], "sleeping");
                assert_eq!(state["player"]["status"], "paused");
                state["player"]["position"].as_f64().unwrap()
            };
            assert!(resume_requested.load(Ordering::Acquire));
            send("tv_standby").await;
            snapshots
                .wait_for(|s| s["tv"]["power"] == "standby")
                .await
                .unwrap();
            power("wake").await.unwrap();
            assert_eq!(tv_power_rx.recv().await, Some(true));
            send("tv_wait_input").await;
            send("tv_hotplug").await;
            send("tv_power_failed").await;
            {
                let failed = snapshots
                    .wait_for(|s| s["tv"]["power_error"].is_string())
                    .await
                    .unwrap();
                assert_eq!(failed["tv"]["power"], "on");
                assert!(
                    failed["tv"]["power_error"]
                        .as_str()
                        .unwrap()
                        .contains("HDMI input")
                );
                assert_eq!(failed["player"]["status"], "paused");
            }
            assert!(resume_requested.load(Ordering::Acquire));
            power("standby").await.unwrap();
            assert_eq!(tv_power_rx.recv().await, Some(false));
            assert!(snapshots.borrow()["tv"]["power_error"].is_null());
            send("tv_standby").await;
            snapshots
                .wait_for(|s| s["tv"]["power"] == "standby")
                .await
                .unwrap();
            power("wake").await.unwrap();
            assert_eq!(tv_power_rx.recv().await, Some(true));
            send("tv_wait_input").await;
            send("tv_hotplug").await;
            send("left").await;
            {
                let waiting = snapshots.wait_for(|s| s["remote"] == "left").await.unwrap();
                assert_eq!(waiting["player"]["status"], "paused");
                assert_eq!(waiting["tv"]["power"], "waking");
                assert!(waiting["message"].as_str().unwrap().contains("HDMI input"));
                assert_eq!(waiting["current"], current);
            }
            send("tv_on").await;
            let resumed = snapshots
                .wait_for(|s| s["player"]["status"] == "playing")
                .await
                .unwrap()["player"]["position"]
                .as_f64()
                .unwrap();
            assert!(resumed >= position && resumed - position < 1.);
            assert!(!resume_requested.load(Ordering::Acquire));
            assert!(
                tv_power_rx.try_recv().is_err(),
                "passive resume does not send another wake"
            );
            command(json!({"op":"settings","patch":{"wake_on_play":false}})).await;
            command(json!({"op":"pause"})).await;
            command(json!({"op":"play"})).await;
            assert!(
                tv_power_rx.try_recv().is_err(),
                "opt-out leaves the TV alone"
            );
            // A subsequent ordinary key is a barrier for the power events on
            // this same channel; no sleeps or assumptions about timer cadence.
            for (events, barrier, status) in [
                (
                    &["pause", "tv_standby", "tv_wait_input"][..],
                    "up",
                    "paused",
                ),
                (
                    &["play", "tv_standby", "pause", "tv_on"][..],
                    "right",
                    "paused",
                ),
                (&["play", "tv_standby", "stop", "tv_on"][..], "back", "idle"),
            ] {
                for key in events {
                    send(key).await;
                }
                send(barrier).await;
                let state = snapshots
                    .wait_for(|s| s["remote"] == barrier)
                    .await
                    .unwrap();
                assert_eq!(state["player"]["status"], status);
                assert!(!resume_requested.load(Ordering::Acquire));
            }
            drop(tv_power_rx);
            assert!(power("wake").await.is_err());
            snapshots
                .wait_for(|s| s["tv"]["power"] == "unavailable")
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(task, exercise)
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[test]
    fn tv_power_waits_for_matching_reports_and_can_retry_after_timeout() {
        let now = Instant::now();
        let mut power = TvPower::default();
        assert_eq!(power.status(), "unavailable");

        power.available = true;
        power.started(Standby, now);
        assert!(!power.report(TvOutput::On));
        assert!(!power.report(TvOutput::WaitingInput));
        assert_eq!(power.status(), "sleeping");
        assert!(!power.expired(now + STANDBY_TIMEOUT - Duration::from_millis(1)));
        assert!(power.expired(now + STANDBY_TIMEOUT));
        assert!(power.fail() == Some(Standby));
        assert_eq!(power.status(), "on");
        assert!(power.error().is_some());

        power.started(Standby, now);
        assert!(power.report(TvOutput::Standby));
        assert_eq!(power.status(), "standby");
        power.started(WakeTv, now);
        assert!(!power.report(TvOutput::Standby));
        assert_eq!(power.status(), "waking");
        assert!(!power.expired(now + STANDBY_TIMEOUT));
        assert!(power.fail() == Some(WakeTv));
        assert_eq!(power.status(), "standby");
        assert!(power.error().is_some());

        power.started(WakeTv, now);
        assert!(power.error().is_none());
        assert!(power.report(TvOutput::On));
        assert_eq!(power.status(), "on");
    }

    #[test]
    fn powered_on_without_lineup_selected_keeps_media_suspended() {
        let now = Instant::now();
        let mut power = TvPower {
            available: true,
            ..TvPower::default()
        };
        assert!(power.report(TvOutput::Standby));
        assert!(power.report(TvOutput::WaitingInput));
        assert_eq!(power.status(), "on");
        assert!(power.suspended());

        for power_reported_before_timeout in [true, false] {
            assert!(power.report(TvOutput::Standby));
            power.started(WakeTv, now);
            if power_reported_before_timeout {
                assert!(power.report(TvOutput::WaitingInput));
                assert_eq!(power.status(), "waking");
            }
            assert!(power.expired(now + WAKE_TIMEOUT));
            assert!(power.fail() == Some(WakeTv));
            if !power_reported_before_timeout {
                assert!(power.report(TvOutput::WaitingInput));
            }
            assert_eq!(power.status(), "on");
            assert!(power.suspended());
            assert!(power.error().unwrap().starts_with("The TV is on."));
            if power_reported_before_timeout {
                assert!(power.report(TvOutput::On));
                assert!(!power.suspended());
            } else {
                power.started(Standby, now);
                assert_eq!(power.status(), "sleeping");
            }
            assert!(power.error().is_none());
        }
    }

    #[test]
    fn idle_standby_counts_only_a_fresh_uninterrupted_idle_window() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut power = TvPower {
            available: true,
            ..TvPower::default()
        };
        power.observe_idle(at(0), true);
        assert!(!power.standby_due(at(5), 0));

        power.observe_idle(at(8), false);
        assert!(!power.standby_due(at(100), 5));
        power.observe_idle(at(100), true);
        assert!(!power.standby_due(at(104), 5));

        // A genuine interaction starts a new window, unlike repeated idle observations.
        power.reset_idle();
        power.observe_idle(at(104), true);
        power.observe_idle(at(108), true);
        assert!(!power.standby_due(at(108), 5));
        assert!(power.standby_due(at(109), 5));
    }

    #[test]
    fn idle_standby_attempts_once_and_rearms_after_wake() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut power = TvPower::default();
        power.observe_idle(at(0), true);
        assert!(!power.standby_due(at(60), 1), "CEC unavailable");

        power.available = true;
        power.observe_idle(at(60), true);
        assert!(!power.standby_due(at(60), 1));
        assert!(power.standby_due(at(61), 1));
        power.observe_idle(at(62), true);
        assert!(!power.standby_due(at(62), 1), "failed to queue CEC");

        power.reset_idle();
        power.observe_idle(at(70), true);
        assert!(power.standby_due(at(71), 1));
        power.started(Standby, at(71));
        power.observe_idle(at(72), true);
        assert!(!power.standby_due(at(72), 1), "request in flight");
        assert!(power.fail() == Some(Standby));
        power.observe_idle(at(90), true);
        assert!(!power.standby_due(at(90), 1), "TV did not confirm");

        assert!(power.report(TvOutput::Standby));
        power.observe_idle(at(100), true);
        assert!(!power.standby_due(at(150), 1), "TV already asleep");
        assert!(power.report(TvOutput::WaitingInput));
        power.observe_idle(at(150), true);
        assert!(!power.standby_due(at(151), 1), "TV on another input");
        assert!(power.report(TvOutput::On));
        power.observe_idle(at(160), true);
        assert!(!power.standby_due(at(160), 1));
        assert!(power.standby_due(at(161), 1));
    }

    #[test]
    fn only_a_lost_direct_hdmi_output_suspends_without_cec() {
        let hdmi = json!({"output":"drm","connector":"card0-HDMI-A-1"});
        let unplugged = json!({"display":false});
        assert!(hdmi_lost(&hdmi, &unplugged));
        assert!(!hdmi_lost(&hdmi, &json!({"display":true})));
        for before in [
            json!({"output":"headless"}),
            json!({"output":"x11","connector":"card0-HDMI-A-1"}),
            json!({"output":"drm","connector":"card1-eDP-1"}),
        ] {
            assert!(!hdmi_lost(&before, &unplugged));
        }
    }
}

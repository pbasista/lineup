use std::io;

use serde_json::{Value, json};
use tokio::{sync::mpsc, time::Instant};

use super::{
    AUDIO_PREROLL, Active, AudioFallback, AudioHandoff, DIAGNOSTIC_PROPERTIES,
    LIVE_VIDEO_DECODE_ERROR, LIVE_VIDEO_LIMIT_ERROR, LOAD_PROPERTIES, Mpv, Output,
    PREFETCH_GUARD_ID, Preroll, START_AT_TIMEOUT, START_FRAME_GRACE, SeekPhase, Session, gl_path,
    observed_properties, stateful_v4l2,
};

impl Session {
    pub(super) async fn event(
        &mut self,
        message: &Value,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        // Only messages that may change the playback gates need to recheck
        // them. In particular, keep the frequent clock observations cheap.
        let advance = match message["event"].as_str() {
            Some("log-message") => return self.log_message(message, mpv, tx).await,
            Some("property-change") => self.property_changed(message, mpv).await?,
            Some(event) => self.file_event(event, message, mpv, tx).await?,
            None => match message["request_id"].as_u64() {
                Some(request) => self.reply(request, message, mpv, tx).await?,
                None => self.active.is_some(),
            },
        };
        if advance {
            self.advance_playback(mpv, tx).await?;
        }
        Ok(())
    }

    async fn log_message(
        &mut self,
        message: &Value,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        let prefix = message["prefix"].as_str().unwrap_or_default();
        let text = message["text"].as_str().unwrap_or_default();
        if prefix == "cplayer" && crate::startup::enabled() {
            self.profile_player_log(text);
        } else if prefix == "vo/gpu" || prefix.starts_with("vo/gpu/") {
            if let Some(name) = text
                .trim()
                .strip_prefix("GL_RENDERER='")
                .and_then(|name| name.strip_suffix('\''))
            {
                self.gl_renderer =
                    Some(name.chars().filter(|c| !c.is_control()).take(160).collect());
                self.gpu = gl_path(name) == "gpu";
            }
        } else if matches!(prefix, "ffmpeg" | "ffmpeg/video")
            && message["level"] == "error"
            && text.contains("exceeds specified max pixel count")
            && self
                .active
                .as_ref()
                .is_some_and(|a| a.started && a.live_video_limit() > 0)
        {
            // RTSP need not advertise dimensions before decoding starts,
            // and a camera can change resolution mid-stream. Do not expose
            // the decoder's raw log when the hard pixel limit rejects it.
            mpv.stop().await?;
            self.fail(LIVE_VIDEO_LIMIT_ERROR, tx).await;
        }
        Ok(())
    }

    fn profile_player_log(&self, text: &str) {
        // A video-reconfig can describe a decoded frame that hr-seek
        // will discard. Distinguish submitting the frame from audio readiness.
        let ready = match text.trim_end() {
            "first video frame after restart shown" => Some("first_video_frame"),
            "audio ready" | "audio ready (and EOF)" => Some("audio_output_ready"),
            _ => None,
        };
        if let Some(ready) = ready {
            if let Some(active) = self
                .active
                .as_ref()
                .filter(|active| active.loaded && active.startup.is_some())
            {
                eprintln!(
                    "lineup_profile mpv_preroll generation={} event={ready} since_load_ms={}",
                    active.generation,
                    active.loading_since.elapsed().as_millis()
                );
            }
            return;
        }
        let phase = if text.starts_with("Prefetching: ") {
            "opening"
        } else if text.starts_with("Using prefetched/prefetching URL.") {
            "reused"
        } else if text.starts_with("Prefetched URL failed, retrying.") {
            "retrying"
        } else if text.contains("prefetch") && text.contains("demuxer options changed") {
            "incompatible"
        } else {
            return;
        };
        eprintln!(
            "lineup_profile mpv_prefetch generation={} event={phase}",
            self.generation
        );
    }

    async fn property_changed(&mut self, message: &Value, mpv: &mut Mpv) -> io::Result<bool> {
        let id = message["id"].as_u64();
        let data = &message["data"];
        if id == Some(PREFETCH_GUARD_ID) {
            mpv.prefetch_guard = data == true;
            return Ok(false);
        }
        let Some(name) = id
            .and_then(|id| id.checked_sub(1))
            .and_then(|i| observed_properties().nth(i as usize))
        else {
            return Ok(false);
        };
        if name == "current-ao" && self.probe_audio_fallback(data, mpv).await? {
            return Ok(false);
        }
        self.observe_decoder(name, data, mpv);
        if name == "paused-for-cache"
            && let Some(paused) = data.as_bool()
            && let Some(active) = &mut self.active
            && active.started
            && let Some(trace) = &mut active.startup
        {
            trace.cache_paused(paused);
        }
        self.update_property(name, data);
        if name == "pause"
            && data == true
            && !self.seeking()
            && let Some(active) = &mut self.active
            && active.keep_open
            && active.restarted
            && active.preroll.is_none()
            && !active.paused
            && active.eof_probe.is_none()
        {
            // keep-open pauses at EOF, but eof-reached is invalidated
            // by core-idle changes. A previously buffering core may
            // already be idle and skip that notification.
            active.eof_probe = Some(mpv.send(json!(["get_property", "eof-reached"])).await?);
        }
        Ok(matches!(
            name,
            "track-list"
                | "video-dec-params"
                | "vo-configured"
                | "paused-for-cache"
                | "seeking"
                | "core-idle"
                | "eof-reached"
        ))
    }

    async fn probe_audio_fallback(&mut self, ao: &Value, mpv: &mut Mpv) -> io::Result<bool> {
        let AudioFallback::Preferred(probe) = mpv.audio_fallback else {
            return Ok(false);
        };
        if ao != "null" || !self.active.as_ref().is_some_and(|a| a.started) {
            return Ok(false);
        }
        // A notification can have been queued by the outgoing file or
        // device. Confirm that the currently requested route is still null.
        if probe.is_none() {
            let request = mpv.send(json!(["get_property", "current-ao"])).await?;
            mpv.audio_fallback = AudioFallback::Preferred(Some(request));
        }
        Ok(true)
    }

    fn observe_decoder(&mut self, name: &str, data: &Value, mpv: &mut Mpv) {
        if name == "hwdec-current" && stateful_v4l2(data) {
            mpv.stateful = true;
            if let Some(start) = self
                .active
                .as_mut()
                .filter(|active| active.started)
                .and_then(|active| active.start_at.as_mut())
            {
                start.watched = true;
            }
        }
    }

    async fn reply(
        &mut self,
        request: u64,
        message: &Value,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<bool> {
        if self.audio_release_reply(request, message, mpv) {
            return Ok(false);
        }
        if matches!(mpv.audio_fallback, AudioFallback::Preferred(Some(probe)) if probe == request) {
            mpv.audio_fallback = AudioFallback::Preferred(None);
            if self.active.as_ref().is_some_and(|a| a.started) {
                if message["data"] == "null" {
                    self.fallback_audio(mpv).await?;
                } else {
                    self.update_property("current-ao", &message["data"]);
                }
            }
            return Ok(false);
        }
        let Some(active) = &mut self.active else {
            return Ok(false);
        };
        if active
            .playback_probe
            .as_ref()
            .and_then(|probe| probe.request)
            == Some(request)
        {
            active.playback_probe = None;
            return Ok(false);
        }
        if active.seek_reply(request, message) {
            return Ok(true);
        }
        if active.eof_probe == Some(request) {
            active.eof_probe = None;
            self.update_property("eof-reached", &message["data"]);
            return Ok(true);
        }
        if active
            .subtitles
            .reply(message, mpv, active.generation, tx)
            .await?
        {
            return Ok(false);
        }
        if let Some(&name) = active
            .refresh
            .and_then(|first| request.checked_sub(first))
            .and_then(|i| LOAD_PROPERTIES.get(i as usize))
            .or_else(|| {
                active
                    .diagnostics_refresh
                    .and_then(|first| request.checked_sub(first))
                    .and_then(|i| DIAGNOSTIC_PROPERTIES.get(i as usize))
            })
        {
            return self.refreshed_property(name, message, mpv, tx).await;
        }
        if request == active.request {
            active.entry = message["data"]["playlist_entry_id"].as_i64();
            if active.entry.is_none() {
                mpv.stop().await?;
                self.fail("mpv rejected the media load", tx).await;
            }
        }
        Ok(true)
    }

    async fn refreshed_property(
        &mut self,
        name: &'static str,
        message: &Value,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<bool> {
        let data = &message["data"];
        if name == "current-ao"
            && message["error"] == "success"
            && self.probe_audio_fallback(data, mpv).await?
        {
            return Ok(false);
        }
        let active = self
            .active
            .as_mut()
            .expect("property refresh belongs to the active file");
        if name == "track-list" {
            active.tracks_checked = true;
            if let Some(error) = track_error(active, mpv, data) {
                mpv.stop().await?;
                self.fail(error, tx).await;
                return Ok(false);
            }
            if active.expects_external_audio(mpv) {
                if let Some(trace) = &mut active.startup {
                    trace.audio_ready();
                }
                report_loaded(tx, active.generation).await;
            }
        }
        let seeking = name == "eof-reached" && active.seeking();
        self.observe_decoder(name, data, mpv);
        // mpv can publish an empty track list while replacing the previous
        // file. The new file's explicit reply supersedes that notification.
        if (name == "track-list" || self.prop(name).is_null())
            && message["error"] == "success"
            && !seeking
        {
            self.update_property(name, data);
        }
        Ok(true)
    }

    async fn file_event(
        &mut self,
        event: &str,
        message: &Value,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<bool> {
        let entry = if matches!(event, "start-file" | "end-file") {
            let entry = message["playlist_entry_id"].as_i64();
            // The core must also track the outgoing entry after the session
            // has dropped it, to recognize delivery of its decoder teardown.
            mpv.track_entry(event, entry);
            entry
        } else {
            None
        };
        if matches!(
            event,
            "seek" | "audio-reconfig" | "video-reconfig" | "playback-restart"
        ) && let Some(active) = &mut self.active
            && active.started
            && let Some(trace) = &mut active.startup
        {
            trace.mpv_event(event);
        }
        let mut clock_running = false;
        if matches!(event, "audio-reconfig" | "playback-restart")
            && !mpv.null_audio
            && self.active.as_ref().is_some_and(|active| active.started)
        {
            clock_running = self.observe_pcm(mpv);
        }
        if event == "idle" {
            self.probe_audio_release(mpv).await?;
            if self.holding {
                // An error in the retired source can release the VO underneath us.
                self.holding = false;
                self.drained_audio = false;
                self.status = "idle";
            }
        }
        let Some(active) = &mut self.active else {
            return Ok(false);
        };
        let current_entry = entry.is_some() && entry == active.entry;
        if crate::startup::enabled()
            && let Some(target) = active.reopen_at
            && (event == "start-file" && current_entry
                || active.started && matches!(event, "file-loaded" | "playback-restart"))
        {
            eprintln!(
                "lineup_profile mpv_decoder_seek generation={} pid={:?} target={target:.3} event={event} since_load_ms={}",
                active.generation,
                mpv.child.id(),
                active.loading_since.elapsed().as_millis()
            );
        }
        match event {
            "start-file" if current_entry => {
                active.started = true;
                if let Some(trace) = &mut active.startup {
                    trace.start_file();
                }
            }
            "end-file" if current_entry => return self.file_ended(message, mpv, tx).await,
            "file-loaded" if active.started => return self.file_loaded(mpv, tx).await,
            "audio-reconfig" if active.started && active.loaded => {
                // mpv notifies for the audio chain itself before file-loaded;
                // a later notification means the output may have changed.
                active.require_full_audio_lead();
                // DRM's ALSA output clocks silence while paused, so warm-up
                // can overlap decoding and filling the initial cache.
                if clock_running && !active.restarted {
                    active.audio_clock_since = Some(Instant::now());
                }
            }
            "playback-restart" if active.started && active.loaded => {
                active.playback_restarted(clock_running);
                self.props.insert("seeking", Value::Bool(false));
            }
            "seek" if active.started && !active.live() => {
                active.seek_started();
                self.props.remove("eof-reached");
                self.tv.interrupt();
            }
            _ => (),
        }
        Ok(true)
    }

    async fn file_loaded(&mut self, mpv: &mut Mpv, tx: &mpsc::Sender<Value>) -> io::Result<bool> {
        let active = self
            .active
            .as_mut()
            .expect("file-loaded belongs to the active file");
        if let Some(target) = active.reopen_at
            && let Some(next) = active.pending_seek.take()
            && next != target
        {
            // Coalesce remote repeats while the replacement opens.
            active.reopen_at = Some(next);
            self.load(mpv, tx).await?;
            return Ok(false);
        }
        active.loaded = true;
        if let Some(start) = &mut active.start_at {
            start.deadline = Some(Instant::now() + START_AT_TIMEOUT);
        }
        if let Some(trace) = &mut active.startup {
            trace.file_loaded();
        }
        // A pending video load on cold DRM can initialize the real video
        // chain without configuring a dummy frame first. Keep the window for
        // subsequent audio-only playback and for the idle UI.
        mpv.force_window().await?;
        if std::mem::take(&mut active.forced_mp4) {
            // Both tracks are open. Don't leave a container hint
            // active for subtitles selected later in this entry.
            mpv.set("demuxer-lavf-format", json!("")).await?;
        }
        // Identical values can be coalesced across replacements. Seed the
        // new generation's playback gates before deferring diagnostics.
        active.refresh = Some(mpv.serial + 1);
        for name in LOAD_PROPERTIES {
            mpv.send(json!(["get_property", name])).await?;
        }
        if !active.keep_open {
            active.refresh_diagnostics(mpv).await?;
        }
        if active.preroll.is_none() && active.paused != active.pause_at_load {
            mpv.set("pause", json!(active.paused)).await?;
        }
        if let Some(target) = active.pending_seek.take() {
            active.seek(mpv, target).await?;
        }
        if !active.expects_external_audio(mpv) {
            report_loaded(tx, active.generation).await;
        }
        Ok(true)
    }

    async fn file_ended(
        &mut self,
        message: &Value,
        mpv: &mut Mpv,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<bool> {
        let active = self
            .active
            .as_mut()
            .expect("end-file belongs to the active entry");
        match message["reason"].as_str() {
            Some("eof") => {
                if let Some(start) = active.start_at.as_mut().filter(|start| start.require_video) {
                    start.deadline = Some(Instant::now());
                    self.watch_start_at(mpv, tx).await?;
                    return Ok(false);
                }
                self.ended(mpv, tx, false).await?;
            }
            Some("stop" | "quit") => (),
            Some("redirect") => {
                mpv.stop().await?;
                self.fail("Media redirected to an unsupported playlist", tx)
                    .await;
            }
            _ if matches!(mpv.audio_fallback, AudioFallback::Preferred(_))
                && message["file_error"] == "audio output initialization failed" =>
            {
                // A core without audio-fallback-to-null can lose the audio
                // chain entirely. Retry the same entry once on the default.
                self.fallback_audio(mpv).await?;
                self.load(mpv, tx).await?;
                return Ok(false);
            }
            _ => {
                // file_error is an mpv error name, not a URL or a log line.
                let explanation = match message["file_error"].as_str() {
                    Some("loading failed") if active.live() => "mpv could not open the live stream",
                    Some("loading failed") => {
                        "mpv could not open the media (network error or expired source)"
                    }
                    Some("no audio or video data played")
                        if mpv.output != Output::Headless && active.live_video_limit() > 0 =>
                    {
                        LIVE_VIDEO_DECODE_ERROR
                    }
                    Some("no audio or video data played") => "mpv found no playable audio or video",
                    Some("audio output initialization failed") => {
                        "mpv could not open the audio output"
                    }
                    Some("video output initialization failed") => {
                        "mpv could not open the video output"
                    }
                    _ => "mpv failed to play the media",
                };
                self.fail(explanation, tx).await;
            }
        }
        Ok(true)
    }
}

impl Active {
    fn playback_restarted(&mut self, clock_running: bool) {
        self.restarted = true;
        let now = Instant::now();
        if let Some(start) = self.start_at.as_mut().filter(|start| start.require_video) {
            // mpv counts video EOF as ready, so an audio-only restart
            // gives the frame observers time to arrive, not a new seek timeout.
            start.deadline = start.deadline.map(|t| t.min(now + START_FRAME_GRACE));
        } else {
            self.reopen_at = None;
            self.start_at = None;
        }
        // Count restart and the track check toward the ALSA lead
        // even while the frame/property or cache gate is closed.
        if self.preroll.is_some() {
            let deadline = if self.audio_handoff == AudioHandoff::Retained {
                // The compatible DRM ALSA stream has been clocking
                // silence since the preceding track drained.
                now
            } else {
                self.audio_clock_since
                    .filter(|_| clock_running)
                    .unwrap_or(now)
                    + AUDIO_PREROLL
            };
            self.preroll = Some(Preroll::Leading(deadline));
        }
        self.seeking = false;
        self.seek
            .take_if(|seek| matches!(seek.phase, SeekPhase::Restarting));
    }

    fn seek_started(&mut self) {
        self.require_full_audio_lead();
        if let Some(seek) = &mut self.seek
            && !matches!(seek.phase, SeekPhase::Requested(_))
        {
            seek.phase = SeekPhase::Restarting;
            if let Some(start) = &mut self.start_at {
                start.target = seek.target;
                start.deadline = Some(Instant::now() + START_AT_TIMEOUT);
            }
        }
        self.seeking = true;
        self.eof_probe = None;
        if self.preroll.is_some() {
            self.restarted = false;
            self.preroll = Some(Preroll::Waiting);
        }
    }
}

fn track_error(active: &Active, mpv: &Mpv, tracks: &Value) -> Option<&'static str> {
    if mpv.output != Output::Headless && active.oversized_live_video(tracks) {
        return Some(LIVE_VIDEO_LIMIT_ERROR);
    }
    let external = active.expects_external_audio(mpv);
    if !(external || active.snapshot_audio() || active.youtube_live()) {
        return None;
    }
    // mpv can report file-loaded even if a separate audio URL failed.
    // Check this load's own reply, not an earlier VO event.
    let selected_audio = |external: bool| {
        tracks.as_array().is_some_and(|tracks| {
            tracks.iter().any(|t| {
                t["type"] == "audio"
                    && t["selected"] == true
                    && (!external || t["external"] == true)
            })
        })
    };
    if (active.snapshot_audio() || active.youtube_live()) && !selected_audio(false) {
        Some("No playable audio track in the live stream")
    } else if external && !selected_audio(true) {
        Some("mpv could not open the separate audio stream")
    } else {
        None
    }
}

async fn report_loaded(tx: &mpsc::Sender<Value>, generation: u64) {
    let _ = tx
        .send(json!({"event":"loaded", "generation":generation}))
        .await;
}

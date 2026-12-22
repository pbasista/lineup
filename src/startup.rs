use std::{
    fmt,
    io::{self, Write},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::time::Instant;

pub(crate) fn enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("LINEUP_PROFILE").is_some_and(|s| s == "1"));
    *ENABLED
}

#[derive(Clone)]
pub(crate) struct Transport(Arc<TransportTiming>);

struct TransportTiming {
    generation: u64,
    requested: Instant,
    active: AtomicBool,
    next_range: AtomicU64,
    first_byte: OnceLock<Instant>,
}

impl Transport {
    pub(crate) fn first_byte(&self) {
        self.0.first_byte.get_or_init(Instant::now);
    }

    pub(crate) fn range(&self, track: &'static str) -> Option<RangeTiming> {
        self.0.active.load(Ordering::Relaxed).then(|| RangeTiming {
            generation: self.0.generation,
            requested: self.0.requested,
            id: self.0.next_range.fetch_add(1, Ordering::Relaxed),
            started: Instant::now(),
            track,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RangeTiming {
    generation: u64,
    requested: Instant,
    id: u64,
    started: Instant,
    track: &'static str,
}

impl RangeTiming {
    pub(crate) fn log(self, event: &'static str, detail: fmt::Arguments<'_>) {
        let now = Instant::now();
        let _ = writeln!(
            io::stderr().lock(),
            "lineup_profile media_range generation={} range={} track={} event={} \
             time_ms={} range_ms={} {}",
            self.generation,
            self.id,
            self.track,
            event,
            Millis(Some(now - self.requested)),
            Millis(Some(now - self.started)),
            detail,
        );
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Local,
    Cache,
    Prepared,
    Queued,
    Direct,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cache => "cache",
            Self::Prepared => "prepared",
            Self::Queued => "queued",
            Self::Direct => "direct",
        }
    }
}

struct Mpv {
    load: Instant,
    position: f64,
    start_file: Option<Instant>,
    file_loaded: Option<Instant>,
    seek: Option<Instant>,
    audio_reconfig: Option<Instant>,
    video_reconfig: Option<Instant>,
    audio_ready: Option<Instant>,
    cache_pause: Option<Instant>,
    cache_resume: Option<Instant>,
    restart: Option<Instant>,
    external_audio: bool,
}

impl Mpv {
    fn playable(&self) -> Option<Instant> {
        let at = self.file_loaded?.max(self.restart?);
        if self.external_audio {
            Some(at.max(self.audio_ready?))
        } else {
            Some(at)
        }
    }
}

pub(crate) struct Trace {
    generation: u64,
    requested: Instant,
    prepare_begin: Option<Instant>,
    source_begin: Option<Instant>,
    source: Option<(Source, Instant)>,
    cache_begin: Option<Instant>,
    prepared: Option<Instant>,
    player_begin: Option<Instant>,
    transport: Option<Transport>,
    attempts: u32,
    mpv: Option<Mpv>,
}

impl Trace {
    pub(crate) fn new(generation: u64) -> Option<Box<Self>> {
        enabled().then(|| {
            Box::new(Self {
                generation,
                requested: Instant::now(),
                prepare_begin: None,
                source_begin: None,
                source: None,
                cache_begin: None,
                prepared: None,
                player_begin: None,
                transport: None,
                attempts: 0,
                mpv: None,
            })
        })
    }

    pub(crate) fn begin_prepare(&mut self) {
        self.prepare_begin = Some(Instant::now());
    }

    pub(crate) fn begin_source(&mut self) {
        self.source_begin = Some(Instant::now());
    }

    pub(crate) fn resolved(&mut self, source: Source) {
        if matches!(source, Source::Local | Source::Cache) {
            self.source_begin = self.prepare_begin;
        }
        self.source = Some((source, Instant::now()));
    }

    pub(crate) fn begin_cache(&mut self) {
        self.cache_begin = Some(Instant::now());
    }

    pub(crate) fn transport(&mut self) -> Transport {
        self.transport
            .get_or_insert_with(|| {
                Transport(Arc::new(TransportTiming {
                    generation: self.generation,
                    requested: self.requested,
                    active: AtomicBool::new(true),
                    next_range: AtomicU64::new(1),
                    first_byte: OnceLock::new(),
                }))
            })
            .clone()
    }

    pub(crate) fn prepared(&mut self) {
        self.prepared = Some(Instant::now());
    }

    pub(crate) fn begin_player(&mut self) {
        self.player_begin = Some(Instant::now());
    }

    pub(crate) fn mpv_load(&mut self, at: Instant, position: f64, external_audio: bool) {
        self.attempts += 1;
        self.mpv = Some(Mpv {
            load: at,
            position,
            start_file: None,
            file_loaded: None,
            seek: None,
            audio_reconfig: None,
            video_reconfig: None,
            audio_ready: None,
            cache_pause: None,
            cache_resume: None,
            restart: None,
            external_audio,
        });
    }

    pub(crate) fn start_file(&mut self) {
        if let Some(mpv) = &mut self.mpv {
            mpv.start_file.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn file_loaded(&mut self) {
        if let Some(mpv) = &mut self.mpv {
            mpv.file_loaded.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn audio_ready(&mut self) {
        if let Some(mpv) = &mut self.mpv {
            mpv.audio_ready.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn mpv_event(&mut self, event: &str) {
        if let Some(mpv) = &mut self.mpv {
            let time = match event {
                "seek" => &mut mpv.seek,
                "audio-reconfig" => &mut mpv.audio_reconfig,
                "video-reconfig" => &mut mpv.video_reconfig,
                "playback-restart" => &mut mpv.restart,
                _ => return,
            };
            time.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn cache_paused(&mut self, paused: bool) {
        if let Some(mpv) = &mut self.mpv {
            if paused {
                mpv.cache_pause.get_or_insert_with(Instant::now);
            } else if mpv.cache_pause.is_some() {
                mpv.cache_resume.get_or_insert_with(Instant::now);
            }
        }
    }

    pub(crate) fn report(&self, paused: bool, buffering: bool) -> bool {
        let Some((source, resolved)) = self.source else {
            return false;
        };
        let Some(mpv) = &self.mpv else {
            return false;
        };
        let Some(playable) = mpv.playable() else {
            return false;
        };
        if !paused && buffering {
            return false;
        }
        let playing = (!paused).then(Instant::now);
        let upstream = self
            .transport
            .as_ref()
            .and_then(|transport| transport.0.first_byte.get())
            .copied();
        let ms = |at: Option<Instant>| Millis(at.map(|at| at.duration_since(self.requested)));
        let cache_setup = self
            .cache_begin
            .zip(self.prepared)
            .map(|(start, end)| end - start);
        let _ = writeln!(
            io::stderr().lock(),
            "lineup_profile playback generation={} source={} attempts={} start_s={:.3} \
             prepare_begin_ms={} source_begin_ms={} source_resolved_ms={} cache_setup_ms={} \
             prepared_ms={} player_begin_ms={} mpv_load_ms={} mpv_start_file_ms={} \
             upstream_first_byte_ms={} mpv_file_loaded_ms={} seek_ms={} audio_reconfig_ms={} \
             video_reconfig_ms={} external_audio_ready_ms={} cache_pause_ms={} cache_resume_ms={} \
             playback_restart_ms={} first_playable_ms={} playing_ms={}",
            self.generation,
            source.name(),
            self.attempts,
            mpv.position,
            ms(self.prepare_begin),
            ms(self.source_begin),
            ms(Some(resolved)),
            Millis(cache_setup),
            ms(self.prepared),
            ms(self.player_begin),
            ms(Some(mpv.load)),
            ms(mpv.start_file),
            ms(upstream),
            ms(mpv.file_loaded),
            ms(mpv.seek),
            ms(mpv.audio_reconfig),
            ms(mpv.video_reconfig),
            ms(mpv.audio_ready),
            ms(mpv.cache_pause),
            ms(mpv.cache_resume),
            ms(mpv.restart),
            ms(Some(playable)),
            ms(playing),
        );
        true
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        if let Some(transport) = &self.transport {
            transport.0.active.store(false, Ordering::Relaxed);
        }
    }
}

struct Millis(Option<Duration>);

impl fmt::Display for Millis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(duration) => write!(f, "{:.3}", duration.as_secs_f64() * 1_000.),
            None => f.write_str("-"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_audio_must_be_confirmed_even_if_mpv_has_already_restarted() {
        let load = Instant::now();
        let restarted = load + Duration::from_millis(100);
        let mut mpv = Mpv {
            load,
            position: 0.0,
            start_file: Some(load),
            file_loaded: Some(load + Duration::from_millis(50)),
            seek: None,
            audio_reconfig: None,
            video_reconfig: None,
            audio_ready: None,
            cache_pause: None,
            cache_resume: None,
            restart: Some(restarted),
            external_audio: true,
        };
        assert_eq!(mpv.playable(), None);

        let confirmed = restarted + Duration::from_millis(25);
        mpv.audio_ready = Some(confirmed);
        assert_eq!(mpv.playable(), Some(confirmed));
    }
}

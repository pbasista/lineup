mod health;
mod history;
mod intent;
mod kodi;
mod local;
mod media;
mod playback;
mod playlists;
mod power;
mod queue;
mod remote;
mod slides;
mod snapshots;
mod soundtrack;
mod sponsor;
mod tracks;
mod view;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    env,
    future::{Future, pending},
    path::{Path, PathBuf},
    pin::Pin as FuturePin,
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{FutureExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{self, Instant},
};

use crate::{
    Options,
    cache::{Cache, CoverageMap, DownloadMap},
    hardware,
    library::{Library, Store, immich, live, live_playback, number, resume, text, youtube},
    player, source, updater,
};
use media::{Outcome, Pin, Prefetch, Tier, Work};
use playback::{PlaybackReport, Status};
use power::{TvPower, Wake};
use queue::{Import, NextSource, Order};
use remote::{ChannelPreview, Focus};
use sponsor::{PendingSeek, Skip, Skips};

/// Internal edits cannot be selected by an `op` supplied to the browser API.
#[derive(Debug, PartialEq)]
pub(crate) enum Request {
    Command(Value),
    KodiPlaylist(KodiPlaylistEdit),
}

impl From<Value> for Request {
    fn from(value: Value) -> Self {
        Self::Command(value)
    }
}

pub(crate) type Command = (Request, oneshot::Sender<Result<Value>>);
pub(crate) use kodi::{KodiEdit, KodiPlaylistEdit, KodiPosition, KodiRepeat, MAX_KODI_ADD};

type Priming = FuturePin<Box<dyn Future<Output = ()> + Send>>;
type DecoderCheck = FuturePin<Box<dyn Future<Output = bool> + Send>>;

const CHECKPOINT: Duration = Duration::from_secs(15);
const MAINTENANCE: Duration = Duration::from_secs(4);
// Allow a slow extraction, bounded range reads and recovery before EOF,
// without normally outliving a prepared source's 120-second lease.
const PREFETCH_LEAD: f64 = 105.;
const NEXT_PRIORITY: f64 = 15.;

pub(crate) const CHANNEL_DELAY_MS: u64 = 2_000;

// Shared by the transport timer and TV renderer. A monotonic deadline lets
// the TV animate locally even while playback is paused, without publishing
// the entire queue on every countdown frame.
pub(crate) fn channel_clock_ms() -> u64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_millis() as u64
}

struct Job(JoinHandle<()>);
impl Drop for Job {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Selected,
    Resolving,
    WaitingTools,
    WaitingAudio,
    Loaded,
    Snapshots,
    Failed,
}
impl Phase {
    fn wants_media(self) -> bool {
        matches!(
            self,
            Self::Resolving
                | Self::WaitingTools
                | Self::WaitingAudio
                | Self::Loaded
                | Self::Snapshots
        )
    }
}

enum PlayerMedia {
    Idle,
    Active {
        video: bool,
        v4l2_candidate: bool,
        replacing: bool,
        pin: Option<Pin>,
        _relay: Option<crate::live::Relay>,
    },
    Transition,
}

impl PlayerMedia {
    fn transitioning(&self) -> bool {
        matches!(
            self,
            Self::Transition
                | Self::Active {
                    replacing: true,
                    ..
                }
        )
    }
}

enum Update {
    LiveStill(u64, crate::live::still::Source, Option<bytes::Bytes>, bool),
    SnapshotAudio(u64, Option<(String, Option<crate::live::Relay>)>),
    SlideVideo(u64, Result<String>),
    ImportItem(String, u64, Value),
    ImportDone(String, u64, Result<bool>),
    Tracks(u64, tracks::Response),
    Probe {
        device: Value,
        tools: Value,
        tool: Option<PathBuf>,
        worker_stale: bool,
        cache: Value,
        coverage: CoverageMap,
        downloads: DownloadMap,
        cache_report_generation: u64,
    },
    Benchmark(u64, Result<Value>),
}

struct Controller {
    options: Options,
    client_count: usize,
    local: Option<Arc<local::Sample>>,
    store: Store,
    lib: Library,
    cache: Cache,
    resolver: source::Resolver,
    stats: Value,
    cache_coverage: view::PublishedMap<crate::cache::Coverage>,
    cache_downloads: view::PublishedMap<crate::cache::DownloadInfo>,
    cache_scope: Option<Arc<HashSet<String>>>,
    cache_report_generation: u64,
    tools: Value,
    tool: Option<PathBuf>,
    device: Value,
    probe_device: Value,
    benchmark_history: Arc<Value>,
    cpu: health::Cpu,
    decoder_check: Option<DecoderCheck>,
    player: PlaybackReport,
    message: String,
    import_notice: Option<(String, Instant)>,
    phase: Phase,
    paused: bool,
    wake: Option<Wake>,
    generation: u64,
    tier: Tier,
    refreshed: bool,
    source_loading: Option<Work>,
    // Retain a ready next result alongside the latest explicit intent, but
    // never run two speculative extractions at once.
    preview_job: Option<intent::Intent>,
    prefetch: Option<Prefetch>,
    prefetch_attempted: bool,
    play_next_prefetch: Option<String>,
    focus_prefetch_at: Option<Instant>,
    prime_requested: Option<Instant>,
    priming: Option<Priming>,
    pin_locks: HashMap<String, Weak<Mutex<()>>>,
    player_media: PlayerMedia,
    snapshots: snapshots::Snapshots,
    tracks: tracks::Tracks,
    quality_heights: BTreeSet<u64>,
    segment_job: Option<sponsor::Lookup>,
    segment_requested: bool,
    recent_segments: sponsor::RecentSegments,
    skips: Skips,
    seek: Option<PendingSeek>,
    usage_time: f64,
    accounted: bool,
    counted_play: bool,
    samples: Option<(Instant, f64, f64)>,
    overload_for: f64,
    fallback_at: Instant,
    order: Order,
    history: history::History,
    imports: Vec<Import>,
    updates: mpsc::Sender<Update>,
    controls: mpsc::Sender<player::Control>,
    player_tx: mpsc::Sender<Value>,
    slides: slides::Slides,
    soundtrack: soundtrack::Soundtrack,
    direct_video: Option<String>,
    maintenance: Option<Job>,
    maintenance_at: Instant,
    benchmark: Option<Job>,
    benchmark_release: Option<oneshot::Sender<()>>,
    benchmark_error: String,
    benchmark_attempted: bool,
    benchmark_token: u64,
    dirty_lib: bool,
    checkpoint_at: Instant,
    remote: String,
    focus: Focus,
    channel: Option<ChannelPreview>,
    tv_power: TvPower,
    overlay_until: Instant,
    interacted_at: Instant,
    last_volume: u64,
}

pub async fn run(
    options: Options,
    mut commands: mpsc::Receiver<Command>,
    state: watch::Sender<Arc<crate::snapshot::Snapshot>>,
    captures: mpsc::Receiver<player::ScreenRequest>,
    mut cec_events: mpsc::Receiver<String>,
    mut clients: watch::Receiver<usize>,
) -> Result<()> {
    tokio::fs::create_dir_all(&options.data).await?;
    tokio::fs::create_dir_all(&options.runtime).await?;
    let (store, mut lib, mut position) = Store::open(&options.data.join("library.sqlite3"))?;
    // A LAN name is a display hint only. Never delay playback, change the
    // advertised URL or add reverse DNS results to the HTTP Host allowlist.
    let mut names = tokio::task::JoinSet::new();
    if options.resolve_hostname {
        let ip = options.controller_listen.ip();
        names.spawn_blocking(move || crate::identity::reverse_name(ip));
    }
    // The controller shares its task with axum. Keep driver calls (including
    // potentially blocking DRM closes) off it while the replay cache opens.
    let mut discovery = tokio::task::spawn_blocking(|| {
        let start = crate::startup::enabled().then(Instant::now);
        let device = hardware::probe();
        if let Some(start) = start {
            eprintln!(
                "lineup_profile initial_probe elapsed_ms={}",
                start.elapsed().as_millis()
            );
        }
        device
    });
    let cache = Cache::open(options.cache.clone()).await?;
    let (percent, gib) = cache_budget(&lib.settings);
    cache.configure(percent, gib).await;
    options.photos.open(&options.data, cache.clone()).await?;
    // Share the live cache only after recovery and budget enforcement. HTTP
    // startup must not wait for a potentially large cache index to be scanned.
    options.download_cache.get_or_init(|| cache.clone());
    let (tools, tool) = tool_status(&options.tools);
    // A sample exists only while the administrator who supplied it runs this instance.
    let old_size = lib.size();
    lib.prune_photos(&options.photos);
    lib.queue
        .retain(|i| i["local"] != true && i["presentation_music"] != true);
    for list in &mut lib.playlists {
        list.items
            .retain(|i| i["local"] != true && i["presentation_music"] != true);
    }
    let mut dirty_lib = old_size != lib.size();
    if lib.current.is_some() && lib.index().is_none() {
        lib.current = None;
        position = 0.;
        dirty_lib = true;
    }
    let sample = if let Some(path) = &options.sample {
        let path = tokio::fs::canonicalize(path)
            .await
            .context("Could not locate the local sample")?;
        ensure!(
            tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()),
            "The local sample must be a regular file"
        );
        let item = media::local_item(&path)?;
        Some((Arc::new(local::Sample::new(path)), item))
    } else {
        None
    };
    // Keep diagnostics live even while a driver is waiting for a modeset.
    let mut readings = std::pin::pin!(health::readings(MAINTENANCE));
    let mut cpu = health::Cpu::default();
    let mut device = loop {
        tokio::select! {
            result = &mut discovery => break result.context("Discover playback hardware")?,
            Some(reading) = readings.next() => {
                cpu.record(reading);
                let partial = json!({
                    "base_url":options.base_url, "cpu":cpu, "version":env!("CARGO_PKG_VERSION"),
                    "hostname":options.hostname, "local_hostname":options.local_hostname,
                    "address":options.controller_listen,
                });
                state.send_replace(Arc::new(crate::snapshot::Snapshot::startup(partial)));
            }
        }
    };
    let cache_scope = Arc::new(cache_item_ids(&lib));
    let (mode, priority) = media::coverage_policy(&lib.settings, &device);
    let (stats, (cache_coverage, cache_downloads)) = cache
        .stats_with_coverage(cache_scope.clone(), mode, priority)
        .await;
    let (updates, mut events) = mpsc::channel(64);
    let (controls, player_commands) = mpsc::channel(64);
    let (player_tx, mut player_events) = mpsc::channel(64);
    let mut player_task = Job(tokio::spawn(player::run(
        player_commands,
        player_tx.clone(),
        options.runtime.clone(),
        cache.clone(),
        captures,
    )));
    let now = Instant::now();
    let volume = lib.settings["volume"].as_u64().unwrap_or(55);
    let mut c = Controller {
        options,
        client_count: *clients.borrow_and_update(),
        local: sample.as_ref().map(|(sample, _)| sample.clone()),
        store,
        lib,
        cache,
        resolver: source::Resolver::default(),
        stats,
        cache_coverage: cache_coverage.into(),
        cache_downloads: cache_downloads.into(),
        cache_scope: Some(cache_scope),
        cache_report_generation: 0,
        tools,
        tool,
        probe_device: device.clone(),
        benchmark_history: take_benchmark_history(&mut device),
        cpu,
        decoder_check: None,
        device,
        player: PlaybackReport::default(),
        message: String::new(),
        import_notice: None,
        phase: Phase::Selected,
        paused: true,
        wake: None,
        generation: 0,
        tier: Tier::Default,
        refreshed: false,
        source_loading: None,
        preview_job: None,
        prefetch: None,
        prefetch_attempted: false,
        play_next_prefetch: None,
        focus_prefetch_at: None,
        prime_requested: Some(now),
        priming: None,
        pin_locks: HashMap::new(),
        player_media: PlayerMedia::Idle,
        snapshots: snapshots::Snapshots::default(),
        tracks: tracks::Tracks::default(),
        quality_heights: BTreeSet::new(),
        segment_job: None,
        segment_requested: false,
        recent_segments: sponsor::RecentSegments::default(),
        skips: Skips::default(),
        seek: None,
        usage_time: 0.,
        accounted: false,
        counted_play: false,
        samples: None,
        overload_for: 0.,
        fallback_at: now,
        order: Order::default(),
        history: history::History::default(),
        imports: Vec::new(),
        updates,
        controls,
        player_tx,
        slides: slides::Slides::default(),
        soundtrack: soundtrack::Soundtrack::default(),
        direct_video: None,
        maintenance: None,
        maintenance_at: now + MAINTENANCE,
        benchmark: None,
        benchmark_release: None,
        benchmark_error: String::new(),
        benchmark_attempted: false,
        benchmark_token: 0,
        dirty_lib,
        checkpoint_at: now,
        remote: String::new(),
        focus: Focus::default(),
        channel: None,
        tv_power: TvPower::default(),
        overlay_until: now,
        interacted_at: now,
        last_volume: if volume == 0 { 55 } else { volume },
    };
    let restored = c.lib.current.clone();
    c.passive(
        Phase::Selected,
        if restored.is_some() {
            Status::Paused
        } else {
            Status::Idle
        },
        position,
    );
    c.remember_position();
    c.publish(&state, true).await?;
    c.prepare_decoder();
    if let Some((_, item)) = sample {
        let key = text(&item, "key").to_owned();
        c.lib.insert(item, "now", None)?;
        c.structural();
        c.select(key, None, false).await?;
    } else if c.lib.settings["autoplay"] == true {
        if let Some(key) = restored {
            c.select(key, Some(position), false).await?;
        } else if let Some(key) = c.order.next(&c.lib, false).map(str::to_owned) {
            c.select(key, None, false).await?;
        }
    }
    c.flush()?;
    c.maybe_prime();
    let mut tick = time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut changed = true;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    loop {
        // Observe transport changes even if a short session starts and ends
        // between controller ticks.
        c.observe_idle_standby(Instant::now());
        let interacted_at = c.interacted_at;
        let channel_until_ms = c.channel.as_ref().map(|preview| preview.until_ms);
        let result = tokio::select! {
            _ = sigterm.recv() => break,
            signal = &mut interrupt => { signal?; break; }
            Ok(()) = clients.changed() => {
                c.client_count = *clients.borrow_and_update();
                // Only the landing screen uses this badge. Don't republish the
                // web library or disturb video playback when a tab connects.
                if !c.phase.wants_media() && !c.slides.active() && c.device["display"] == true {
                    let current = state.borrow().clone();
                    c.send_view(Some(&current)).await?;
                }
                continue;
            }
            Some(Ok(Some(name))) = names.join_next(), if !names.is_empty() => {
                if name.contains('.') || !c.options.hostname.as_deref().is_some_and(|h| h.contains('.')) {
                    c.options.hostname = Some(name);
                    c.publish(&state, true).await?;
                }
                continue;
            }
            command = commands.recv() => {
                let Some((command, reply)) = command else {break};
                let (result, publish) = match command {
                    Request::Command(value) => (c.command(&value).await, needs_publication(&value)),
                    Request::KodiPlaylist(edit) => (c.kodi_playlist(edit).await, true),
                };
                if !publish {
                    let _ = reply.send(result);
                    Ok(())
                } else {
                    let save = c.flush();
                    // A successful write must already be visible to a subsequent GET.
                    let publish = c.publish(&state, true).await;
                    changed = false;
                    let _ = reply.send(result.and_then(|value| save.map(|()| value)));
                    publish
                }
            }
            Some(event) = player_events.recv() => {
                // Coalesce position ticks, not transport changes or acknowledgements.
                let immediate = event["event"] != "state"
                    || !c.player.same_status(&event["player"]["status"]);
                let h264_degraded = hardware::h264_degraded(&c.device);
                let result = c.player_event(event).await;
                let immediate = immediate || h264_degraded != hardware::h264_degraded(&c.device);
                changed = !immediate;
                if immediate { c.publish(&state, true).await.and(result) } else { result }
            }
            // A rejected continuation can leave mpv replaying the same expired
            // range for seconds. Only the currently owned lease can trigger this.
            () = async {
                if let PlayerMedia::Active { pin: Some(pin), .. } = &c.player_media
                    && let Some(rejected) = &pin.rejected
                {
                    rejected.cancelled().await
                } else {
                    pending().await
                }
            }, if c.phase == Phase::Loaded && c.wake.is_none() => {
                changed = true;
                c.source_rejected().await
            }
            loaded = c.slides.loaded() => {
                let result = c.show_loaded(loaded).await;
                changed = false;
                c.publish(&state, true).await.and(result)
            }
            Some(event) = events.recv() => { changed = true; c.update(event).await }
            segments = async {
                if let Some(job) = &mut c.segment_job { job.finish().await } else { pending().await }
            } => {
                c.segment_job = None;
                if let Some((id, items)) = segments {
                    changed = true;
                    c.install_segments(id, items);
                    c.maybe_prefetch();
                    c.schedule_skip().await
                } else {
                    Ok(())
                }
            }
            Some(reading) = readings.next() => {
                c.cpu.record(reading);
                changed = true;
                Ok(())
            }
            Some(key) = cec_events.recv() => {
                let action = c.cec(key).await;
                changed = false;
                c.publish(&state, true).await.and(action)
            }
            () = async {
                if let Some(until_ms) = channel_until_ms {
                    time::sleep(Duration::from_millis(until_ms.saturating_sub(channel_clock_ms()))).await
                } else {
                    pending().await
                }
            } => {
                let action = c.commit_channel().await.and_then(|()| c.flush());
                changed = false;
                c.publish(&state, true).await.and(action)
            }
             verified = async {
                 if let Some(check) = &mut c.decoder_check { check.await } else { pending().await }
             } => {
                 c.decoder_check = None;
                 c.record_decoder_check(verified);
                 // The player must see the evidence before the first load command.
                 c.publish(&state, true).await
             }
             resolved = async {
                 if let Some(job) = &mut c.source_loading { (&mut job.task).await } else { pending().await }
             }, if c.decoder_check.is_none() => {
                c.source_loading = None;
                changed = true;
                c.resolved(resolved.unwrap_or_else(|_| Outcome::Failed(anyhow::anyhow!("Playback preparation failed")))).await
            }
            () = async {
                if let Some(job) = &mut c.priming { job.await } else { pending().await }
            } => {
                c.priming = None;
                Ok(())
            }
            _ = tick.tick() => {
                let result = c.tick().await;
                let publish = c.publish(&state, changed || result.as_ref().is_ok_and(|changed| *changed)).await;
                changed = false;
                result.map(|_| ()).and(publish)
            }
        };
        if c.interacted_at != interacted_at {
            c.request_prime();
        }
        if let Err(error) = result {
            c.message = media::diagnostic(&error);
            changed = true;
        }
    }
    let saved = if c.dirty_lib {
        c.flush()
    } else {
        c.checkpoint()
    };
    let photos_saved = c.options.photos.flush_resume().await;
    let cache = c.cache.clone();
    drop(c);
    drop(player_events);
    let (stopped, player) = tokio::join!(cache.shutdown(), &mut player_task.0);
    saved
        .and(photos_saved)
        .and(stopped)
        .and(player.context("Player shutdown failed"))
}

impl Controller {
    fn position(&self) -> f64 {
        self.player.position()
    }
    fn current(&self) -> Option<&Value> {
        self.lib.index().map(|i| &self.lib.queue[i])
    }
    fn start_offset(&self) -> f64 {
        self.current().map_or(0., |i| number(i, "start"))
    }

    fn structural(&mut self) {
        self.cache_scope = None;
        self.sync_channel_preview();
        // Queue focus is represented by a row index; a pending dwell may
        // now point at a different item even if the row is still visible.
        self.focus_prefetch_at = None;
        self.focus.clamp_queue(self.lib.queue.len());
        self.revalidate_intent();
        self.lib.revision = self.lib.revision.wrapping_add(1);
        self.dirty_lib = true;
        if let Some(job) = &self.prefetch
            && self
                .order
                .next_item(&self.lib, true)
                .is_none_or(|item| !job.matches(item) || !self.prefetchable(item))
        {
            self.prefetch = None;
        }
        self.prefetch_attempted = self.prefetch.is_some();
    }
    fn flush(&mut self) -> Result<()> {
        if self.dirty_lib {
            self.store
                .save(&self.lib, self.position())
                .context("Could not save library state")?;
            self.dirty_lib = false;
            self.checkpoint_at = Instant::now();
        }
        Ok(())
    }
    fn checkpoint(&mut self) -> Result<()> {
        // A pending save commits the selection and its position together.
        // Never attach the new position to a different clip still on disk.
        if self.dirty_lib {
            return Ok(());
        }
        self.store
            .checkpoint(self.position())
            .context("Could not save playback position")?;
        self.checkpoint_at = Instant::now();
        Ok(())
    }

    async fn send(&mut self, command: impl Into<player::Control>) -> Result<()> {
        let control = command.into();
        if let Some(audio) = &self.soundtrack.audio {
            match &control {
                player::Control::View { .. } | player::Control::Photo(_) => (),
                player::Control::Command { value, .. } if value["op"] == "volume" => {
                    soundtrack::deliver(audio, value.clone().into()).await?;
                }
                _ => return soundtrack::deliver(audio, control).await,
            }
        }
        soundtrack::deliver(&self.controls, control).await
    }

    fn note_interaction(&mut self, now: Instant) {
        self.interacted_at = now;
        self.tv_power.reset_idle();
    }

    fn tv_dimmed(&self) -> bool {
        let dim = self.lib.settings["dim_seconds"].as_u64().unwrap_or(300);
        self.channel.is_none()
            && dim > 0
            && self.interacted_at.elapsed() >= Duration::from_secs(dim)
    }

    fn passive(&mut self, phase: Phase, status: Status, position: f64) {
        self.phase = phase;
        if phase == Phase::Resolving {
            // Race the extractor, not the first audible frame. A lookup needs
            // only the video ID; validate its ranges once the duration is known.
            self.request_segments();
        }
        let duration = self
            .current()
            .filter(|item| !live_playback(item))
            .map_or(0., |item| number(item, "duration"));
        self.skips
            .set_duration(duration, &self.lib.settings["categories"]);
        self.focus.clamp_scenes(0);
        self.player = PlaybackReport::passive(
            status,
            position,
            duration,
            self.lib.settings["volume"].as_number().cloned(),
        );
    }

    fn invalidate_load(&mut self) {
        self.cancel_channel_preview();
        self.focus_prefetch_at = None;
        self.generation = self.generation.wrapping_add(1);
        self.tracks.invalidate();
        if matches!(self.focus, Focus::Qr | Focus::Pairing) {
            self.focus = Focus::default();
        }
        self.snapshots = snapshots::Snapshots::default();
        self.source_loading = None;
        self.seek = None;
        self.samples = None;
        self.overload_for = 0.;
    }

    async fn retire_player(&mut self, keep_picture: bool) -> Result<()> {
        let (op, next) = match &self.player_media {
            PlayerMedia::Active { video: true, .. } if keep_picture => {
                ("transition", PlayerMedia::Transition)
            }
            PlayerMedia::Active { .. } => ("stop", PlayerMedia::Idle),
            PlayerMedia::Transition if !keep_picture => ("stop", PlayerMedia::Idle),
            PlayerMedia::Transition | PlayerMedia::Idle => return Ok(()),
        };
        self.send(json!({"op":op})).await?;
        // Release the outgoing lease only after queuing retirement. A same-ID
        // replacement must be able to acquire it while the picture is held.
        self.player_media = next;
        Ok(())
    }

    async fn unload(&mut self) -> Result<()> {
        self.invalidate_load();
        self.retire_player(false).await
    }

    async fn select_none(&mut self) -> Result<()> {
        self.unload().await?;
        self.lib.current = None;
        self.lib.active_playback_mut().current = None;
        self.message.clear();
        self.dirty_lib = true;
        self.paused = true;
        self.reset_session();
        self.passive(Phase::Selected, Status::Idle, 0.);
        Ok(())
    }

    fn reset_session(&mut self) {
        self.cancel_channel_preview();
        self.set_wake(None);
        self.tracks = tracks::Tracks::default();
        self.quality_heights.clear();
        self.tier = Tier::Default;
        self.refreshed = false;
        self.usage_time = 0.;
        self.accounted = false;
        self.counted_play = false;
        self.reset_segments();
        self.cancel_prefetch();
        // A web edit or EOF can change the playing clip while the TV browses lists.
        if !matches!(self.focus, Focus::Playlists(_)) {
            self.focus = Focus::default();
        }
        self.fallback_at = Instant::now();
    }

    async fn select(&mut self, key: String, position: Option<f64>, paused: bool) -> Result<()> {
        // A stale request must not alter the outgoing clip or its repeat budget.
        let index = self
            .lib
            .queue
            .iter()
            .position(|i| i["key"] == key)
            .context("Queue entry not found")?;
        if self.lib.current.is_some() && self.lib.current.as_deref() != Some(&key) {
            self.remember_position();
            let state = self.lib.active_playback_mut();
            if state.repeat == "one" {
                state.repeats = 0;
            }
        }
        let item = &self.lib.queue[index];
        let position = if live_playback(item) {
            0.
        } else {
            position.unwrap_or_else(|| resume(item))
        };
        if self.direct_video.as_deref() != Some(&key) {
            self.direct_video = None;
        }
        let reuse_loading = self.phase == Phase::Resolving
            && youtube(item)
            && self.tracks.audio.is_empty()
            && self.tier == Tier::Default
            && !self.refreshed
            && !media::unavailable(item)
            && self
                .current()
                .is_some_and(|current| current["id"] == item["id"]);
        let mut prefetch = if youtube(item) && !live_playback(item) && !media::unavailable(item) {
            Prefetch::take_for(&mut self.prefetch, item).or_else(|| {
                intent::Intent::take_for(&mut self.preview_job, &self.lib.active_playlist, item)
            })
        } else {
            None
        };
        self.disarm_import_autoplay();
        self.reset_session();
        self.segment_job = prefetch
            .as_mut()
            .and_then(|job| job.segments.take())
            .filter(sponsor::Lookup::fresh);
        self.lib.active_playback_mut().current = Some(key.clone());
        self.lib.current = Some(key);
        self.dirty_lib = true;
        self.paused = paused;
        self.message.clear();
        if reuse_loading {
            self.passive(
                Phase::Resolving,
                if paused {
                    Status::Paused
                } else {
                    Status::Loading
                },
                position,
            );
            Ok(())
        } else {
            self.begin(position, false, prefetch).await
        }
    }

    fn input(&mut self, item: Value, tier: Tier) -> media::Input {
        let id = text(&item, "id");
        let lock = media::pin_lock(&mut self.pin_locks, id);
        let settings = self.playback_settings(&item, tier);
        media::Input {
            photos: self.options.photos.clone(),
            cache: self.cache.clone(),
            resolver: self.resolver.clone(),
            lock,
            tool: self.tool.clone(),
            local: self.local.clone(),
            item,
            settings,
            device: self.device.clone(),
        }
    }

    // Overlap the first decode check with stream resolution. A local sample
    // uses existing evidence rather than running a smoke test before we know
    // whether the file even has H.264 video.
    fn prepare_decoder(&mut self) {
        if self.tier == Tier::Audio
            || self.current().is_some_and(|item| item["local"] == true)
            || self.lib.settings["hwdec"] != true
            || !source::VideoPolicy::requested(&self.lib.settings, &self.device)
            || self.device["h264_verified"].is_boolean()
            || !hardware::needs_h264_check(&self.device)
        {
            self.decoder_check = None;
        } else if self.decoder_check.is_none() {
            let device = self.device.clone();
            self.decoder_check = Some(Box::pin(
                async move { hardware::verify_h264(&device).await },
            ));
        }
    }

    fn record_decoder_check(&mut self, verified: bool) {
        self.device["h264_verified"] = json!(verified);
        if verified && self.device["tested"] != true {
            self.device["reason"] = json!(
                "H.264 hardware decoding verified. Playback quality is estimated until the display and audio test runs."
            );
        }
    }

    fn can_play_audio(&self) -> bool {
        self.device["audio"]
            .as_array()
            .is_none_or(|devices| !devices.is_empty())
            || self.lib.settings["audio_device"] != "auto"
            || env::var_os("LINEUP_NULL_AUDIO").is_some_and(|s| s == "1")
    }

    async fn begin(
        &mut self,
        position: f64,
        fresh: bool,
        prefetch: Option<Prefetch>,
    ) -> Result<()> {
        let start = if fresh {
            media::Start::Refresh
        } else {
            media::Start::Normal
        };
        self.begin_with(position, start, prefetch).await
    }

    async fn begin_with(
        &mut self,
        position: f64,
        start: media::Start,
        prefetch: Option<Prefetch>,
    ) -> Result<()> {
        let item = self.current().context("No queue entry selected")?.clone();
        let refresh_view = self.stop_benchmark().await?;
        self.invalidate_load();
        self.cancel_prefetch();
        let no_audio = !self.can_play_audio();
        let position = if live_playback(&item) {
            self.fallback_at = Instant::now();
            0.
        } else {
            position
        };
        if self.soundtrack.using_display_audio() {
            // Queue transport may change while a family video has the speakers.
            // Resume the selected entry at its new position when the clip ends.
            self.passive(Phase::Resolving, Status::Paused, position);
            return Ok(());
        }
        let keep_picture = !live_playback(&item)
            && (!no_audio || item["local"] == true)
            && self.wake.is_none()
            && self.tier != Tier::Audio
            && !self.soundtrack.active
            && (immich(&item) || source::VideoPolicy::requested(&self.lib.settings, &self.device));
        let status = if self.paused {
            Status::Paused
        } else {
            Status::Loading
        };
        if no_audio && youtube(&item) {
            self.passive(Phase::WaitingAudio, status, position);
            self.message =
                "Choose an audio output; playback will resume when an output is available".into();
        } else {
            self.passive(Phase::Resolving, status, position);
            let mut input = self.input(item, self.tier);
            self.tracks.apply_audio(&mut input.settings);
            if youtube(&input.item) {
                self.priming = None;
            }
            self.prepare_decoder();
            self.source_loading = Some(Work::spawn(input, start, prefetch, self.generation));
        }
        // Preparation can run while the outgoing player command is queued.
        let result = async {
            self.retire_player(keep_picture).await?;
            if refresh_view {
                self.send_view(None).await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            self.source_loading = None;
            self.paused = true;
            self.passive(Phase::Selected, Status::Paused, position);
        }
        result
    }

    async fn resolved(&mut self, result: Outcome) -> Result<()> {
        if self.phase != Phase::Resolving {
            return Ok(());
        }
        let mut loaded = match result {
            Outcome::NeedTools => {
                self.phase = Phase::WaitingTools;
                self.message = "Preparing YouTube playback; the queue is saved".into();
                return self.retire_player(false).await;
            }
            Outcome::Failed(error) => {
                if !self.tracks.audio.is_empty() && !source::terminal_extraction(&error) {
                    return self.restore_default_audio().await;
                }
                self.fail(media::diagnostic(&error)).await?;
                return Ok(());
            }
            Outcome::Ready(result) => result,
        };
        let cached = loaded.cache_status == "cached";
        let index = self.lib.index().context("No queue entry selected")?;
        let mut became_vod = false;
        if loaded.media["item"].is_object() {
            let item = &mut self.lib.queue[index];
            let was_unavailable = media::unavailable(item);
            let was_live = live_playback(item);
            queue::copy_metadata(item, &loaded.media["item"]);
            let is_live = live_playback(item);
            became_vod = was_live && !is_live;
            if was_unavailable != media::unavailable(item) || was_live != is_live {
                self.cache_scope = None;
            }
            self.dirty_lib = true;
        }
        let streaming = live_playback(&self.lib.queue[index]);
        if streaming {
            self.reset_segments();
        } else if became_vod {
            self.request_segments();
        }
        if loaded.media["live"] == true {
            self.tracks = tracks::Tracks::default();
        }
        let item = &self.lib.queue[index];
        let duration = if streaming {
            0.
        } else {
            number(item, "duration")
        };
        let position = if streaming {
            0.
        } else if duration > 0. {
            self.position().min(duration)
        } else {
            self.position()
        };
        self.skips
            .set_duration(duration, &self.lib.settings["categories"]);
        let position = if self.paused {
            position
        } else {
            self.skips.start_position(position)
        };
        let settings = self.playback_settings(item, self.tier);
        if loaded.bypass {
            self.message = "Cache unavailable; streaming directly".into();
        } else if loaded.media["video"].is_null()
            && settings["mode"] != "audio"
            && item["local"] != true
            && self.message.is_empty()
        {
            self.message = if cached {
                "Video unavailable; playing cached audio"
            } else {
                "No compatible video format; playing audio"
            }
            .into();
        }
        self.quality_heights.clear();
        if youtube(item) && !streaming && !loaded.media["video"].is_null() {
            if let Some(heights) = loaded.media["video_heights"].as_array() {
                self.quality_heights
                    .extend(heights.iter().filter_map(Value::as_u64));
            }
            if let Some(height @ 1..=8640) = loaded.media["video"]["height"].as_u64() {
                self.quality_heights.insert(height);
            }
            let mut quality_settings = self.playback_settings(item, Tier::Default);
            self.tracks.apply_audio(&mut quality_settings);
            if let Some(policy) = source::VideoPolicy::uncapped(&quality_settings, &self.device) {
                self.resolver.recent_video_heights(
                    text(item, "id"),
                    &quality_settings,
                    &policy,
                    &mut self.quality_heights,
                );
            }
        }
        self.tracks.prepare(&mut loaded.media);
        let mut command = match media::load_command(
            &mut loaded,
            self.generation,
            item,
            position,
            self.paused,
            settings,
        ) {
            Ok(command) => command,
            Err(error) => {
                self.fail(media::diagnostic(&error)).await?;
                return Ok(());
            }
        };
        let from_youtube = youtube(item);
        let video = !command["video"].is_null();
        if hardware::h264_degraded(&self.device)
            && source::h264_codec(text(&command, "video_codec"))
        {
            command["settings"]["hwdec"] = json!(false);
        }
        let v4l2_candidate = hardware::bcm2835_h264_candidate(&self.device, &command);
        self.player.set_position(position);
        self.player.set_duration(duration);
        self.player.set_cache_status(loaded.cache_status);
        let control = player::Control::Command {
            value: command,
            startup: loaded.startup.take(),
        };
        let sent = async {
            if !video {
                self.retire_player(false).await?;
            }
            self.send(control).await
        }
        .await;
        if let Err(error) = sent {
            return self.fail(media::diagnostic(&error)).await;
        }
        self.clamp_quality_focus();
        self.phase = Phase::Loaded;
        self.player_media = PlayerMedia::Active {
            video,
            v4l2_candidate,
            replacing: self.player_media.transitioning(),
            pin: loaded.pin,
            _relay: loaded.relay,
        };
        if cached {
            self.prime_requested = None;
        } else if from_youtube && !self.resolver.prime_ready() {
            self.prime_requested = Some(Instant::now());
        }
        Ok(())
    }

    async fn source_rejected(&mut self) -> Result<()> {
        if self.refreshed {
            if !self.tracks.audio.is_empty() {
                return self.restore_default_audio().await;
            }
            return self
                .fail("YouTube rejected the refreshed media stream".into())
                .await;
        }
        let position = self
            .seek
            .as_ref()
            .map_or_else(|| self.position(), |s| s.target);
        self.refreshed = true;
        self.begin(position, true, None).await
    }

    async fn restore_default_audio(&mut self) -> Result<()> {
        self.tracks.restore_default_audio();
        self.tracks.error =
            "That audio track could not be played. Resuming with default audio.".into();
        self.refreshed = false;
        self.begin(self.position(), false, None).await
    }

    async fn fail(&mut self, message: String) -> Result<()> {
        self.set_wake(None);
        let position = self.position();
        self.unload().await?;
        self.cancel_prefetch();
        self.phase = Phase::Failed;
        self.player.set_status(Status::Error);
        self.player.set_position(position);
        self.paused = true;
        self.message = if self.current().is_some_and(live_playback) {
            format!("{message} · Press Play to reconnect.")
        } else {
            format!("{message} · Press Play to retry from this position.")
        };
        self.checkpoint()
    }

    async fn stop(&mut self) -> Result<()> {
        // Keep the reported clock (including an in-flight seek), not the
        // position of the player after unloading it. Live sources reconnect.
        let position = if self.current().is_some_and(|item| !live_playback(item)) {
            self.position()
        } else {
            0.
        };
        self.disarm_import_autoplay();
        self.unload().await?;
        self.message.clear();
        self.reset_session();
        self.paused = true;
        self.passive(Phase::Selected, Status::Idle, position);
        if let Some(playback) = self.lib.playback.get_mut(&self.lib.active_playlist)
            && playback.repeats != 0
        {
            playback.repeats = 0;
            self.dirty_lib = true;
        }
        self.remember_position();
        self.checkpoint()
    }

    async fn play(&mut self, command: &Value) -> Result<()> {
        let restart = command["restart"] == true;
        if let Some(key) = command["key"]
            .as_str()
            .filter(|key| self.lib.current.as_deref() != Some(*key))
        {
            return self.select(key.into(), restart.then_some(0.), false).await;
        }
        if self.lib.current.is_none() {
            let key = self
                .order
                .next(&self.lib, false)
                .map(str::to_owned)
                .context("Queue has no playable entries")?;
            return self.select(key, restart.then_some(0.), false).await;
        }
        self.set_wake(None);
        if restart && self.current().is_some_and(live_playback) {
            self.paused = false;
            self.message.clear();
            return self.begin(0., true, None).await;
        }
        if restart {
            self.seek_to(0., true).await?;
            self.counted_play = false;
            let state = self.lib.active_playback_mut();
            if state.repeat == "one" {
                state.repeats = 0;
            }
        }
        if self.phase.wants_media() {
            return self.set_paused(false).await;
        }
        let position = self.position();
        if self.phase == Phase::Failed {
            self.refreshed = false;
            self.message.clear();
        }
        self.paused = false;
        let prefetch = self.lib.index().and_then(|index| {
            let item = &self.lib.queue[index];
            if youtube(item) && !live_playback(item) && !media::unavailable(item) {
                intent::Intent::take_for(&mut self.preview_job, &self.lib.active_playlist, item)
            } else {
                None
            }
        });
        self.begin(position, false, prefetch).await
    }

    async fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.phase == Phase::Snapshots {
            return self.pause_snapshots(paused).await;
        }
        // Resume by opening a new connection. Neither a paused demuxer nor
        // the HTTP relay may supply stale frames after a long pause.
        if !paused && self.paused && self.current().is_some_and(live_playback) {
            self.paused = false;
            self.message.clear();
            return self.begin(0., true, None).await;
        }
        if self.phase == Phase::Loaded {
            self.send(json!({"op":"pause", "paused":paused})).await?;
        }
        if !paused
            && self.paused
            && let Some(seek) = &mut self.seek
        {
            seek.resume();
        }
        self.paused = paused;
        if self.phase.wants_media() {
            self.player.set_status(if paused {
                Status::Paused
            } else {
                Status::Loading
            });
        }
        if paused {
            self.samples = None;
            self.remember_position();
            self.checkpoint()?;
        }
        Ok(())
    }

    async fn seek_to(&mut self, position: f64, manual: bool) -> Result<()> {
        ensure!(self.current().is_some(), "No queue entry selected");
        ensure!(
            !self.current().is_some_and(live_playback),
            "Live streams have no seek history"
        );
        ensure!(
            position.is_finite() && position >= 0.,
            "Invalid seek position"
        );
        let duration = self.player.duration();
        let target = position.min(if duration > 0. { duration } else { f64::MAX });
        if manual {
            self.skips.manual_seek(target);
        }
        if self.phase == Phase::Loaded {
            self.send(json!({"op":"seek","position":target,"generation":self.generation}))
                .await?;
            self.seek = Some(PendingSeek::new(target));
            self.player.mark_seeking();
            self.player.set_status(if self.paused {
                Status::Paused
            } else {
                Status::Buffering
            });
        }
        self.samples = None;
        self.player.set_position(target);
        if manual {
            self.remember_position();
            self.checkpoint()?;
        }
        Ok(())
    }

    async fn command(&mut self, command: &Value) -> Result<Value> {
        self.command_with_play_wake(command, true).await
    }

    async fn command_with_play_wake(&mut self, command: &Value, wake_play: bool) -> Result<Value> {
        // Remote navigation registers the press even when it only moves focus.
        if command["op"] != "remote" && is_user_operation(command) {
            self.note_interaction(Instant::now());
        }
        let mut action = if command["op"] == "set_mute" {
            let muted = self.lib.settings["volume"] == 0;
            if muted == (command["muted"] == true) {
                return Ok(json!({}));
            }
            Some(
                json!({"op":"settings","patch":{"volume":if muted { self.last_volume } else { 0 }}}),
            )
        } else if command["op"] == "remote" {
            let Some(selected) = self.remote_action(text(command, "key")) else {
                return Ok(json!({}));
            };
            Some(selected)
        } else {
            None
        };
        if let Some(resolved) = action.as_mut() {
            resolved["_client"] = command["_client"].clone();
        }
        let command = action.as_ref().unwrap_or(command);
        // Check in the player loop, not against a potentially stale HTTP snapshot.
        if command["op"] == "seek"
            && let Some(key) = command["key"].as_str()
        {
            ensure!(
                self.lib.current.as_deref() == Some(key),
                "The current clip changed. Seek again on the new clip."
            );
        }
        if command["op"] == "playlist_delete"
            && text(command, "key") == self.lib.active_playlist
            && self.soundtrack.has_playlist()
        {
            // Capture the real playlist selection, not the temporary music.
            self.stop_slides().await?;
        }
        if matches!(
            text(command, "op"),
            "remove" | "remove_many" | "clear" | "playlist_delete"
        ) || command["move"] == true
            || command["replace"] == true
        {
            // Capture the last live offset before an edit can detach this clip.
            self.remember_position();
        }
        let before = self.recordable(command);
        let mut result = self.execute(command, wake_play).await?;
        if let Some(token) = self.finish_history(before, text(command, "_client"), &result) {
            result["undo_token"] = json!(token);
        }
        if let Some(mut action) = action {
            action.as_object_mut().unwrap().remove("_client");
            result["resolved_action"] = action;
        }
        Ok(result)
    }

    // Switching playlists swaps their clip storage without changing entry keys.
    fn stream_details(&self, key: &str) -> Result<Value> {
        let item = self
            .lib
            .all_items()
            .find(|i| i["key"] == key && live(i))
            .context("Live stream not found")?;
        Ok(
            json!({"name":item["title"],"url":item["stream_url"],"still_seconds":crate::live::still_seconds(item)}),
        )
    }

    async fn edit_stream(&mut self, key: &str, details: &Value) -> Result<()> {
        let url = crate::live::parse(text(details, "url"))?
            .context("Enter an HTTP, HTTPS, RTSP or HTSP stream address")?;
        let title = crate::live::title(&url, text(details, "name"))?;
        let item = self
            .lib
            .matching_items_mut(|i| i["key"] == key && live(i))
            .next()
            .context("Live stream not found")?;
        let changed_source = item["stream_url"] != url.as_str();
        let current_interval = crate::live::still_seconds(item);
        let interval = details["still_seconds"]
            .as_u64()
            .unwrap_or(current_interval);
        crate::live::validate_still_seconds(interval)?;
        if !changed_source && item["title"] == title && interval == current_interval {
            return Ok(());
        }
        item["title"] = Value::String(title);
        item["still_seconds"] = json!(interval);
        if changed_source {
            item["channel"] = Value::String(url.scheme().to_ascii_uppercase());
            item["stream_url"] = Value::String(url.into());
        }
        self.structural();
        if self
            .channel
            .as_ref()
            .is_some_and(|preview| preview.key == key)
        {
            self.cancel_channel_preview();
        }
        if changed_source && self.lib.current.as_deref() == Some(key) {
            if self.phase.wants_media() && !self.paused {
                self.message.clear();
                self.begin(0., true, None).await?;
            } else if self.phase != Phase::Selected {
                // Don't retain a paused picture or a snapshot of the old source.
                self.stop().await?;
            }
        } else if self.phase == Phase::Snapshots && self.lib.current.as_deref() == Some(key) {
            self.schedule_snapshots();
        }
        Ok(())
    }

    async fn execute(&mut self, command: &Value, wake_play: bool) -> Result<Value> {
        let op = text(command, "op");
        if matches!(
            op,
            "play"
                | "pause"
                | "toggle"
                | "next"
                | "previous"
                | "stop"
                | "seek"
                | "undo_skip"
                | "audio_track"
                | "subtitle"
                | "stream_refresh"
                | "playlist_play"
                | "photo"
                | "photo_start"
                | "undo"
                | "redo"
        ) {
            self.cancel_channel_preview();
        }
        match op {
            "export" => {
                let format = text(command, "format");
                ensure!(
                    matches!(format, "json" | "m3u"),
                    "Choose json or m3u export"
                );
                return Ok(Value::String(
                    self.lib.export(text(command, "key"), format == "m3u")?,
                ));
            }
            "saved_cameras" => return Ok(crate::live::saved_cameras(&self.lib)),
            "stream_details" => return self.stream_details(text(command, "key")),
            "stream_edit" => self.edit_stream(text(command, "key"), command).await?,
            "stream_refresh" => self.refresh_snapshot()?,
            "import" => return self.import_playlist(command),
            "photos_status" => {}
            "photos_changed" => {
                if command["epoch"].as_u64() == Some(self.options.photos.epoch()) {
                    self.stop_slides().await?;
                    self.immich_changed().await?;
                }
            }
            "photo_start" | "immich_video" => {
                ensure!(
                    command["epoch"].as_u64() == Some(self.options.photos.epoch()),
                    "Immich access changed. Reopen Photos."
                );
                if op == "immich_video" {
                    if command["enqueue"] != true && text(command, "playlist").is_empty() {
                        self.stop_slides().await?;
                    }
                    return self.immich_video(command).await;
                }
                self.start_slides(command).await?;
            }
            "photo" => self.slides_command(command).await?,
            "preview" => {
                let preview = self.preview(command)?;
                // Legacy clients may still send an explicit Play-now hint
                // together with their metadata request.
                if command["target"] == "now"
                    && preview["item"].is_object()
                    && youtube(&preview["item"])
                {
                    self.focus_prefetch_at = None;
                    self.prepare_intent(
                        self.lib.active_playlist.clone(),
                        Some((intent::Target::Paste, preview["item"].clone())),
                    );
                }
                return Ok(preview);
            }
            "preload" => self.preload(command)?,
            "prime" => self.request_prime(),
            "tv_power" => self.tv_power_command(text(command, "action")).await?,
            "add" | "playlist_import" => return self.add(command).await,
            "cancel_import" => self.cancel_import(text(command, "key"))?,
            "pause" => {
                self.set_wake(None);
                self.set_paused(true).await?;
            }
            "toggle" if self.phase.wants_media() && !self.paused => self.set_paused(true).await?,
            "play" | "toggle" if wake_play => self.play_intentionally(command).await?,
            "play" | "toggle" => self.play(command).await?,
            "next" => {
                let source = if command["_osd_wrap"] == true {
                    NextSource::Osd
                } else {
                    NextSource::Manual
                };
                self.next(source).await?
            }
            "previous" => {
                if let Some(key) = self.order.previous(&self.lib, command["_osd_wrap"] == true) {
                    self.select(key, None, false).await?;
                }
            }
            "stop" => self.stop().await?,
            "seek" => {
                self.seek_to(
                    command["position"]
                        .as_f64()
                        .context("Invalid seek position")?,
                    true,
                )
                .await?
            }
            "undo_skip" => {
                let target = self
                    .skips
                    .undo()
                    .context("There is no SponsorBlock skip to undo")?;
                self.seek_to(target, false).await?;
            }
            "tracks" | "audio_track" | "subtitle" => self.track_command(command).await?,
            "settings" => self.settings(&command["patch"]).await?,
            "remove" | "remove_many" | "copy" | "move" | "playlist_create" | "playlist_rename"
            | "playlist_delete" | "playlist_duplicate" | "playlist_enqueue" => {
                return self.edit_list(command).await;
            }
            "clear" => self.clear_queue(text(command, "playlist")).await?,
            "reset_position" => self.reset_position(command)?,
            "playlist_play" | "shuffle" | "playlist_options" | "reset_plays" => {
                return self.playlist_command(command).await;
            }
            "undo" | "redo" => self.apply_history(command).await?,
            "clear_cache" => {
                self.cancel_prefetch();
                self.options.photos.clear_offline().await?;
                self.cache.clear().await?;
                self.cache_report_generation = self.cache_report_generation.wrapping_add(1);
                self.cache_coverage.replace(CoverageMap::new());
                self.cache_downloads.replace(DownloadMap::new());
                self.stats = self.cache.stats().await;
            }
            "probe" => self.probe(),
            "benchmark" => self.start_benchmark(false).await?,
            "cancel_benchmark" => self.cancel_benchmark().await?,
            _ => bail!("Unknown command"),
        }
        Ok(json!({}))
    }

    async fn settings(&mut self, patch: &Value) -> Result<()> {
        let old = self.lib.settings.clone();
        self.lib.configure(patch)?;
        // A video attempt may have fallen back to audio without changing the saved preference.
        let retry_video = patch["mode"] == "video" && self.tracks.audio_screen();
        let cleared_override = patch["mode"].is_string() && self.direct_video.take().is_some();
        if self.lib.settings == old && !retry_video && !cleared_override {
            return Ok(());
        }
        self.dirty_lib = true;
        let changed_categories = old["categories"] != self.lib.settings["categories"];
        if changed_categories {
            self.skips.configure(&self.lib.settings["categories"]);
        }
        let audio_changed = old["audio_preferences"] != self.lib.settings["audio_preferences"];
        let fps_changed = old["prefer_fps"] != self.lib.settings["prefer_fps"];
        let captions_changed = ["subtitle_preferences", "subtitles_enabled"]
            .into_iter()
            .any(|key| old[key] != self.lib.settings[key]);
        if audio_changed {
            self.tracks.reset_audio();
        }
        let changed_cache_policy = ["mode", "max_height", "hwdec"]
            .into_iter()
            .any(|key| old[key] != self.lib.settings[key]);
        let budget = cache_budget(&self.lib.settings);
        let changed_budget = cache_budget(&old) != budget;
        if changed_budget {
            self.cache.configure(budget.0, budget.1).await;
        }
        if changed_budget || changed_cache_policy || audio_changed {
            self.refresh_cache().await;
        }
        if old["volume"] != self.lib.settings["volume"] {
            let volume = self.lib.settings["volume"].as_u64().unwrap_or(55);
            if volume > 0 {
                self.last_volume = volume;
            }
            self.player.set_volume(volume);
            self.send(json!({"op":"volume","volume":volume})).await?;
        }
        let height_changed = old["max_height"] != self.lib.settings["max_height"];
        let reselect_quality = (fps_changed || height_changed)
            && self.current().is_some_and(youtube)
            && !self.soundtrack.active
            && source::VideoPolicy::requested(&self.lib.settings, &self.device);
        let changed_source = cleared_override
            || retry_video
            || changed_cache_policy
            || reselect_quality
            || (audio_changed && self.current().is_some_and(youtube))
            || old["scenes"] != self.lib.settings["scenes"];
        let changed_output = old["audio_device"] != self.lib.settings["audio_device"];
        if changed_output {
            self.sync_soundtrack_output().await?;
        }
        let reload = changed_source || changed_output;
        if reload {
            self.cancel_channel_preview();
        }
        if reload || changed_budget || audio_changed || fps_changed {
            self.cancel_prefetch();
        }
        if changed_source {
            self.tier = Tier::Default;
            self.refreshed = false;
            self.fallback_at = Instant::now();
        }
        if self.phase.wants_media() && reload {
            self.message.clear();
            let start = if reselect_quality {
                media::Start::Reselect
            } else {
                media::Start::Normal
            };
            self.begin_with(self.position(), start, None).await?;
        } else if changed_categories {
            self.maybe_prefetch();
            self.schedule_skip().await?;
        }
        if captions_changed {
            self.subtitle_settings_changed().await?;
        }
        Ok(())
    }

    fn reset_segments(&mut self) {
        self.segment_job = None;
        self.segment_requested = false;
        self.skips = Skips::default();
    }

    fn install_segments(&mut self, id: String, items: Vec<source::SponsorSegment>) {
        self.segment_requested = true;
        let items = self.recent_segments.remember(id, items);
        self.skips.replace(items, &self.lib.settings["categories"]);
    }

    fn request_segments(&mut self) {
        if self.segment_requested {
            return;
        }
        // Harvest a completed prediction before even a local cache hit can
        // send loadfile. An unfinished one continues racing active resolution.
        if let Some(job) = &mut self.segment_job {
            let Some(result) = job.finish().now_or_never() else {
                self.segment_requested = true;
                return;
            };
            self.segment_job = None;
            if let Some((id, items)) = result {
                self.install_segments(id, items);
                return;
            }
        }
        let Some(item) = self.current().filter(|i| youtube(i) && !live_playback(i)) else {
            return;
        };
        let id = text(item, "id");
        if let Some(items) = self.recent_segments.get(id) {
            self.skips.replace(items, &self.lib.settings["categories"]);
        } else {
            self.segment_job = Some(sponsor::Lookup::spawn(id));
        }
        self.segment_requested = true;
    }

    async fn schedule_skip(&mut self) -> Result<()> {
        if self.phase == Phase::Loaded
            && !self.paused
            && self.player.status() == Some(Status::Playing)
            && self.seek.is_none()
            && !self.current().is_some_and(live_playback)
        {
            match self.skips.next_skip(self.position()) {
                Some(Skip::End) => self.finish_playback(true).await?,
                Some(Skip::Seek(target)) => self.seek_to(target, false).await?,
                None => (),
            }
        }
        Ok(())
    }

    async fn played(&mut self) {
        if self.accounted {
            return;
        }
        self.accounted = true;
        if let Some(id) = self
            .current()
            .filter(|i| youtube(i))
            .map(|item| text(item, "id").to_owned())
        {
            self.cache.played(&id).await;
        }
    }

    async fn finish_playback(&mut self, terminal_skip: bool) -> Result<()> {
        if crate::startup::enabled() {
            eprintln!(
                "lineup_profile transition generation={} terminal_skip={terminal_skip} predicted={}",
                self.generation,
                self.prefetch.is_some()
            );
        }
        let duration = self.player.duration();
        if duration > 0.
            && duration <= 30.
            && self.start_offset() <= 1.
            && self.usage_time >= duration.min(1.) * 0.9
        {
            self.played().await;
        }
        // Signal EOF before advancing drops the current stream lease. Usage
        // accounting alone can't distinguish an ended clip from manual Next.
        if let Some(item) = self.current().filter(|item| youtube(item)) {
            self.cache.finished(text(item, "id"));
        }
        // An EOF already queued when the user paused during standby must not
        // advance playback even after that pause cleared the TV wake intent.
        if self.paused || self.wake.is_some() {
            self.park_output().await
        } else {
            self.next(NextSource::Eof).await
        }
    }

    async fn player_event(&mut self, mut event: Value) -> Result<()> {
        if event["event"] == "output_released" {
            if event["token"].as_u64() == Some(self.benchmark_token)
                && let Some(release) = self.benchmark_release.take()
            {
                let _ = release.send(());
            }
            return Ok(());
        }
        if event["generation"]
            .as_u64()
            .is_some_and(|generation| generation >= soundtrack::VIDEO_GENERATION)
        {
            self.photo_video_event(&event);
            return Ok(());
        }
        if event["generation"].as_u64() != Some(self.generation) {
            return Ok(());
        }
        if self.phase == Phase::Snapshots {
            self.snapshot_audio_event(&mut event);
            return Ok(());
        }
        if self.phase != Phase::Loaded {
            if self.generation == 0 && event["event"] == "error" {
                self.message = media::diagnostic(&anyhow::anyhow!("{}", text(&event, "error")));
            }
            return Ok(());
        }
        match text(&event, "event") {
            "seek_recovery" => {
                // A stateful decoder can get stuck tearing down even with the
                // transport paused. Let the player hand off the output once,
                // without the progress watchdog restarting its recovery.
                if let Some(seek) = &mut self.seek
                    && !seek.reopened
                    && event["position"].as_f64() == Some(seek.target)
                {
                    seek.reopened = true;
                    seek.resume();
                }
            }
            "loaded" => self.tracks_loaded().await?,
            "subtitle" => self.caption_acknowledged(&event).await?,
            "state" => {
                let mut next = PlaybackReport::from_mpv(event["player"].take());
                let streaming = self.current().is_some_and(live_playback);
                if streaming {
                    // HLS windows and camera timestamps are not VOD timelines.
                    next.clear_live_clock();
                }
                // file-loaded can precede presentation; wait for the startup gate.
                if let PlayerMedia::Active { replacing, .. } = &mut self.player_media
                    && matches!(
                        next.status(),
                        Some(Status::Playing | Status::Paused | Status::Buffering)
                    )
                {
                    *replacing = false;
                }
                let now = Instant::now();
                let duration = next.duration();
                let position = next.position();
                let dropped = next.dropped();
                if let Some(seek) = &mut self.seek {
                    let synced = !self.paused
                        && next.status() == Some(Status::Playing)
                        && !next.seeking()
                        && next.avsync().abs() < 0.5;
                    if seek.advancing(now, position, synced) {
                        self.seek = None;
                    } else {
                        // Do not mistake stale external audio for decoder overload,
                        // or persist the old timestamp while the seek is in flight.
                        next.set_position(seek.target);
                        next.mark_seeking();
                        if !matches!(next.status(), Some(Status::Error | Status::Idle)) {
                            next.set_status(if self.paused {
                                Status::Paused
                            } else {
                                Status::Buffering
                            });
                        }
                    }
                }
                let playing = !self.paused && next.status() == Some(Status::Playing);
                if playing
                    && let PlayerMedia::Active { v4l2_candidate, .. } = &mut self.player_media
                    && *v4l2_candidate
                    && next.h264_software_playing()
                {
                    *v4l2_candidate = false;
                    hardware::mark_h264_degraded(&mut self.device);
                    self.cancel_prefetch();
                    self.refresh_cache().await;
                }
                let prior = self.samples.take();
                if playing {
                    if !self.counted_play
                        && let Some(index) = self.lib.index()
                    {
                        self.counted_play = true;
                        let item = &mut self.lib.queue[index];
                        item["plays"] =
                            json!(item["plays"].as_u64().unwrap_or_default().saturating_add(1));
                        self.dirty_lib = true;
                    }
                    if let Some((last, last_pos, last_dropped)) = prior {
                        let elapsed = now.duration_since(last).as_secs_f64();
                        let delta = position - last_pos;
                        if delta > 0. && delta <= elapsed + 0.5 {
                            self.usage_time += delta;
                            if self.usage_time >= 30. {
                                self.played().await;
                            }
                        }
                        // A temporary menu costs extra composition on software
                        // outputs. Judge sustained playback only without the menu.
                        let unhealthy = now >= self.overlay_until
                            && ((dropped - last_dropped) > (elapsed * 2.).max(1.)
                                || next.avsync().abs() > 0.16);
                        self.overload_for = if unhealthy {
                            self.overload_for + elapsed.min(1.)
                        } else {
                            (self.overload_for - elapsed).max(0.)
                        };
                    }
                    self.samples = Some((now, position, dropped));
                } else {
                    self.overload_for = 0.;
                }
                if self.paused && matches!(next.status(), Some(Status::Playing | Status::Buffering))
                {
                    next.set_status(Status::Paused);
                }
                // The following structured error event still needs the last genuine playback position.
                if matches!(next.status(), Some(Status::Error | Status::Idle)) {
                    next.set_position(self.position());
                }
                if duration > 0. {
                    if let Some(i) = self.lib.index() {
                        if number(&self.lib.queue[i], "duration") == 0. {
                            self.lib.queue[i]["duration"] = json!(duration);
                            self.dirty_lib = true;
                        }
                    }
                }
                let camera = streaming && self.current().is_some_and(live);
                if camera && playing && self.overload_for >= 2. && next.height() > 0. {
                    const WARNING: &str = "This device cannot keep up with the live video. Choose a lower-resolution camera substream.";
                    if self.overload_for >= 7. {
                        return self.fail(WARNING.into()).await;
                    }
                    next.set_live_warning(WARNING.into());
                }
                if matches!(next.status(), Some(Status::Playing | Status::Paused)) {
                    self.track_playback_started();
                }
                self.player = next;
                self.focus.clamp_scenes(self.player.scene_count());
                self.skips
                    .set_duration(duration, &self.lib.settings["categories"]);
                if playing
                    && self.overload_for >= 3.
                    && self.fallback_at.elapsed() > Duration::from_secs(8)
                    && self.player.height() > 0.
                    && !camera
                    && self.current().is_some_and(|i| i["local"] != true)
                {
                    if self.current().is_some_and(immich) {
                        self.tier = Tier::Audio;
                        self.message = "Video overloaded. Configure H.264 transcoding in Immich; playing audio instead.".into();
                    } else {
                        self.tier = media::downgrade(self.player.height_pixels());
                        self.message = match self.tier {
                            Tier::Height(cap) => format!(
                                "Video playback is overloaded; reducing quality to {cap}p or lower"
                            ),
                            _ => "Video playback is overloaded; switching to audio".into(),
                        };
                    }
                    self.refreshed = false;
                    self.fallback_at = now;
                    return self.begin(self.position(), false, None).await;
                }
                if playing && prior.is_none() {
                    self.maybe_prefetch();
                }
                self.schedule_skip().await?;
            }
            "end" if !self.current().is_some_and(live_playback) => {
                self.finish_playback(false).await?
            }
            "error" if self.wake.is_some() || (self.tv_suspended() && self.paused) => {
                // A disconnected sink can close mpv before the DRM probe.
                self.park_output().await?;
            }
            "error" if self.current().is_some_and(live) => {
                let warning = media::diagnostic(&anyhow::anyhow!("{}", text(&event, "error")));
                if event["oversized"] == true
                    && self.device["display"] == true
                    && !self.slides.active()
                {
                    self.start_snapshots(warning).await?;
                } else {
                    self.fail(warning).await?;
                }
            }
            "error" => {
                let error = text(&event, "error");
                let local = self.current().is_some_and(|item| item["local"] == true);
                if !local
                    && !self.refreshed
                    && matches!(
                        error,
                        "mpv could not open the media (network error or expired source)"
                            | "mpv could not open the separate audio stream"
                            | "Media ended before playback completed"
                            | "mpv failed to play the media"
                    )
                {
                    self.source_rejected().await?;
                } else if !local
                    && error == "mpv could not open the video output"
                    && self.tier != Tier::Audio
                {
                    self.tier = Tier::Audio;
                    self.message = "Video output failed; switching to audio".into();
                    self.begin(self.position(), false, None).await?;
                } else if !self.tracks.audio.is_empty() {
                    self.restore_default_audio().await?;
                } else {
                    self.fail(media::diagnostic(&anyhow::anyhow!("{error}")))
                        .await?;
                }
            }
            _ => (),
        }
        Ok(())
    }

    fn discard_prime(&mut self) {
        self.prime_requested = None;
        self.priming = None;
        self.resolver.discard_prime();
    }

    fn request_prime(&mut self) {
        self.prime_requested = Some(Instant::now());
        self.maybe_prime();
    }

    fn maybe_prime(&mut self) {
        if !self.resolver.can_speculate() || (self.phase == Phase::Loaded && self.player.cached()) {
            self.prime_requested = None;
            self.priming = None;
            return;
        }
        let Some(requested) = self.prime_requested else {
            return;
        };
        if requested.elapsed() >= Duration::from_secs(120)
            || self.priming.is_some()
            || env::var_os("LINEUP_YTDLP").is_some()
            || self.resolver.prime_ready()
        {
            self.prime_requested = None;
            return;
        }
        if self.benchmark.is_some()
            || self.tv_suspended()
            || self.resolver.prime_pressured()
            || !self.can_play_audio()
            || self.wake.is_some()
            || self.source_loading.is_some()
            || self.imports.iter().any(Import::is_running)
            || self.prefetch.as_ref().is_some_and(Prefetch::is_running)
            || self
                .preview_job
                .as_ref()
                .is_some_and(|intent| intent.job.is_running())
            || (!self.benchmark_attempted
                && self.device["display"] == true
                && self.device["tested"] != true
                && !self.phase.wants_media())
            || (self.phase == Phase::Loaded
                && !self.paused
                && (self.player.status() != Some(Status::Playing) || self.usage_time < 2.))
        {
            return;
        }
        let Some(tool) = self.tool.clone() else {
            return;
        };
        self.prime_requested = None;
        let resolver = self.resolver.clone();
        self.priming = Some(Box::pin(async move {
            let _ = resolver.prime(&tool).await;
        }));
    }

    fn cancel_prefetch(&mut self) {
        self.prefetch = None;
        self.preview_job = None;
        self.prefetch_attempted = false;
        self.play_next_prefetch = None;
        self.focus_prefetch_at = None;
    }

    fn can_prefetch(&self) -> bool {
        self.resolver.can_speculate()
            && self.benchmark.is_none()
            && self.wake.is_none()
            && !self.tv_suspended()
            && !self.soundtrack.using_display_audio()
            && self.can_play_audio()
    }

    fn prefetchable(&self, item: &Value) -> bool {
        youtube(item)
            && !live_playback(item)
            && source::video_id(text(item, "id"))
            && !media::unavailable(item)
            && self
                .current()
                .is_none_or(|current| current["id"] != item["id"])
    }

    fn prefetch_queue_intent(&mut self, play_next: bool) {
        if play_next {
            // Coalesce batches into the destination the real Next command
            // will see. This is manual order, even while repeat-one is on.
            self.play_next_prefetch = self.order.next(&self.lib, false).map(str::to_owned);
        } else if matches!(self.phase, Phase::Selected | Phase::Failed)
            && let Some(item) = self.order.next_item(&self.lib, false)
        {
            self.prepare_next_intent(item.clone());
        }
    }

    fn prepare_next_intent(&mut self, item: Value) {
        let target = intent::Target::Next(text(&item, "key").to_owned());
        self.prepare_intent(self.lib.active_playlist.clone(), Some((target, item)));
    }

    fn prefetch_explicit_next(&mut self) {
        let Some(key) = &self.play_next_prefetch else {
            return;
        };
        if self.source_loading.is_some() || self.prefetch.as_ref().is_some_and(Prefetch::is_running)
        {
            return;
        }
        let item = self
            .order
            .next_item(&self.lib, false)
            .filter(|item| item["key"] == *key);
        self.play_next_prefetch = None;
        if let Some(item) = item {
            self.prepare_next_intent(item.clone());
        }
    }

    fn maybe_prefetch(&mut self) {
        if self.phase != Phase::Loaded
            || self.paused
            || self.player.status() != Some(Status::Playing)
            || self.seek.is_some()
            || (self.prefetch_attempted && self.prefetch.is_none())
            || !self.can_prefetch()
        {
            return;
        }
        let duration = self.player.duration();
        if duration <= 0. {
            return;
        }
        let remaining = self.skips.playable_remaining(self.position(), duration);
        if remaining == 0. {
            // A terminal skip will select the successor on this same event.
            // Don't launch a competing speculative lookup at the boundary.
            return;
        }
        if remaining > PREFETCH_LEAD {
            // A backwards seek or disabling skips may put EOF far away.
            self.prefetch = None;
            self.prefetch_attempted = false;
            return;
        }
        // Let the first GOP reach the TV before starting another extractor
        // on a shared-power Pi. Don't hold up short tails or an existing job.
        if self.prefetch.is_none()
            && remaining > 15.
            && self.usage_time < 1.5
            && hardware::pi3(&self.device)
            && self.player.height() > 0.
        {
            return;
        }
        if let Some(intent) = &mut self.preview_job {
            intent.job.discard_expired_prefix();
        }
        if let Some(job) = &mut self.prefetch
            && !job.needs_refresh(remaining)
        {
            // Open a second lease only in the final few seconds. Prepare the
            // exact starting fragment rather than demuxing a skipped prefix.
            if remaining <= 6.
                && self.device["drm_yu12"] == true
                && self.player.height_pixels().is_some_and(|h| h > 0)
                && !self.soundtrack.active
                && let Some(item) = self.order.next_item(&self.lib, true)
                && job.matches(item)
            {
                job.stage(
                    &mut self.pin_locks,
                    &self.cache,
                    self.generation,
                    &self.controls,
                    |lookup, resolved_duration| {
                        let position = item["resume"]
                            .as_f64()
                            .unwrap_or_else(|| number(item, "start"));
                        if position > 0. {
                            return position;
                        }
                        self.recent_segments.predicted_start(
                            lookup,
                            text(item, "id"),
                            if resolved_duration > 0. {
                                resolved_duration
                            } else {
                                number(item, "duration")
                            },
                            &self.lib.settings["categories"],
                        )
                    },
                );
            }
            return;
        }
        let Some(item) = self
            .order
            .next_item(&self.lib, true)
            .filter(|item| self.prefetchable(item))
        else {
            self.prefetch = None;
            self.prefetch_attempted = true;
            return;
        };
        if self.source_loading.is_some() || self.prefetch.as_ref().is_some_and(Prefetch::is_running)
        {
            return;
        }
        let id = text(item, "id");
        let intent =
            intent::Intent::take_for(&mut self.preview_job, &self.lib.active_playlist, item);
        if self
            .preview_job
            .as_ref()
            .is_some_and(|intent| intent.job.is_running())
        {
            // Let a newer, explicit intent finish while there is room. At
            // the tail, playback continuity takes priority over that hint.
            if remaining > NEXT_PRIORITY {
                return;
            }
            self.preview_job = None;
        }
        let previous = Prefetch::take_for(&mut self.prefetch, item);
        let refresh = previous.is_some();
        let segments = previous
            .and_then(|mut job| job.segments.take())
            .filter(sponsor::Lookup::fresh)
            .or_else(|| {
                self.recent_segments
                    .get(id)
                    .is_none()
                    .then(|| sponsor::Lookup::spawn(id))
            });
        let input = self.input(item.clone(), Tier::Default);
        self.prefetch = Some(Prefetch::automatic(
            input, intent, refresh, remaining, segments,
        ));
        self.prefetch_attempted = true;
    }

    fn cache_scope(&mut self) -> &Arc<HashSet<String>> {
        self.cache_scope.get_or_insert_with(|| {
            let ids = Arc::new(cache_item_ids(&self.lib));
            self.cache_coverage.retain_ids(&ids);
            self.cache_downloads.retain_ids(&ids);
            ids
        })
    }

    async fn refresh_cache(&mut self) {
        // A pending maintenance result cannot replace a report for new
        // settings, output capabilities, or a cache that has been cleared.
        self.cache_report_generation = self.cache_report_generation.wrapping_add(1);
        let ids = self.cache_scope().clone();
        let (mode, priority) = media::coverage_policy(&self.lib.settings, &self.device);
        let (stats, (coverage, downloads)) =
            self.cache.stats_with_coverage(ids, mode, priority).await;
        self.stats = stats;
        self.cache_coverage.replace(coverage);
        self.cache_downloads.replace(downloads);
    }

    fn probe(&mut self) {
        if self.maintenance.is_some() {
            return;
        }
        let cache = self.cache.clone();
        let dir = self.options.tools.clone();
        let updates = self.updates.clone();
        let ids = self.cache_scope().clone();
        let (mode, priority) = media::coverage_policy(&self.lib.settings, &self.device);
        let cache_report_generation = self.cache_report_generation;
        let resolver = self.resolver.clone();
        self.maintenance_at = Instant::now() + MAINTENANCE;
        self.maintenance = Some(Job(tokio::spawn(async move {
            let host = tokio::task::spawn_blocking(move || {
                let (tools, tool) = tool_status(&dir);
                let worker_stale = resolver.maintain_prime(tool.as_deref());
                drop(resolver);
                (hardware::probe(), tools, tool, worker_stale)
            });
            let (cache, (coverage, downloads)) =
                cache.stats_with_coverage(ids, mode, priority).await;
            if let Ok((device, tools, tool, worker_stale)) = host.await {
                let _ = updates
                    .send(Update::Probe {
                        device,
                        tools,
                        tool,
                        worker_stale,
                        cache,
                        coverage,
                        downloads,
                        cache_report_generation,
                    })
                    .await;
            }
        })));
    }

    async fn start_benchmark(&mut self, quick: bool) -> Result<()> {
        ensure!(
            !self.phase.wants_media() && !self.slides.active(),
            "Stop playback and slideshows before testing the outputs"
        );
        if self.benchmark.is_some() {
            return Ok(());
        }
        self.cancel_channel_preview();
        self.cancel_prefetch();
        self.discard_prime();
        self.decoder_check = None;
        self.benchmark_error.clear();
        self.benchmark_attempted = true;
        self.benchmark_token = self.benchmark_token.wrapping_add(1);
        let token = self.benchmark_token;
        let updates = self.updates.clone();
        let (release, released) = oneshot::channel();
        self.benchmark_release = Some(release);
        self.message =
            "Testing playback. Cancel in Hardware or start a clip to stop the test.".into();
        self.benchmark = Some(Job(tokio::spawn(async move {
            let result = match time::timeout(player::OUTPUT_RELEASE_TIMEOUT, released).await {
                Ok(Ok(())) => hardware::benchmark(json!({"quick":quick})).await,
                _ => Err(anyhow::anyhow!(player::OUTPUT_BUSY_ERROR)),
            };
            let _ = updates.send(Update::Benchmark(token, result)).await;
        })));
        if let Err(error) = self.send_view(None).await {
            self.stop_benchmark().await?;
            return Err(error);
        }
        Ok(())
    }

    async fn stop_benchmark(&mut self) -> Result<bool> {
        let Some(mut job) = self.benchmark.take() else {
            return Ok(false);
        };
        self.benchmark_release = None;
        self.benchmark_token = self.benchmark_token.wrapping_add(1);
        self.message.clear();
        // Wait for cancellation to reach the worker before handing the
        // display back. Aborting its future alone doesn't reap mpv.
        job.0.abort();
        let _ = (&mut job.0).await;
        hardware::benchmark_released().await?;
        Ok(true)
    }

    async fn cancel_benchmark(&mut self) -> Result<()> {
        if self.stop_benchmark().await? {
            self.send_view(None).await?;
        }
        Ok(())
    }

    async fn update(&mut self, event: Update) -> Result<()> {
        match event {
            Update::ImportItem(key, attempt, item) => self.import_item(&key, attempt, item).await?,
            Update::ImportDone(key, attempt, result) => self.import_done(&key, attempt, result),
            Update::Tracks(generation, result) if generation == self.generation => {
                self.track_result(result).await?;
            }
            Update::Probe {
                mut device,
                tools,
                tool,
                worker_stale,
                cache,
                mut coverage,
                mut downloads,
                cache_report_generation,
            } => {
                self.maintenance = None;
                self.tools = tools;
                if self.tool != tool {
                    self.discard_prime();
                    self.cancel_prefetch();
                    self.prime_requested = Some(Instant::now());
                    self.tool = tool;
                    self.auto_subtitles();
                } else if worker_stale {
                    self.prime_requested = Some(Instant::now());
                }
                if cache_report_generation == self.cache_report_generation {
                    let ids = self.cache_scope();
                    coverage.retain(|id, _| ids.contains(id));
                    downloads.retain(|id, _| ids.contains(id));
                    self.stats = cache;
                    self.cache_coverage.replace(coverage);
                    self.cache_downloads.replace(downloads);
                }
                if device != self.probe_device {
                    let changed_host = !same_outputs(&self.probe_device, &device);
                    let reconnected = self.device["display"] != true && device["display"] == true;
                    if power::hdmi_lost(&self.device, &device) {
                        self.tv_sleep(Wake::Display).await?;
                    }
                    if self.device["display"] == true && device["display"] != true {
                        self.suspend_photo_video().await?;
                    }
                    let changed_video = ["recommended", "max_height", "fps", "codecs"]
                        .into_iter()
                        .any(|key| self.device[key] != device[key]);
                    if changed_host {
                        self.cancel_benchmark().await?;
                        self.benchmark_attempted = false;
                        self.benchmark_error.clear();
                    }
                    self.probe_device = device.clone();
                    self.benchmark_history = take_benchmark_history(&mut device);
                    if self.device != device {
                        let verification = self.device["h264_verified"].as_bool();
                        let degraded = !changed_host && hardware::h264_degraded(&self.device);
                        self.device = device;
                        if changed_host {
                            self.sync_soundtrack_output().await?;
                        }
                        if degraded {
                            hardware::mark_h264_degraded(&mut self.device);
                        }
                        if changed_host || !hardware::needs_h264_check(&self.device) {
                            self.decoder_check = None;
                        } else if let Some(verified) = verification {
                            self.record_decoder_check(verified);
                        }
                        self.refresh_cache().await;
                    }
                    let policy_changed =
                        changed_host || (changed_video && self.lib.settings["mode"] == "auto");
                    if policy_changed {
                        self.cancel_prefetch();
                    }
                    if self.phase.wants_media() && policy_changed {
                        self.tier = Tier::Default;
                        if self.wake.is_some() {
                            self.park_output().await?;
                        } else {
                            if changed_host {
                                // Reconfiguring the output can restart mpv. Retire
                                // the outgoing media before publishing the new device.
                                self.retire_player(false).await?;
                            }
                            self.message =
                                "Playback output changed; resuming at the current position".into();
                            self.send_view(None).await?;
                            self.begin(self.position(), false, None).await?;
                        }
                    }
                    if reconnected {
                        if self.wake.is_some() || self.slides.wake.is_some() {
                            self.send_view(None).await?;
                            self.tv_wake(Wake::Display).await?;
                        } else if !self.tv_suspended() {
                            self.prime_requested = Some(Instant::now());
                        }
                    }
                }
                if (self.phase == Phase::WaitingTools && self.tool.is_some())
                    || (self.phase == Phase::WaitingAudio && self.can_play_audio())
                {
                    self.message.clear();
                    self.begin(self.position(), self.refreshed, None).await?;
                }
                self.maybe_prime();
            }
            Update::LiveStill(generation, source, frame, pressured)
                if generation == self.generation && self.phase == Phase::Snapshots =>
            {
                self.snapshot_captured(source, frame, pressured).await?;
            }
            Update::SnapshotAudio(generation, source)
                if generation == self.generation && self.phase == Phase::Snapshots =>
            {
                self.snapshot_audio_opened(source).await;
            }
            Update::SlideVideo(generation, result) => {
                self.load_photo_video(generation, result).await?
            }
            Update::Benchmark(token, result) if token == self.benchmark_token => {
                self.benchmark = None;
                self.benchmark_release = None;
                match result {
                    Ok(mut device) => {
                        self.benchmark_history = take_benchmark_history(&mut device);
                        self.device = device;
                        self.refresh_cache().await;
                        self.message = text(&self.device, "reason").into();
                    }
                    Err(error) => {
                        self.benchmark_error = media::diagnostic(&error);
                        self.message.clone_from(&self.benchmark_error);
                    }
                }
                self.send_view(None).await?;
                self.prime_requested = Some(Instant::now());
                self.maybe_prime();
            }
            _ => (),
        }
        Ok(())
    }

    async fn tick(&mut self) -> Result<bool> {
        let now = Instant::now();
        let mut changed = self.tick_tv_power(now).await?;
        changed |= self.tick_slides().await?;
        changed |= self.tick_snapshots(now);
        if !self.paused
            && self.wake.is_none()
            && let Some(seek) = &mut self.seek
            && seek.expired(now)
        {
            if seek.reopened {
                self.fail("Playback could not resume after seeking".into())
                    .await?;
            } else {
                // A seek can stall without mpv publishing any further events.
                // Reopen both streams once, retaining the source and cache lease.
                let target = seek.target;
                seek.reopened = true;
                seek.resume();
                self.send(json!({"op":"seek","position":target,"generation":self.generation,"reopen":true})).await?;
            }
            changed = true;
        }
        if now >= self.overlay_until && self.focus != Focus::default() {
            self.focus = Focus::default();
            changed = true;
        }
        self.prefetch_explicit_next();
        self.maybe_prefetch();
        self.prefetch_highlight(now);
        if self
            .import_notice
            .as_ref()
            .is_some_and(|(_, until)| now >= *until)
        {
            self.import_notice = None;
            changed = true;
        }
        self.flush()?;
        if self.phase == Phase::Loaded
            && self.checkpoint_at.elapsed() >= CHECKPOINT
            && !self.current().is_some_and(live_playback)
        {
            self.checkpoint()?;
        }
        if self.start_import() {
            // Let the import acquire its slot without waiting for speculative
            // startup, but keep a ready worker for playback.
            if self.priming.take().is_some() {
                self.prime_requested = Some(now);
            }
            changed = true;
        }
        if Instant::now() >= self.maintenance_at {
            self.probe();
        }
        if !self.benchmark_attempted
            && self.device["mpv_available"] == true
            && !self.tv_suspended()
            && !self.slides.active()
            && self.device["display"] == true
            && self.device["tested"] != true
            && !self.phase.wants_media()
            && self.wake.is_none()
            && !self
                .preview_job
                .as_ref()
                .is_some_and(|intent| intent.job.is_running())
            && self.priming.is_none()
            && !self.resolver.prime_ready()
            && !self.prefetch.as_ref().is_some_and(Prefetch::is_running)
            && self.interacted_at.elapsed() >= MAINTENANCE
        {
            self.start_benchmark(true).await?;
            changed = true;
        }
        changed |= self.tick_idle_standby(Instant::now()).await?;
        Ok(changed)
    }
}

// Queries and speculative preparation don't change the public state. In
// particular, pasting a link must not rebuild every playlist just to preview it.
fn needs_publication(command: &Value) -> bool {
    match text(command, "op") {
        "preview" | "preload" | "prime" | "export" | "stream_details" | "saved_cameras" => false,
        "import" => command["confirm"] == true,
        _ => true,
    }
}

fn is_user_operation(command: &Value) -> bool {
    needs_publication(command) && !matches!(text(command, "op"), "photos_status" | "photos_changed")
}

fn cache_item_ids(lib: &Library) -> HashSet<String> {
    let mut ids = HashSet::new();
    for item in lib.all_items() {
        let id = text(item, "id");
        if !id.is_empty()
            && youtube(item)
            && !live_playback(item)
            && !media::unavailable(item)
            && !ids.contains(id)
        {
            ids.insert(id.to_owned());
        }
    }
    ids
}

fn cache_budget(settings: &Value) -> (u64, u64) {
    (
        settings["cache_percent"].as_u64().unwrap_or(20),
        settings["cache_gib"].as_u64().unwrap_or(0),
    )
}

fn tool_status(dir: &Path) -> (Value, Option<PathBuf>) {
    if let Some(path) = env::var_os("LINEUP_YTDLP") {
        let path = PathBuf::from(path);
        let path = if path.components().count() == 1 {
            env::var_os("PATH")
                .and_then(|paths| {
                    env::split_paths(&paths)
                        .map(|dir| dir.join(&path))
                        .find(|p| p.is_file())
                })
                .unwrap_or(path)
        } else {
            path
        };
        return match path.canonicalize().ok().filter(|p| p.is_file()) {
            Some(path) => (
                json!({"status":"ready","version":"administrator override","error":""}),
                Some(path),
            ),
            None => (
                json!({"status":"error","version":"","error":"The configured YouTube extractor is not available"}),
                None,
            ),
        };
    }
    let status = updater::status(dir);
    let path = (status["status"] == "ready")
        .then(|| dir.join("current/yt-dlp").canonicalize().ok())
        .flatten();
    (status, path)
}

// Keep history out of the media resolver, OSD and per-tick device clones.
fn take_benchmark_history(device: &mut Value) -> Arc<Value> {
    Arc::new(
        device
            .as_object_mut()
            .and_then(|fields| fields.remove("benchmark_history"))
            .unwrap_or_else(|| Value::Array(Vec::new())),
    )
}

fn same_outputs(a: &Value, b: &Value) -> bool {
    [
        "display",
        "connector",
        "mode",
        "output",
        "audio",
        "audio_devices",
        "video_devices",
        "render_devices",
        "drm_device",
        "drm_yu12",
    ]
    .into_iter()
    .all(|field| a[field] == b[field])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Playlist;

    #[test]
    fn idle_standby_ignores_speculation_and_background_commands() {
        for op in [
            "prime",
            "preview",
            "preload",
            "export",
            "photos_status",
            "photos_changed",
            "stream_details",
            "saved_cameras",
        ] {
            assert!(!is_user_operation(&json!({"op":op})), "{op}");
        }
        assert!(!is_user_operation(&json!({"op":"import","confirm":false})));
        assert!(is_user_operation(&json!({"op":"import","confirm":true})));
        for op in [
            "pause",
            "photo",
            "reset_position",
            "playlist_play",
            "set_mute",
        ] {
            assert!(is_user_operation(&json!({"op":op})), "{op}");
        }
    }

    #[tokio::test]
    #[ignore = "requires a private X11 display, mpv and LINEUP_NULL_AUDIO=1"]
    async fn video_queue_repeats_until_stopped_and_failed_replacement_releases_the_frame() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let (store, mut lib, _) = Store::open(&data.join("library.sqlite3")).unwrap();
        lib.configure(&json!({"mode":"video","hwdec":false}))
            .unwrap();
        lib.active_playback_mut().repeat = "all".into();
        store.save(&lib, 0.).unwrap();
        drop(store);
        let sample = root.path().join("sample.mp4");
        std::fs::copy(
            concat!(env!("CARGO_MANIFEST_DIR"), "/samples/h264-360p30.mp4"),
            &sample,
        )
        .unwrap();
        let options = Options {
            data,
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
            sample: Some(sample.clone()),
            activity: Default::default(),
            resume_requested: Arc::default(),
            tv_power_tx: None,
        };
        let (commands, requests) = mpsc::channel::<Command>(8);
        let (state, mut snapshots) = watch::channel(Arc::new(crate::snapshot::Snapshot::default()));
        let (screen, captures) = mpsc::channel::<player::ScreenRequest>(1);
        let (_keys, cec) = mpsc::channel(1);
        let database = options.data.join("library.sqlite3");
        let exercise = async move {
            let send = async |command| {
                let (reply, result) = oneshot::channel();
                commands
                    .send((Request::Command(command), reply))
                    .await
                    .unwrap();
                result.await.unwrap().unwrap()
            };
            let capture = async || {
                let (reply, result) = oneshot::channel();
                screen
                    .send(crate::player::ScreenRequest {
                        preview: false,
                        reply,
                    })
                    .await
                    .unwrap();
                result.await.unwrap()
            };
            let released = async || {
                // Capture and transport arrive on separate channels. Allow the
                // asynchronous stop to reach the VO before checking the result.
                time::timeout(Duration::from_secs(2), async {
                    while capture().await.is_ok() {
                        time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("stale video can still be captured from mpv");
            };
            let (current, near_end) = {
                let playing = snapshots
                    .wait_for(|state| {
                        state["player"]["status"] == "playing"
                            && number(&state["player"], "duration") > 3.
                    })
                    .await
                    .unwrap();
                assert_eq!(playing["device"]["output"], "x11");
                (
                    playing["current"].clone(),
                    number(&playing["player"], "duration") - 1.,
                )
            };
            assert!(
                capture().await.is_ok(),
                "the original video was never shown"
            );
            send(json!({"op":"seek","position":near_end})).await;
            {
                let repeated = snapshots
                    .wait_for(|state| {
                        state["player"]["status"] == "playing"
                            && number(&state["player"], "position") < 1.
                    })
                    .await
                    .unwrap();
                assert_eq!(repeated["current"], current);
            }
            send(json!({"op":"pause"})).await;
            send(json!({"op":"seek","position":1.75})).await;
            send(json!({"op":"stop"})).await;
            released().await;
            {
                let stopped = snapshots.borrow();
                assert_eq!(stopped["player"]["status"], "idle");
                assert_eq!(stopped["current"], current);
                assert_eq!(number(&stopped["player"], "position"), 1.75);
                let (_, saved, checkpoint) = Store::open(&database).unwrap();
                assert_eq!(saved.current.as_deref(), current.as_str());
                assert_eq!(saved.queue[saved.index().unwrap()]["resume"], 1.75);
                assert_eq!(saved.playback[&saved.active_playlist].repeats, 0);
                assert_eq!(checkpoint, 1.75);
            }
            send(json!({"op":"play"})).await;
            {
                let resumed = snapshots
                    .wait_for(|state| state["player"]["status"] == "playing")
                    .await
                    .unwrap();
                assert!(number(&resumed["player"], "position") >= 1.5);
            }
            assert!(
                capture().await.is_ok(),
                "the queue entry could not be replayed"
            );
            send(json!({"op":"stop"})).await;
            send(json!({"op":"seek","position":0.,"key":current})).await;
            {
                let rewound = snapshots.borrow();
                assert_eq!(rewound["player"]["status"], "idle");
                assert_eq!(number(&rewound["player"], "position"), 0.);
                let (_, saved, checkpoint) = Store::open(&database).unwrap();
                assert!(saved.queue[saved.index().unwrap()].get("resume").is_none());
                assert_eq!(checkpoint, 0.);
            }
            let removed = send(json!({"op":"remove","key":current})).await;
            released().await;
            {
                let empty = snapshots.borrow();
                assert_eq!(empty["player"]["status"], "idle");
                assert!(empty["current"].is_null());
            }
            send(json!({"op":"undo","token":removed["undo_token"]})).await;
            send(json!({"op":"play"})).await;
            snapshots
                .wait_for(|state| {
                    state["player"]["status"] == "playing"
                        && number(&state["player"], "position") > 0.3
                })
                .await
                .unwrap();

            // mpv can still read the open file but the next load cannot open it.
            std::fs::remove_file(sample).unwrap();
            send(json!({"op":"next"})).await;
            {
                let failed = snapshots
                    .wait_for(|state| state["player"]["status"] == "error")
                    .await
                    .unwrap();
                assert_eq!(failed["current"], current);
                assert_eq!(number(&failed["player"], "position"), 0.);
            }
            released().await;
            drop(commands);
        };
        let (result, ()) = time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                run(options, requests, state, captures, cec, watch::channel(0).1),
                exercise
            )
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires mpv, LINEUP_NULL_AUDIO=1 and no LINEUP_YTDLP override"]
    async fn manual_transport_round_trips_positions_and_previous_at_first_is_a_noop() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let database = data.join("library.sqlite3");
        let (store, mut lib, _) = Store::open(&database).unwrap();
        lib.configure(&json!({"mode":"audio"})).unwrap();
        // Keep the first clip offline (no valid external media ID or tools).
        // The local sample inserted after it uses the real mpv clock.
        let offline = crate::library::entry("offline", 0.);
        let first = offline["key"].clone();
        lib.queue.push(offline);
        lib.current = first.as_str().map(str::to_owned);
        lib.active_playback_mut().current = lib.current.clone();
        store.save(&lib, 1.75).unwrap();
        drop(store);

        let options = Options {
            data,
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
            tv_power_tx: None,
        };
        let (commands, requests) = mpsc::channel::<Command>(8);
        let (state, mut snapshots) = watch::channel(Arc::new(crate::snapshot::Snapshot::default()));
        let (_screen, captures) = mpsc::channel::<player::ScreenRequest>(1);
        let (keys, cec) = mpsc::channel(1);
        let exercise = async move {
            let send = async |command| {
                let (reply, result) = oneshot::channel();
                commands
                    .send((Request::Command(command), reply))
                    .await
                    .unwrap();
                result.await.unwrap().unwrap()
            };
            let second = snapshots
                .wait_for(|state| {
                    state["player"]["status"] == "playing"
                        && number(&state["player"], "position") > 3.25
                })
                .await
                .unwrap()["current"]
                .clone();
            assert_ne!(second, first);
            keys.send("previous".to_owned()).await.unwrap();
            {
                let moved = snapshots
                    .wait_for(|state| state["remote"] == "previous")
                    .await
                    .unwrap();
                assert_eq!(moved["current"], first);
                assert_eq!(number(&moved["player"], "position"), 1.75);
            }

            send(json!({"op":"seek","position":4.25})).await;
            let history = snapshots.borrow()["history"].clone();
            let noop = send(json!({"op":"previous"})).await;
            assert!(noop["undo_token"].is_null());
            {
                let unchanged = snapshots.borrow();
                assert_eq!(unchanged["history"], history);
                assert_eq!(unchanged["current"], first);
                assert_eq!(number(&unchanged["player"], "position"), 4.25);
            }

            let (_, saved, _) = Store::open(&database).unwrap();
            let saved_position = saved
                .queue
                .iter()
                .find(|item| item["key"] == second)
                .unwrap()["resume"]
                .as_f64()
                .unwrap();
            assert!(saved_position > 3.);
            send(json!({"op":"previous","_osd_wrap":true})).await;
            {
                let resumed = snapshots
                    .wait_for(|state| {
                        state["current"] == second && state["player"]["status"] == "playing"
                    })
                    .await
                    .unwrap();
                assert!(number(&resumed["player"], "position") >= saved_position - 0.25);
            }

            send(json!({"op":"next","_osd_wrap":true})).await;
            {
                let moved = snapshots.borrow();
                assert_eq!(moved["current"], first);
                assert_eq!(number(&moved["player"], "position"), 4.25);
            }

            send(json!({"op":"next"})).await;
            {
                let resumed = snapshots.borrow();
                assert_eq!(resumed["current"], second);
                assert!(number(&resumed["player"], "position") >= saved_position - 0.25);
            }
            send(json!({"op":"playlist_options","repeat":"all"})).await;
            send(json!({"op":"next"})).await;
            {
                let wrapped = snapshots.borrow();
                assert_eq!(wrapped["current"], first);
                assert_eq!(number(&wrapped["player"], "position"), 4.25);
            }
            drop(commands);
        };
        let (result, ()) = time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                run(options, requests, state, captures, cec, watch::channel(0).1),
                exercise
            )
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[test]
    fn cache_scope_uses_playable_media_ids_from_all_lists() {
        let mut lib = Library {
            queue: vec![
                json!({"key":"queue-key", "id":"shared"}),
                json!({"key":"sample-key", "id":"sample", "local":true}),
                json!({"key":"private-key", "id":"private", "status":"private"}),
                json!({"key":"unavailable-key", "id":"relisted", "status":"deleted"}),
            ]
            .into(),
            ..Library::default()
        };
        lib.playlists.push(Playlist {
            key: "playlist-key".into(),
            name: "Library".into(),
            items: vec![
                json!({"key":"copy-key", "id":"shared"}),
                json!({"key":"saved-key", "id":"saved"}),
                json!({"key":"relisted-key", "id":"relisted"}),
            ]
            .into(),
        });
        assert_eq!(
            cache_item_ids(&lib),
            HashSet::from(["shared".into(), "saved".into(), "relisted".into()])
        );
    }
}

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex, OwnedMutexGuard, mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use super::local::{Probe, Sample};
use crate::{
    cache::{Cache, Kind, Replay, WarmStart},
    immich::Photos,
    library::{PublicItem, immich, live, media_permitted, text, youtube},
    source::{self, VideoPolicy, VideoRank, audio_codec},
    startup::{Source, Trace},
};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Tier {
    #[default]
    Default,
    Height(u64),
    Audio,
}

pub(super) fn effective(settings: &Value, device: &Value, tier: Tier) -> Value {
    let mut result = settings.clone();
    if device["display"] != true
        || settings["mode"] == "audio"
        || tier == Tier::Audio
        || (settings["mode"] == "auto" && device["recommended"] != "video")
    {
        result["mode"] = json!("audio");
    } else if let Tier::Height(height) = tier {
        let user_cap = settings["max_height"].as_u64().filter(|h| *h > 0);
        result["max_height"] = json!(user_cap.map_or(height, |cap| cap.min(height)));
    }
    result
}

pub(super) fn downgrade(height: Option<u64>) -> Tier {
    let height = height.unwrap_or_default();
    [4320, 2160, 1440, 1080, 720, 480, 360]
        .into_iter()
        .find(|h| *h < height)
        .map_or(Tier::Audio, Tier::Height)
}

pub(super) struct Pin {
    cache: Cache,
    id: String,
    lock: Option<OwnedMutexGuard<()>>,
    pub rejected: Option<CancellationToken>,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let cache = self.cache.clone();
        let id = std::mem::take(&mut self.id);
        let lock = self.lock.take();
        tokio::spawn(async move {
            cache.release(&id).await;
            drop(lock);
        });
    }
}

pub(super) struct Input {
    pub cache: Cache,
    pub photos: Photos,
    pub resolver: source::Resolver,
    pub lock: Arc<Mutex<()>>,
    pub tool: Option<PathBuf>,
    pub item: Value,
    pub local: Option<Arc<Sample>>,
    pub settings: Value,
    pub device: Value,
}

pub(super) enum Outcome {
    Ready(Loaded),
    NeedTools,
    Failed(anyhow::Error),
}

pub(super) struct Loaded {
    pub media: Value,
    pub startup: Option<Box<Trace>>,
    pub pin: Option<Pin>,
    pub relay: Option<crate::live::Relay>,
    pub cache_status: &'static str,
    pub bypass: bool,
}

pub(super) struct Prefetch {
    pub id: String,
    // An automatic prediction may own a staged seek to this exact entry.
    entry: Option<String>,
    pub segments: Option<super::sponsor::Lookup>,
    task: Option<JoinHandle<Prepared>>,
    prepared: Option<Prepared>,
    play: Option<CancellationToken>,
}

struct Prepared {
    // Age from resolution, not the end of speculative network I/O.
    at: Instant,
    media: Result<Option<Value>>,
    warm: Option<WarmStart>,
    warming_attempted: bool,
    recovery_attempted: bool,
    stage: Option<Stage>,
}

enum Stage {
    Registering(oneshot::Receiver<Staged>),
    Ready(Staged),
}

// Keep the speculative lease and mpv playlist entry together. Dropping the
// prediction (queue edit, seek, settings change) must retire both. Only a
// matching authoritative Play takes ownership of the exact loopback URLs.
struct Staged {
    loaded: Option<Loaded>,
    controls: mpsc::Sender<crate::player::Control>,
    generation: u64,
    _profile: Option<Box<Trace>>,
}

impl Staged {
    fn rejected(&self) -> bool {
        self.loaded
            .as_ref()
            .and_then(|loaded| loaded.pin.as_ref())
            .and_then(|pin| pin.rejected.as_ref())
            .is_some_and(CancellationToken::is_cancelled)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.loaded.is_some() {
            let _ = self
                .controls
                .try_send(json!({"op":"unstage","generation":self.generation}).into());
        }
    }
}

impl Prepared {
    const TTL: Duration = Duration::from_secs(120);
    const UNKNOWN_TTL: Duration = Duration::from_secs(15);

    fn new(media: Result<Option<Value>>) -> Self {
        Self {
            at: Instant::now(),
            media,
            warm: None,
            warming_attempted: false,
            recovery_attempted: false,
            stage: None,
        }
    }

    fn is_fresh(&self) -> bool {
        let age = self.at.elapsed();
        match &self.media {
            Ok(Some(media)) => {
                age < Self::TTL && source::reusable_media(media, age < Self::UNKNOWN_TTL)
            }
            Ok(None) => age < Self::UNKNOWN_TTL, // Compatible cache hit.
            Err(_) => age < Duration::from_secs(10),
        }
    }

    fn needs_refresh(&self, remaining: f64) -> bool {
        let age = self.at.elapsed();
        match &self.media {
            // Extraction failures aren't evidence of a stale range. Only
            // authoritative Play should retry a failed prediction.
            Err(_) => false,
            Ok(None) => age >= Self::UNKNOWN_TTL && remaining < Self::UNKNOWN_TTL.as_secs_f64(),
            Ok(Some(media)) if source::reusable_media(media, false) => {
                // A pause or backwards seek may now put EOF outside our lease.
                age.as_secs_f64() + remaining >= Self::TTL.as_secs_f64()
            }
            Ok(Some(media)) if !source::reusable_media(media, true) => true,
            // Don't re-extract an undated URL every 15 seconds. Refresh it
            // once within its usable window; an earlier Play checks age too.
            _ => {
                let ttl = Self::UNKNOWN_TTL.as_secs_f64();
                remaining < ttl && age.as_secs_f64() + remaining >= ttl
            }
        }
    }

    fn staged_rejected(&mut self) -> bool {
        if let Some(Stage::Registering(receive)) = &mut self.stage {
            match receive.try_recv() {
                Ok(staged) => self.stage = Some(Stage::Ready(staged)),
                Err(oneshot::error::TryRecvError::Empty) => (),
                Err(oneshot::error::TryRecvError::Closed) => self.stage = None,
            }
        }
        matches!(&self.stage, Some(Stage::Ready(staged)) if staged.rejected())
    }

    async fn warm(&mut self, input: &Input, play: &CancellationToken) -> bool {
        let Ok(Some(media)) = &self.media else {
            return self.media.is_ok();
        };
        if !self.is_fresh() {
            return false;
        }
        if std::mem::replace(&mut self.warming_attempted, true) {
            return true;
        }
        if self.recovery_attempted
            && input.settings["prefer_fps"] == true
            && let Some(video) = VideoPolicy::new(&input.settings, &input.device)
        {
            let minimum = video.selected_rank(&media["video"]);
            tokio::select! { biased;
                _ = play.cancelled() => return true,
                cached = input.has_cached(Some(video), 0, minimum) => {
                    if cached {
                        // Recovery can produce a worse rendition than the original prediction.
                        return true;
                    }
                }
            }
        }
        if media["video"].is_null() && VideoPolicy::requested(&input.settings, &input.device) {
            let minimum = audio_rank(&media["audio"], &input.settings).unwrap_or_default();
            tokio::select! { biased;
                _ = play.cancelled() => return true,
                cached = input.has_cached(None, minimum, None) => {
                    // Retain extraction in case the cached track is evicted
                    // before playback, but don't fetch ranges we won't use.
                    if cached {
                        return true;
                    }
                }
            }
        }
        if !input.resolver.can_speculate() {
            return true;
        }
        let id = text(&input.item, "id");
        // The resolver result is already useful. Play can interrupt the
        // bounded range reads without cancelling or repeating extraction.
        let result = input
            .cache
            .warm_start_until(id, media, play.cancelled())
            .await;
        match result {
            Ok(warm) => {
                self.warm = warm;
                self.is_fresh()
            }
            Err(error) if crate::cache::retryable_warm_error(&error) => {
                self.media = Err(error);
                false
            }
            // Optional cache failures that do not reject the media don't
            // invalidate a successful extraction.
            Err(_) => self.is_fresh(),
        }
    }

    async fn warm_with_recovery(
        &mut self,
        input: &Input,
        play: &CancellationToken,
        fresh: bool,
        stale: bool,
    ) -> bool {
        // A failed extraction (including confirmation/sign-in) is final
        // for speculation. Range rejection or expired successful media can
        // justify one fresh lookup using the existing recovery path.
        let retryable = self.media.is_ok()
            || self
                .media
                .as_ref()
                .is_err_and(crate::cache::retryable_warm_error);
        if (stale || !self.warm(input, play).await)
            && retryable
            && !fresh
            && (!self.recovery_attempted || stale)
            && !play.is_cancelled()
            && input.resolver.can_speculate()
            && let Some(tool) = &input.tool
        {
            *self = Self::new(input.online_speculative(tool, true).await.map(Some));
            self.recovery_attempted = true;
            self.warm(input, play).await;
            return true;
        }
        false
    }

    fn status(&self) -> &'static str {
        match &self.media {
            Err(_) => "failed",
            Ok(None) => "cached",
            Ok(Some(_)) if !self.is_fresh() => "stale",
            Ok(Some(_)) if self.warm.is_some() => "warm",
            Ok(Some(_)) => "resolved",
        }
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Prefetch {
    pub fn intent(input: Input, warm: bool, prior: Option<Self>) -> Self {
        let id = text(&input.item, "id").to_owned();
        let play = prior
            .as_ref()
            .and_then(|job| job.play.clone())
            .unwrap_or_default();
        let activated = play.clone();
        let task = tokio::spawn(async move {
            let prior = if let Some(job) = prior {
                job.finish().await
            } else {
                None
            };
            let mut result = match prior {
                Some(result) => result,
                None => input.speculate(false).await,
            };
            if warm {
                // An intent can fetch the bounded prefix, but never stages a
                // player, owns a disk lease, or looks up skips until Play.
                result
                    .warm_with_recovery(&input, &activated, false, false)
                    .await;
            }
            result
        });
        Self {
            id,
            entry: None,
            segments: None,
            task: Some(task),
            prepared: None,
            play: Some(play),
        }
    }

    pub fn automatic(
        input: Input,
        intent: Option<Self>,
        refresh: bool,
        remaining: f64,
        segments: Option<super::sponsor::Lookup>,
    ) -> Self {
        let id = text(&input.item, "id").to_owned();
        let entry = Some(text(&input.item, "key").to_owned());
        let play = intent
            .as_ref()
            .and_then(|job| job.play.clone())
            .unwrap_or_default();
        let activated = play.clone();
        let task = tokio::spawn(async move {
            let started = crate::startup::enabled().then(Instant::now);
            // Refresh must not inherit another prediction's optimistic URLs.
            let prior = if refresh {
                drop(intent);
                None
            } else if let Some(job) = intent {
                // EOF prediction inherits the same work. Only actual Play
                // interrupts an in-flight range read.
                job.finish().await
            } else {
                None
            };
            let promoted = prior.is_some();
            let mut result = match prior {
                Some(p) if !matches!(p.media, Ok(None)) || p.is_fresh() => p,
                _ => input.speculate(refresh).await,
            };
            let stale =
                promoted && matches!(result.media, Ok(Some(_))) && result.needs_refresh(remaining);
            let retried = result
                .warm_with_recovery(&input, &activated, refresh, stale)
                .await;
            if let Some(started) = started {
                eprintln!(
                    "lineup_profile prefetch promoted={promoted} refresh={refresh} retry={retried} result={} elapsed_ms={}",
                    result.status(),
                    started.elapsed().as_millis()
                );
            }
            result
        });
        Self {
            id,
            entry,
            segments,
            task: Some(task),
            prepared: None,
            play: Some(play),
        }
    }

    pub fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    fn poll(&mut self) -> Option<&mut Prepared> {
        if let Some(task) = &mut self.task {
            if !task.is_finished() {
                return None;
            }
            let result = futures_util::FutureExt::now_or_never(task)?;
            self.task = None;
            self.prepared = result.ok();
        }
        self.prepared.as_mut()
    }

    pub fn reusable_for(&mut self, id: &str) -> bool {
        self.id == id
            && self
                .poll()
                .is_none_or(|prepared| prepared.media.is_err() || prepared.is_fresh())
    }

    pub fn discard_expired_prefix(&mut self) {
        if let Some(prepared) = self.poll()
            && !prepared.is_fresh()
        {
            prepared.warm = None;
        }
    }

    pub fn needs_refresh(&mut self, remaining: f64) -> bool {
        self.poll().is_some_and(|p| {
            // A backwards seek must not leave the old demuxer reading a
            // speculative session for the rest of the clip.
            p.staged_rejected()
                || (p.stage.is_some() && remaining > 10.)
                || p.needs_refresh(remaining)
        })
    }

    pub fn stage(
        &mut self,
        locks: &mut HashMap<String, Weak<Mutex<()>>>,
        cache: &Cache,
        generation: u64,
        controls: &mpsc::Sender<crate::player::Control>,
        start: impl FnOnce(&mut Option<super::sponsor::Lookup>, f64) -> f64,
    ) {
        let Some(prepared) = self.prepared.as_mut() else {
            return;
        };
        let Ok(Some(media)) = &prepared.media else {
            return;
        };
        if prepared.warm.is_none() || !media["video"].is_object() || !media["audio"].is_object() {
            return;
        }
        let Ok(lock) = pin_lock(locks, &self.id).try_lock_owned() else {
            return;
        };
        let Some(warm) = prepared.warm.take() else {
            return;
        };
        let start = start(
            &mut self.segments,
            media["item"]["duration"].as_f64().unwrap_or_default(),
        );
        let media = media.clone();
        let id = self.id.clone();
        let cache = cache.clone();
        let controls = controls.clone();
        let (send, receive) = oneshot::channel();
        prepared.stage = Some(Stage::Registering(receive));
        // Do not block the controller on a disk lookup. Always finish the
        // cache registration before releasing a cancelled prediction's pin.
        tokio::spawn(async move {
            let mut pin = Pin {
                cache: cache.clone(),
                id: id.clone(),
                lock: Some(lock),
                rejected: None,
            };
            // Staging runs under the previous selection's generation. This
            // trace keeps its range diagnostics alive until handoff.
            let mut profile = Trace::new(generation);
            let transport = profile.as_deref_mut().map(Trace::transport);
            let Ok(media) = cache.stage_warmed(&id, media, warm, transport).await else {
                return;
            };
            if send.is_closed()
                || media["video"]["warmed"] != true
                || media["audio"]["warmed"] != true
            {
                return;
            }
            pin.rejected = cache.origin_rejected(&id);
            if start > 0. {
                // A native mpv opener always reads from zero. Don't fetch
                // the skipped intro in parallel with the indexed fragment.
                cache.prime_video_start(&id, start);
            } else {
                let command = json!({
                    "op":"stage", "generation":generation, "warmed":true, "start":start,
                    "headers":{}, "video":media["video"]["url"], "audio":media["audio"]["url"],
                    "video_mime":media["video"]["warm_mime"], "audio_mime":media["audio"]["warm_mime"]
                });
                if controls.try_send(command.into()).is_err() {
                    return;
                }
            }
            let cache_status = if media["cache_status"] == "Partially cached" {
                "partial"
            } else {
                "streaming"
            };
            let loaded = Loaded {
                media,
                pin: Some(pin),
                startup: None,
                relay: None,
                cache_status,
                bypass: false,
            };
            let _ = send.send(Staged {
                loaded: Some(loaded),
                controls,
                generation,
                _profile: profile,
            });
        });
    }

    async fn activate(&mut self, startup: Option<&mut Trace>) -> Option<Loaded> {
        let prepared = self.prepared.as_mut()?;
        let mut staged = match prepared.stage.take()? {
            Stage::Registering(receive) => receive.await.ok()?,
            Stage::Ready(staged) => staged,
        };
        if !prepared.is_fresh() {
            return None;
        }
        if staged.rejected() {
            prepared.media = Err(anyhow::anyhow!("Staged source expired"));
            return None;
        }
        let pin = staged.loaded.as_ref()?.pin.as_ref()?;
        pin.cache
            .activate_staged(&pin.id, startup.map(Trace::transport));
        staged.loaded.take()
    }

    pub fn matches(&self, item: &Value) -> bool {
        item["id"] == self.id && self.entry.as_ref().is_none_or(|key| item["key"] == *key)
    }

    pub fn take_for(slot: &mut Option<Self>, item: &Value) -> Option<Self> {
        if slot.as_ref().is_some_and(|job| job.matches(item)) {
            slot.take()
        } else {
            None
        }
    }

    fn interrupt_warming(&self) {
        if let Some(play) = &self.play {
            play.cancel();
        }
    }

    async fn take(self) -> Option<Prepared> {
        self.interrupt_warming();
        self.finish().await
    }

    async fn finish(mut self) -> Option<Prepared> {
        match &mut self.task {
            Some(task) => task.await.ok(),
            None => self.prepared.take(),
        }
    }
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;

    #[tokio::test]
    async fn play_inherits_the_matching_extraction_but_interrupts_speculative_io() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        let input = Input {
            cache: cache.clone(),
            photos: Photos::default(),
            resolver: source::Resolver::default(),
            lock: Arc::default(),
            tool: None,
            item: crate::library::entry("0123456789A", 0.),
            local: None,
            settings: json!({"mode":"audio"}),
            device: Value::Null,
        };
        let (send, receive) = oneshot::channel();
        let mut slot = Some(Prefetch {
            id: "0123456789A".into(),
            entry: Some(text(&input.item, "key").to_owned()),
            segments: None,
            task: Some(tokio::spawn(async move {
                Prepared::new(Ok(Some(receive.await.unwrap())))
            })),
            prepared: None,
            play: None,
        });
        let duplicate = crate::library::entry("0123456789A", 10.);
        assert!(Prefetch::take_for(&mut slot, &duplicate).is_none());
        let intent = Prefetch::take_for(&mut slot, &input.item);
        let job = Prefetch::automatic(input, intent, false, 30., None);
        // Activate before extraction finishes. No second resolver is
        // available, and no speculative media request should be made.
        let play = job.take();
        tokio::pin!(play);
        assert!(futures_util::poll!(&mut play).is_pending());
        send.send(json!({"audio":{"url":"https://example.test/a","expires":4102444800u64}}))
            .unwrap();
        let ready = tokio::time::timeout(Duration::from_secs(1), play)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ready.media.unwrap().unwrap()["audio"]["url"],
            "https://example.test/a"
        );
        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_prediction_does_not_repeat_extraction_until_a_new_play() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        let tool = dir.path().join("yt-dlp");
        let calls = dir.path().join("yt-dlp.calls");
        fs::write(
            &tool,
            r#"#!/bin/sh
profile='not fast'
for arg do
    case "$arg" in
        youtube:player_client=visionos*) profile=fast; break ;;
    esac
done
printf '%s\n' "$profile" >> "$0.calls"
printf 'ERROR: This video is private\n' >&2
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        let id = "0123456789A";
        let input = || Input {
            cache: cache.clone(),
            photos: Photos::default(),
            resolver: source::Resolver::default(),
            lock: Arc::default(),
            tool: Some(tool.clone()),
            item: crate::library::entry(id, 0.),
            local: None,
            settings: json!({"mode":"audio"}),
            device: Value::Null,
        };
        let job = |task, prepared| Prefetch {
            id: id.into(),
            entry: None,
            segments: None,
            task,
            prepared,
            play: None,
        };
        let prepared = Prefetch::intent(input(), true, None)
            .finish()
            .await
            .unwrap();
        let promoted =
            Prefetch::automatic(input(), Some(job(None, Some(prepared))), false, 30., None)
                .finish()
                .await
                .unwrap();
        assert_eq!(fs::read_to_string(&calls).unwrap(), "fast\n");

        let (send, receive) = oneshot::channel();
        let pending = tokio::spawn(async move { receive.await.unwrap() });
        let mut playing = Work::spawn(input(), Start::Normal, Some(job(Some(pending), None)), 1);
        assert!(send.send(promoted).is_ok());
        let Outcome::Failed(error) = (&mut playing.task).await.unwrap() else {
            panic!("Play should report the inherited restriction");
        };
        assert!(source::terminal_extraction(&error));
        assert_eq!(fs::read_to_string(&calls).unwrap(), "fast\n");

        let completed = job(None, Some(Prepared::new(Err(error))));
        let mut retry = Work::spawn(input(), Start::Normal, Some(completed), 2);
        let Outcome::Failed(error) = (&mut retry.task).await.unwrap() else {
            panic!("This fixture rejects explicit Play too");
        };
        assert!(source::terminal_extraction(&error));
        assert_eq!(audio_fallback(&Value::Null, Some(&Err(error))), None);
        assert_eq!(fs::read_to_string(&calls).unwrap(), "fast\nfast\n");
        cache.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn seek_away_withdraws_staged_successor_but_normal_progress_keeps_it() {
        let (send, receive) = oneshot::channel();
        let mut prepared = Prepared::new(Ok(Some(json!({"video":{"expires":4102444800u64}}))));
        prepared.stage = Some(Stage::Registering(receive));
        let mut job = Prefetch {
            id: "0123456789A".into(),
            entry: None,
            segments: None,
            task: None,
            prepared: Some(prepared),
            play: None,
        };
        assert!(!job.needs_refresh(4.));
        assert!(job.needs_refresh(40.));
        drop(job);
        assert!(send.is_closed());
    }

    #[tokio::test]
    async fn a_rejected_staged_route_refreshes_before_eof_and_cannot_be_activated() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        let id = "0123456789A";
        let media = json!({"video":{"expires":4102444800u64}});
        let mut prepared = Prepared::new(Ok(Some(media.clone())));
        let (send, receive) = oneshot::channel();
        prepared.stage = Some(Stage::Registering(receive));
        let (controls, _commands) = mpsc::channel(1);
        let rejected = CancellationToken::new();
        let lock = Arc::new(Mutex::new(()));
        assert!(
            send.send(Staged {
                loaded: Some(Loaded {
                    media,
                    startup: None,
                    pin: Some(Pin {
                        cache: cache.clone(),
                        id: id.into(),
                        lock: Some(lock.clone().lock_owned().await),
                        rejected: Some(rejected.clone()),
                    }),
                    relay: None,
                    cache_status: "streaming",
                    bypass: false,
                }),
                controls,
                generation: 1,
                _profile: None,
            })
            .is_ok()
        );
        let mut job = Prefetch {
            id: id.into(),
            entry: None,
            segments: None,
            task: None,
            prepared: Some(prepared),
            play: None,
        };

        assert!(!job.needs_refresh(4.));
        rejected.cancel();
        assert!(job.needs_refresh(4.));
        assert!(job.activate(None).await.is_none());
        assert!(job.take().await.unwrap().media.is_err());
        let _released = lock.lock().await;
        cache.shutdown().await.unwrap();
    }

    #[test]
    fn refresh_allows_for_pause_seek_expiry_and_undated_urls() {
        let mut prepared = Prepared::new(Ok(Some(json!({"audio":{"expires":4102444800u64}}))));
        prepared.at -= Duration::from_secs(80);
        assert!(prepared.is_fresh());
        assert!(!prepared.needs_refresh(20.));
        assert!(prepared.needs_refresh(50.));
        prepared.at -= Duration::from_secs(40);
        assert!(!prepared.is_fresh());
        assert!(prepared.needs_refresh(1.));

        let mut cached = Prepared::new(Ok(None));
        cached.at -= Duration::from_secs(8);
        assert!(!cached.needs_refresh(14.));

        let mut undated =
            Prepared::new(Ok(Some(json!({"video":{"url":"https://example.test/a"}}))));
        undated.at -= Duration::from_secs(8);
        assert!(undated.is_fresh());
        assert!(undated.needs_refresh(14.));
        undated.at -= Duration::from_secs(7);
        assert!(!undated.is_fresh());
        assert!(!undated.needs_refresh(60.));
        assert!(undated.needs_refresh(14.));

        let expired = Prepared::new(Ok(Some(json!({"audio":{"expires":1}}))));
        assert!(!expired.is_fresh());
        assert!(expired.needs_refresh(60.));
        let mut failed = Prepared::new(Err(anyhow::anyhow!("extractor failed")));
        assert!(failed.is_fresh());
        failed.at -= Duration::from_secs(121);
        assert!(!failed.is_fresh());
        assert!(!failed.needs_refresh(60.));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Start {
    Normal,
    Refresh,
    Reselect,
}

pub(super) struct Work {
    token: CancellationToken,
    pub task: JoinHandle<Outcome>,
}

impl Drop for Work {
    fn drop(&mut self) {
        // Cache calls may pin an id before returning, so finish the call and drop its lease.
        self.token.cancel();
    }
}

impl Work {
    pub fn spawn(
        input: Input,
        start: Start,
        prefetched: Option<Prefetch>,
        generation: u64,
    ) -> Self {
        let token = CancellationToken::new();
        let cancel = token.clone();
        let mut startup = Trace::new(generation);
        let prefetched = prefetched.map(|job| {
            let queued = job.is_running();
            job.interrupt_warming();
            (job, queued)
        });
        let task = tokio::spawn(async move {
            if let Some(trace) = &mut startup {
                trace.begin_prepare();
            }
            let mut prefetched = prefetched;
            // Do this before looking up an offline replay: a staged prediction
            // already owns that item's exclusive lease.
            if let Some((job, _)) = prefetched.as_mut() {
                let staged = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Outcome::NeedTools,
                    staged = job.activate(startup.as_deref_mut()) => staged,
                };
                if let Some(mut loaded) = staged {
                    if let Some(trace) = &mut startup {
                        trace.resolved(Source::Prepared);
                        trace.prepared();
                    }
                    loaded.startup = startup;
                    return Outcome::Ready(loaded);
                }
            }
            let mut warm = None;
            let mut loaded = match input
                .resolve(
                    start,
                    prefetched,
                    &cancel,
                    startup.as_deref_mut(),
                    &mut warm,
                )
                .await
            {
                Outcome::Ready(result) => result,
                other => return other,
            };
            if loaded.pin.is_none() && youtube(&input.item) && loaded.media["live"] != true {
                if let Some(trace) = &mut startup {
                    trace.begin_cache();
                }
                let Some(lock) = input.lock(&cancel).await else {
                    return Outcome::NeedTools;
                };
                let mut pin = input.pin(lock);
                let id = text(&input.item, "id");
                let transport = startup.as_deref_mut().map(Trace::transport);
                let media = loaded.media.clone();
                let result = if warm.is_some() {
                    input.cache.prepare_warmed(id, media, transport, warm).await
                } else {
                    input.cache.prepare(id, media, transport).await
                };
                match result {
                    Ok(media) => {
                        loaded.cache_status = if media["cache_status"] == "Partially cached" {
                            "partial"
                        } else {
                            "streaming"
                        };
                        loaded.media = media;
                        pin.rejected = input.cache.origin_rejected(id);
                        loaded.pin = Some(pin);
                    }
                    Err(_) => loaded.bypass = true,
                }
            }
            if let Some(trace) = &mut startup {
                trace.prepared();
            }
            loaded.startup = startup;
            Outcome::Ready(loaded)
        });
        Self { token, task }
    }
}

pub(super) fn pin_lock(locks: &mut HashMap<String, Weak<Mutex<()>>>, id: &str) -> Arc<Mutex<()>> {
    locks.retain(|_, lock| lock.strong_count() > 0);
    locks.get(id).and_then(Weak::upgrade).unwrap_or_else(|| {
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id.into(), Arc::downgrade(&lock));
        lock
    })
}

impl Input {
    async fn lock(&self, cancel: &CancellationToken) -> Option<OwnedMutexGuard<()>> {
        tokio::select! { biased;
            () = cancel.cancelled() => None,
            lock = self.lock.clone().lock_owned() => Some(lock),
        }
    }

    fn pin(&self, lock: OwnedMutexGuard<()>) -> Pin {
        Pin {
            cache: self.cache.clone(),
            id: text(&self.item, "id").into(),
            lock: Some(lock),
            rejected: None,
        }
    }

    fn scenes(&self) -> bool {
        self.device["display"] == true && self.settings["scenes"] != "artwork"
    }

    fn replay(&self, video: bool) -> Replay {
        if video {
            if self.settings["prefer_fps"] == true {
                Replay::VideoFps
            } else {
                Replay::Video
            }
        } else if self.scenes() {
            Replay::AudioScenes
        } else {
            Replay::Audio
        }
    }

    fn replay_check(
        &self,
        video: Option<VideoPolicy>,
        minimum_audio: u8,
        minimum_video: Option<VideoRank>,
        exact: bool,
    ) -> (
        Replay,
        impl Fn(Kind, &Value) -> Option<u8> + Send + 'static + use<>,
    ) {
        let mode = self.replay(video.is_some());
        let settings = self.settings.clone();
        (mode, move |kind, track| {
            let priority = rank_track(mode, video.as_ref(), kind, track, &settings, minimum_audio)?;
            (kind == Kind::Audio
                || ((!exact
                    || video
                        .as_ref()
                        .is_some_and(|policy| policy.exact_height(track)))
                    && minimum_video.is_none_or(|minimum| {
                        VideoPolicy::track_rank(track, priority, mode == Replay::VideoFps)
                            >= minimum
                    })))
            .then_some(priority)
        })
    }

    async fn cached(
        &self,
        video: Option<VideoPolicy>,
        minimum_audio: u8,
        minimum_video: Option<VideoRank>,
        exact: bool,
        cancel: &CancellationToken,
    ) -> Option<Loaded> {
        let lock = self.lock(cancel).await?;
        let id = text(&self.item, "id");
        let choices = video
            .is_some()
            .then(|| VideoPolicy::uncapped(&self.settings, &self.device))
            .flatten();
        let (mode, rank) = self.replay_check(video, minimum_audio, minimum_video, exact);
        let requested_audio = !text(&self.settings, "audio_track").is_empty();
        let media = self
            .cache
            .lookup(id, mode, rank, move |kind, track| {
                (kind != Kind::Combined
                    || (!requested_audio && audio_codec(text(track, "audio_codec"))))
                    && choices
                        .as_ref()
                        .is_some_and(|policy| policy.track_priority(track).is_some())
            })
            .await?;
        Some(Loaded {
            media,
            startup: None,
            pin: Some(self.pin(lock)),
            relay: None,
            cache_status: "cached",
            bypass: false,
        })
    }

    async fn has_cached(
        &self,
        video: Option<VideoPolicy>,
        minimum_audio: u8,
        minimum_video: Option<VideoRank>,
    ) -> bool {
        let id = text(&self.item, "id");
        let (mode, rank) = self.replay_check(video, minimum_audio, minimum_video, false);
        self.cache.has_replay(id, mode, rank).await
    }

    fn recent_video_rank(&self, video: Option<&VideoPolicy>) -> Option<VideoRank> {
        if (self.settings["prefer_fps"] != true
            && self.settings["max_height"].as_u64().unwrap_or_default() == 0)
            || self.tool.is_none()
        {
            return None;
        }
        self.resolver
            .recent_video_rank(text(&self.item, "id"), &self.settings, video?)
    }

    async fn speculate(&self, fresh: bool) -> Prepared {
        let video = VideoPolicy::new(&self.settings, &self.device);
        let minimum = self.recent_video_rank(video.as_ref());
        Prepared::new(if self.has_cached(video, 0, minimum).await {
            Ok(None)
        } else if let Some(tool) = &self.tool {
            self.online_speculative(tool, fresh).await.map(Some)
        } else {
            Err(anyhow::anyhow!("YouTube tools are not ready"))
        })
    }

    async fn online(&self, tool: &std::path::Path, fresh: bool) -> Result<Value> {
        let id = text(&self.item, "id");
        let url = format!("https://www.youtube.com/watch?v={id}");
        if self.item["youtube_live"] == true {
            return self
                .resolver
                .rejoin(tool, &url, &self.settings, &self.device)
                .await;
        }
        self.resolver
            .resolve(tool, &url, &self.settings, &self.device, fresh)
            .await
    }

    async fn online_speculative(&self, tool: &std::path::Path, fresh: bool) -> Result<Value> {
        let id = text(&self.item, "id");
        let url = format!("https://www.youtube.com/watch?v={id}");
        self.resolver
            .resolve_speculative(tool, &url, &self.settings, &self.device, fresh)
            .await
    }

    async fn immich(&self) -> Result<Loaded> {
        let epoch = self.photos.epoch();
        anyhow::ensure!(
            media_permitted(&self.item, &self.photos),
            "This Immich video is no longer available"
        );
        let url = self
            .photos
            .video(text(&self.item, "album"), text(&self.item, "id"))
            .await?;
        anyhow::ensure!(
            self.photos.epoch() == epoch,
            "Immich settings changed. Play the video again."
        );
        let mut media = json!({"video":null,"audio":null});
        // The proxy serves one muxed source. mpv also uses it for audio-only
        // playback, with video decoding disabled and no second preview stream.
        media[if self.settings["mode"] == "audio" {
            "audio"
        } else {
            "video"
        }] = json!({"url":url});
        Ok(Loaded {
            media,
            startup: None,
            pin: None,
            relay: None,
            cache_status: "streaming",
            bypass: false,
        })
    }

    async fn resolve(
        &self,
        start: Start,
        prefetched: Option<(Prefetch, bool)>,
        cancel: &CancellationToken,
        mut startup: Option<&mut Trace>,
        warm: &mut Option<WarmStart>,
    ) -> Outcome {
        if self.item["local"] == true {
            let Some(sample) = &self.local else {
                return Outcome::Failed(anyhow::anyhow!("The local sample is no longer available"));
            };
            let Some(path) = sample.path().to_str() else {
                return Outcome::Failed(anyhow::anyhow!("The sample path is not UTF-8"));
            };
            let mut media = json!({"video":null, "audio":null});
            if self.settings["mode"] == "audio" {
                media["audio"] = json!({"url":path});
                if self.scenes() {
                    media["preview_url"] = json!(path);
                }
            } else {
                let probe = tokio::select! { biased;
                    () = cancel.cancelled() => return Outcome::NeedTools,
                    probe = sample.probe() => probe,
                };
                match probe {
                    Some(Probe::Video {
                        codec,
                        width,
                        height,
                        fps,
                    }) => {
                        media["video"] = json!({
                            "url":path, "codec":codec, "width":width, "height":height, "fps":fps
                        });
                    }
                    Some(Probe::Audio) => media["audio"] = json!({"url":path}),
                    None => media["video"] = json!({"url":path}),
                }
            }
            if let Some(trace) = startup {
                trace.resolved(Source::Local);
            }
            return Outcome::Ready(Loaded {
                media,
                startup: None,
                pin: None,
                relay: None,
                cache_status: "",
                bypass: false,
            });
        }
        if live(&self.item) {
            if let Some(trace) = startup.as_deref_mut() {
                trace.begin_source();
            }
            let (endpoint, relay) = tokio::select! { biased;
                () = cancel.cancelled() => return Outcome::NeedTools,
                result = crate::live::open(&self.item) => match result {
                    Ok(source) => source,
                    Err(error) => return Outcome::Failed(error),
                },
            };
            if let Some(trace) = startup {
                trace.resolved(Source::Direct);
            }
            let mut media = json!({"video":null,"audio":null});
            media[if self.settings["mode"] == "audio" {
                "audio"
            } else {
                "video"
            }] = json!({"url":endpoint});
            return Outcome::Ready(Loaded {
                media,
                startup: None,
                pin: None,
                relay,
                cache_status: "",
                bypass: false,
            });
        }
        if immich(&self.item) {
            if let Some(trace) = startup.as_deref_mut() {
                trace.begin_source();
            }
            return tokio::select! { biased;
                () = cancel.cancelled() => Outcome::NeedTools,
                result = self.immich() => match result {
                    Ok(loaded) => {
                        if let Some(trace) = startup {
                            trace.resolved(Source::Direct);
                        }
                        Outcome::Ready(loaded)
                    }
                    Err(error) => Outcome::Failed(error),
                },
            };
        }
        if unavailable(&self.item) {
            return Outcome::Failed(anyhow::anyhow!(
                "This video is marked {} by YouTube",
                text(&self.item, "status")
            ));
        }
        let fresh = start == Start::Refresh;
        let known_live = self.item["youtube_live"] == true;
        let mut video = if fresh {
            None
        } else {
            VideoPolicy::new(&self.settings, &self.device)
        };
        let wants_video = video.is_some();
        let reselect = start == Start::Reselect && wants_video && self.tool.is_some();
        let exact = self.settings["prefer_fps"] != true
            && self.settings["max_height"].as_u64().unwrap_or_default() > 0;
        if !known_live
            && reselect
            && exact
            && let Some(hit) = self.cached(video.take(), 0, None, true, cancel).await
        {
            if let Some(trace) = startup {
                trace.resolved(Source::Cache);
            }
            return Outcome::Ready(hit);
        }
        let recent = if reselect {
            None
        } else {
            self.recent_video_rank(video.as_ref())
        };
        if !known_live
            && !fresh
            && !reselect
            && let Some(hit) = self.cached(video.take(), 0, recent, false, cancel).await
        {
            if let Some(trace) = startup {
                trace.resolved(Source::Cache);
            }
            return Outcome::Ready(hit);
        }
        let online = if let Some(tool) = &self.tool {
            Some(tokio::select! { biased;
                () = cancel.cancelled() => return Outcome::NeedTools,
                result = async {
                    let mut refresh = fresh;
                    if let Some((prefetched, queued)) = prefetched {
                        if let Some(trace) = startup.as_deref_mut() {
                            trace.begin_source();
                        }
                        if let Some(prepared) = prefetched.take().await {
                            if crate::startup::enabled() {
                                eprintln!(
                                    "lineup_profile handoff queued={queued} result={} age_ms={}",
                                    prepared.status(),
                                    prepared.at.elapsed().as_millis()
                                );
                            }
                            let source = if queued { Source::Queued } else { Source::Prepared };
                            let reusable = prepared.is_fresh();
                            match prepared.media {
                                Ok(Some(media)) if reusable => {
                                    return (source, Ok(media), prepared.warm);
                                }
                                Err(error) if queued && source::terminal_extraction(&error) => {
                                    // Play inherited this attempt, including its
                                    // genuine failure. A later Play can retry.
                                    return (source, Err(error), None);
                                }
                                Ok(None) => {}
                                Ok(Some(_)) => refresh = true, // Expired media.
                                // A failed extraction has no rejected media
                                // table. Retry the normal Fast path on Play.
                                Err(_) => refresh |= prepared.warming_attempted,
                            }
                        }
                    }
                    if let Some(trace) = startup.as_deref_mut() {
                        trace.begin_source();
                    }
                    (Source::Direct, self.online(tool, refresh).await, None)
                } => result,
            })
        } else {
            None
        };
        // Rechecking on a settings toggle must not hide an online rendition
        // behind an older cached choice. A candidate from recent metadata
        // may also have failed, so keep the full offline fallback in that case.
        let online_live = online
            .as_ref()
            .is_some_and(|(_, result, _)| result.as_ref().is_ok_and(|media| media["live"] == true));
        let online_video = online
            .as_ref()
            .and_then(|(_, result, _)| result.as_ref().ok())
            .map(|media| &media["video"])
            .filter(|track| !track.is_null());
        let replay_after_failure = online_video.is_none()
            && (recent.is_some() || (fresh && self.settings["prefer_fps"] == true));
        if !known_live
            && !online_live
            && (reselect || replay_after_failure)
            && let Some(video) = video.or_else(|| VideoPolicy::new(&self.settings, &self.device))
        {
            let minimum = online_video.and_then(|track| video.selected_rank(track));
            if let Some(hit) = self.cached(Some(video), 0, minimum, false, cancel).await {
                if let Some(trace) = startup {
                    trace.resolved(Source::Cache);
                }
                return Outcome::Ready(hit);
            }
        }
        // Honor video mode if the clip only has local audio: try video
        // online first, then use local audio if video was not available.
        if !known_live
            && !online_live
            && !fresh
            && wants_video
            && let Some(minimum) =
                audio_fallback(&self.settings, online.as_ref().map(|(_, r, _)| r))
            && let Some(mut hit) = self.cached(None, minimum, None, false, cancel).await
        {
            if let Some((_, Ok(mut media), _)) = online {
                // Resolution already supplied these; do not make a separate
                // discovery request just because playback uses local bytes.
                for field in ["item", "tracks", "tracks_full", "default_audio_id"] {
                    if let Some(value) = media.get_mut(field) {
                        hit.media[field] = value.take();
                    }
                }
            }
            if let Some(trace) = startup {
                trace.resolved(Source::Cache);
            }
            return Outcome::Ready(hit);
        }
        match online {
            Some((source, Ok(mut media), warmed)) => {
                let relay = if media["live"] == true {
                    let opened = tokio::select! { biased;
                        () = cancel.cancelled() => return Outcome::NeedTools,
                        opened = source::open_youtube_live(&media["video"]) => opened,
                    };
                    let (endpoint, relay) = match opened {
                        Ok(opened) => opened,
                        Err(error) => return Outcome::Failed(error),
                    };
                    // mpv and its diagnostics only see the loopback handle;
                    // the session alone retains signed URLs and request headers.
                    media["video"]["url"] = endpoint.into();
                    media["video"]["headers"].take();
                    if media["live_audio_only"] == true {
                        let mut audio = media["video"].take();
                        audio["codec"] = audio["audio_codec"].take();
                        media["audio"] = audio;
                    }
                    Some(relay)
                } else {
                    *warm = warmed;
                    None
                };
                if let Some(trace) = startup {
                    trace.resolved(source);
                }
                Outcome::Ready(Loaded {
                    media,
                    startup: None,
                    pin: None,
                    relay,
                    cache_status: "streaming",
                    bypass: false,
                })
            }
            Some((_, Err(error), _)) => Outcome::Failed(error),
            None => Outcome::NeedTools,
        }
    }
}

pub(super) fn coverage_policy(
    settings: &Value,
    device: &Value,
) -> (
    Replay,
    impl Fn(Kind, &Value) -> Option<u8> + Send + 'static + use<>,
) {
    // Use the configured video policy, not the previous clip's fallback tier.
    // Coverage measures offline replay, not whether an online lookup could
    // find a better audio match. Optional audio scenes do not affect it.
    let video = VideoPolicy::new(settings, device);
    let mode = if video.is_some() {
        Replay::Video
    } else {
        Replay::Audio
    };
    let settings = settings.clone();
    (mode, move |kind, track| {
        rank_track(mode, video.as_ref(), kind, track, &settings, 0)
    })
}

// A known default main track can stand in for an unlabeled original, but
// never outranks a track explicitly identified as the original.
const DEFAULT_MAIN_RANK: u8 = u8::MAX - 2;

fn original_first(settings: &Value) -> bool {
    settings["audio_preferences"]
        .get(0)
        .is_some_and(|preference| preference == "original")
}

fn audio_rank(track: &Value, settings: &Value) -> Option<u8> {
    let selection = text(track, "audio_track");
    let identity = if selection.is_empty() {
        text(track, "audio_identity")
    } else {
        selection
    };
    let requested = text(settings, "audio_track");
    if !requested.is_empty() {
        return (requested == identity).then_some(1);
    }
    if settings["audio_track"] == "" && !selection.is_empty() {
        return None; // Explicit Default, not a learned preference.
    }
    if selection.is_empty()
        && original_first(settings)
        && identity.ends_with("_main")
        && source::valid_audio_preference(identity)
    {
        return Some(DEFAULT_MAIN_RANK);
    }
    Some(
        source::audio_priority(&settings["audio_preferences"], identity)
            .unwrap_or_else(|| u8::from(selection.is_empty())),
    )
}

fn audio_fallback(settings: &Value, online: Option<&Result<Value>>) -> Option<u8> {
    match online {
        Some(Ok(media)) if media["video"].is_null() => {
            Some(audio_rank(&media["audio"], settings).unwrap_or_default())
        }
        Some(Ok(_)) => None,
        Some(Err(error))
            if source::terminal_extraction(error) && !source::blocks_speculation(error) =>
        {
            None
        }
        _ => Some(0),
    }
}

fn rank_track(
    mode: Replay,
    video: Option<&VideoPolicy>,
    kind: Kind,
    track: &Value,
    settings: &Value,
    minimum: u8,
) -> Option<u8> {
    if kind == Kind::Audio {
        if !audio_codec(text(track, "codec")) {
            return None;
        }
        return audio_rank(track, settings).filter(|score| *score >= minimum);
    }
    if kind == Kind::Combined {
        // A combined file provides default audio, not a selectable language.
        if minimum > 1
            || !text(settings, "audio_track").is_empty()
            || !audio_codec(text(track, "audio_codec"))
        {
            return None;
        }
        if !mode.is_video() {
            return Some(1);
        }
    }
    if mode == Replay::AudioScenes {
        return VideoPolicy::scene_codec(text(track, "codec")).then_some(0);
    }
    video?.track_priority(track)
}

pub(super) fn unavailable(item: &Value) -> bool {
    matches!(text(item, "status"), "private" | "deleted" | "unavailable")
}

pub(super) fn load_command(
    loaded: &mut Loaded,
    generation: u64,
    item: &Value,
    position: f64,
    paused: bool,
    settings: Value,
) -> Result<Value> {
    let media = &mut loaded.media;
    let mut headers = serde_json::Map::new();
    for kind in ["video", "audio"] {
        if let Some(map) = media[kind]["headers"].as_object() {
            for (name, value) in map {
                let header = name.to_ascii_lowercase();
                anyhow::ensure!(
                    headers.get(&header).is_none_or(|old| old == value),
                    "Selected tracks require conflicting request headers"
                );
                headers.insert(header, value.clone());
            }
        }
    }
    let storyboards = media
        .get_mut("storyboards")
        .map(Value::take)
        .unwrap_or_else(|| json!([]));
    let preview_url = media.get_mut("preview_url").map(Value::take);
    let preview_headers = media.get_mut("preview_headers").map(Value::take);
    let track = |kind: &str| media[kind]["url"].as_str().filter(|s| !s.is_empty());
    anyhow::ensure!(
        track("video").is_some() || track("audio").is_some(),
        "No playable media track was supplied"
    );
    let separate_audio = track("audio").is_some();
    let audio = &media[if separate_audio { "audio" } else { "video" }];
    let warmed =
        position == 0. && media["video"]["warmed"] == true && media["audio"]["warmed"] == true;
    Ok(
        json!({"op":"load", "generation":generation, "video":track("video"), "audio":track("audio"),
        "warmed":warmed, "video_mime":media["video"]["warm_mime"], "audio_mime":audio["warm_mime"],
        "video_width":media["video"]["width"], "video_height":media["video"]["height"], "video_fps":media["video"]["fps"],
        "video_codec":media["video"]["codec"], "audio_label":audio["audio_label"], "audio_language":audio["language"],
        "audio_identity":audio["audio_identity"],
        "audio_codec":audio[if separate_audio { "codec" } else { "audio_codec" }],
        "headers":headers, "start":position, "settings":settings, "item":PublicItem(item), "paused":paused,
        "live_max_pixels":if live(item) { crate::live::max_pixels() } else { 0 },
        "storyboards":storyboards, "preview_url":preview_url, "preview_headers":preview_headers,
        "cache_status":loaded.cache_status}),
    )
}

pub(super) fn diagnostic(error: &anyhow::Error) -> String {
    // Resolver diagnostics are user-facing, but never echo an upstream URL or a tool path.
    let message = error.to_string();
    let message = message.lines().next().unwrap_or_default();
    if message.contains("://") || message.contains("/tmp/") || message.contains("Authorization:") {
        "Could not open this media source. Check the connection and try Play again.".into()
    } else {
        message
            .chars()
            .filter(|c| !c.is_control())
            .take(350)
            .collect()
    }
}

pub(super) fn local_item(path: &std::path::Path) -> Result<Value> {
    let title = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("The sample filename is not UTF-8")?;
    Ok(
        json!({"id":"local", "key":crate::library::key(), "title":title, "channel":"",
        "thumbnail":"", "duration":0, "start":0, "status":"queued", "local":true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_override_is_audio_without_changing_user_preference() {
        let settings = json!({"mode":"video", "max_height":1080});
        assert_eq!(
            effective(&settings, &json!({"display":false}), Tier::Default)["mode"],
            "audio"
        );
        assert_eq!(
            effective(&settings, &json!({"display":true}), Tier::Height(720))["max_height"],
            720
        );
        assert_eq!(settings["max_height"], 1080);
        assert_eq!(
            effective(
                &json!({"mode":"video","max_height":480}),
                &json!({"display":true}),
                Tier::Height(720)
            )["max_height"],
            480
        );
    }

    #[test]
    fn coverage_policy_tracks_display_mode_and_configured_quality() {
        let settings = json!({"mode":"video", "max_height":480});
        let mut device = json!({"display":true, "max_height":720, "fps":30});
        let low = json!({"codec":"avc1", "height":480, "width":854, "fps":30});
        let high = json!({"codec":"avc1", "height":720, "width":1280, "fps":30});
        let (mode, rank) = coverage_policy(&settings, &device);
        assert!(matches!(mode, Replay::Video));
        assert!(rank(Kind::Video, &low).is_some());
        assert!(rank(Kind::Video, &high).is_none());

        device["display"] = json!(false);
        let (mode, rank) = coverage_policy(&settings, &device);
        assert!(matches!(mode, Replay::Audio));
        assert!(rank(Kind::Video, &low).is_none());
        assert!(rank(Kind::Audio, &json!({"codec":"opus"})).is_some());
    }

    #[test]
    fn cache_honors_manual_and_default_audio_over_learned_languages() {
        let spanish = json!({"codec":"opus","audio_track":"audio_es_dub"});
        let english = json!({"codec":"opus","audio_identity":"audio_en_original"});
        let mut settings = json!({
            "audio_track": "audio_es_dub",
            "audio_preferences": ["original", "audio_fr_dub"]
        });
        let rank = |track: &Value, settings: &Value| {
            rank_track(Replay::Audio, None, Kind::Audio, track, settings, 0)
        };
        assert!(rank(&spanish, &settings).is_some());
        assert!(rank(&english, &settings).is_none());
        settings["audio_track"] = "audio_en_original".into();
        assert!(rank(&english, &settings).is_some());
        assert!(rank(&spanish, &settings).is_none());

        let muxed = json!({"codec":"avc1", "audio_codec":"opus","height":360,"width":640,"fps":30});
        let video = VideoPolicy::new(&json!({"mode":"video"}), &json!({"display":true}));
        assert!(
            rank_track(
                Replay::Video,
                video.as_ref(),
                Kind::Combined,
                &muxed,
                &settings,
                0
            )
            .is_none()
        );
        settings["audio_track"] = "".into();
        settings["audio_preferences"] = json!([]);
        assert!(rank(&english, &settings).is_some());
        assert!(rank(&spanish, &settings).is_none());

        // The same muxed file can supply default audio without a display.
        let (_, audio_only) = coverage_policy(&settings, &Value::Null);
        assert!(audio_only(Kind::Combined, &muxed).is_some());
        assert!(audio_only(Kind::Video, &muxed).is_none());
        assert!(rank_track(Replay::Audio, None, Kind::Combined, &muxed, &settings, 2).is_none());
    }

    #[test]
    fn offline_replay_uses_unmatched_audio_without_discarding_language_order() {
        let settings = json!({"audio_preferences":["audio_fr-ca_dub", "audio_es_dub"]});
        let french_canadian = json!({"codec":"opus","audio_identity":"audio_fr-ca_dub"});
        let french = json!({"codec":"opus","audio_track":"audio_fr_dub"});
        let spanish = json!({"codec":"opus","audio_track":"audio_es_dub"});
        let german = json!({"codec":"opus","audio_track":"audio_de_dub"});
        let old_default = json!({"codec":"opus"});
        let (_, coverage) = coverage_policy(&settings, &Value::Null);
        let offline = |track: &Value| coverage(Kind::Audio, track).unwrap();
        assert_eq!(offline(&french_canadian), u8::MAX);
        assert!(offline(&french_canadian) > offline(&french));
        assert!(offline(&french) > offline(&spanish));
        assert!(offline(&spanish) > offline(&old_default));
        assert!(offline(&old_default) > offline(&german));
    }

    #[test]
    fn original_prefers_cached_default_main_without_guessing_opaque_identities() {
        let mut settings = json!({"audio_preferences":["original", "audio_es_dub"]});
        let default = |id| json!({"codec":"opus", "audio_identity":id});
        let original = default("audio_fr_original");
        let rank = |track: &Value, settings: &Value| audio_rank(track, settings).unwrap();
        for id in ["audio_en_main", "audio_und_main"] {
            let main = default(id);
            assert!(rank(&original, &settings) > rank(&main, &settings));
            assert!(rank(&main, &settings) > rank(&default("audio_es_dub"), &settings));
        }
        for id in [
            "",
            "legacy-main",
            "audio_en_dub",
            "audio_en_auto",
            "audio_en_description",
            "audio_en_secondary",
        ] {
            assert_eq!(rank(&default(id), &settings), rank(&json!({}), &settings));
        }
        let non_default = json!({"codec":"opus", "audio_track":"audio_en_main"});
        assert!(rank(&default("audio_en_main"), &settings) > rank(&non_default, &settings));

        settings["audio_preferences"] = json!(["audio_es_dub", "original"]);
        assert!(rank(&default("audio_es_dub"), &settings) > rank(&original, &settings));
    }

    #[test]
    fn audio_fallback_keeps_online_video_and_does_not_replace_a_better_online_language() {
        let settings = json!({"audio_preferences":["audio_fr-ca_dub", "audio_es_dub"]});
        let online_video = Ok(json!({"video": {}, "audio":{"audio_identity":"audio_es_dub"}}));
        assert_eq!(audio_fallback(&settings, Some(&online_video)), None);

        let online_audio = Ok(json!({"audio":{"audio_identity":"audio_es_dub"}}));
        let minimum = audio_fallback(&settings, Some(&online_audio)).unwrap();
        let accepts = |track: &Value, minimum| {
            rank_track(Replay::Audio, None, Kind::Audio, track, &settings, minimum).is_some()
        };
        let default = json!({"codec":"opus","audio_identity":"audio_en_original"});
        assert!(!accepts(&default, minimum));
        assert!(accepts(
            &json!({"codec":"opus","audio_track":"audio_fr_dub"}),
            minimum
        ));
        assert!(accepts(&default, audio_fallback(&settings, None).unwrap()));
    }

    #[test]
    fn replay_checks_stream_kind_and_device_policy_before_selecting() {
        let device = json!({
            "display":true, "recommended":"video", "max_height":1080, "display_height":720,
            "fps":60, "codecs":[{"name":"vp9", "status":"advertised", "hardware":true}],
        });
        let auto = VideoPolicy::new(&json!({"mode":"auto", "max_height":540}), &device);
        let explicit = VideoPolicy::new(&json!({"mode":"video"}), &device);
        let software = VideoPolicy::new(&json!({"mode":"auto", "hwdec":false}), &device);
        let mut track = json!({
            "codec":"avc1.4d401f", "audio_codec":"mp4a.40.2", "height":480, "width":854, "fps":30,
        });
        let video = |policy, kind, track: &Value| {
            rank_track(Replay::Video, policy, kind, track, &Value::Null, 0).is_some()
        };
        assert!(video(auto.as_ref(), Kind::Combined, &track));
        assert!(!video(None, Kind::Combined, &track));
        track["width"] = json!(1280);
        assert!(!video(auto.as_ref(), Kind::Combined, &track));
        track["width"] = json!(854);
        track["fps"] = json!(60);
        assert!(video(auto.as_ref(), Kind::Combined, &track));
        assert!(!video(software.as_ref(), Kind::Combined, &track));
        track["codec"] = json!("vp09.00");
        assert!(!video(auto.as_ref(), Kind::Combined, &track));
        assert!(video(explicit.as_ref(), Kind::Combined, &track));
        track["codec"] = json!("vp09.02");
        assert!(!video(explicit.as_ref(), Kind::Combined, &track));
        track["codec"] = json!("avc1");
        track["height"] = json!(1080);
        assert!(!video(explicit.as_ref(), Kind::Combined, &track));
        track["height"] = json!(480);
        track["audio_codec"] = json!("unknown");
        assert!(!video(explicit.as_ref(), Kind::Combined, &track));
        assert!(video(explicit.as_ref(), Kind::Video, &track));
        assert!(
            rank_track(
                Replay::Audio,
                None,
                Kind::Audio,
                &json!({"codec":"opus"}),
                &Value::Null,
                0,
            )
            .is_some()
        );
        assert!(
            rank_track(
                Replay::Audio,
                None,
                Kind::Audio,
                &json!({"codec":"unknown"}),
                &Value::Null,
                0,
            )
            .is_none()
        );
    }
}

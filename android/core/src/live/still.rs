use std::{
    fs,
    future::pending,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use bytes::Bytes;
use serde_json::{Value, json};
use tempfile::TempPath;
use tokio::{
    task::{JoinHandle, spawn_blocking},
    time::{Instant, sleep_until, timeout},
};

use super::{jpeg, onvif, stream};

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_AUTOMATIC_FAILURES: u8 = 3;
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;

/// One fallback session. Neither the authenticated snapshot endpoint nor any
/// image obtained here is persisted by the live source.
struct Still {
    source: onvif::Snapshot,
    failures: u8,
}

impl Still {
    async fn open(address: &str) -> Result<Self> {
        let source = timeout(LOOKUP_TIMEOUT, async {
            let url = stream::camera(address).await?;
            onvif::discover(&url)
                .await
                .context("No snapshot available.")
        })
        .await
        .context("Camera did not respond to ONVIF in time")??;
        Ok(Self {
            source,
            failures: 0,
        })
    }

    async fn refresh(&mut self) -> Result<Bytes> {
        let result = timeout(CAPTURE_TIMEOUT, async {
            let image = self.source.fetch().await?;
            spawn_blocking(move || jpeg::resize_jpeg(&image, (960, 540), MAX_SNAPSHOT_BYTES))
                .await
                .ok()?
        })
        .await
        .ok()
        .flatten();
        if result.is_some() {
            self.failures = 0;
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        result.context("Snapshot capture failed.")
    }

    /// Automatic refreshes back off and then stop. A manual refresh can
    /// still succeed after a disconnect and restore the normal cadence.
    fn next_refresh(&self, seconds: u64) -> Option<Duration> {
        (self.failures < MAX_AUTOMATIC_FAILURES)
            .then(|| Duration::from_secs((seconds.clamp(5, 300) << self.failures).min(300)))
    }
}

struct Selected {
    key: String,
    address: String,
    seconds: u64,
    playing: bool,
}

#[derive(Default)]
struct Fallback {
    source: Option<Still>,
    looked_up: bool,
    started: Option<Instant>,
    due: Option<(Instant, bool)>,
    manual: bool,
    task: Option<JoinHandle<Capture>>,
}

impl Fallback {
    fn schedule(&mut self, selected: &Selected) {
        if self.task.is_some() || self.due.is_some_and(|(_, manual)| manual) {
            return;
        }
        let interval = self.interval(selected);
        self.due = if !selected.playing {
            None
        } else if !self.looked_up {
            Some((Instant::now(), false))
        } else {
            interval
                .zip(self.started)
                .map(|(interval, started)| (started + interval, false))
        };
    }

    fn interval(&self, selected: &Selected) -> Option<Duration> {
        self.source.as_ref()?.next_refresh(selected.seconds)
    }
}

impl Drop for Fallback {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct Capture {
    source: Option<Still>,
    frame: Option<TempPath>,
}

async fn capture(mut source: Option<Still>, address: Option<String>, dir: PathBuf) -> Capture {
    if let Some(address) = address {
        source = Still::open(&address).await.ok();
    }
    let frame = if let Some(source) = &mut source
        && let Ok(image) = source.refresh().await
    {
        let path = spawn_blocking(move || stage(&dir, &image))
            .await
            .ok()
            .and_then(Result::ok);
        if path.is_none() {
            // Disk errors should not cause periodic attempts forever either.
            source.failures = MAX_AUTOMATIC_FAILURES;
        }
        path
    } else {
        None
    };
    Capture { source, frame }
}

fn stage(dir: &Path, image: &Bytes) -> Result<TempPath> {
    fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new().suffix(".jpg").tempfile_in(dir)?;
    file.write_all(image)?;
    Ok(file.into_temp_path())
}

/// Owns the current RTSP fallback, its refresh job and the staged display
/// image. `event` is cancellation-safe when polled alongside actor commands.
pub(crate) struct Stills {
    dir: PathBuf,
    selected: Option<Selected>,
    fallback: Option<Fallback>,
    frame: Option<TempPath>,
    token: u64,
}

impl Stills {
    pub(crate) fn new(dir: &Path) -> Self {
        let dir = dir.join("live-stills");
        // Clear only the private staging directory, including after process death.
        let _ = fs::remove_dir_all(&dir);
        Self {
            dir,
            selected: None,
            fallback: None,
            frame: None,
            token: 0,
        }
    }

    fn reset(&mut self) {
        self.fallback = None;
        self.frame = None;
        self.selected = None;
    }

    pub(crate) fn follow(&mut self, effects: &Value) {
        let transport = effects["transport"]["op"].as_str().unwrap_or_default();
        if transport == "stop" {
            self.reset();
            return;
        }
        let plan = &effects["plan"];
        if plan.is_object() {
            let item = &plan["current"];
            let (Some(key), Some(address)) = (item["key"].as_str(), item["stream_url"].as_str())
            else {
                self.reset();
                return;
            };
            if item["provider"] != "live"
                || plan["mode"] == "audio"
                || !address.starts_with("rtsp://")
            {
                self.reset();
                return;
            }
            if plan["restart"] == true
                || self
                    .selected
                    .as_ref()
                    .is_none_or(|old| old.key != key || old.address != address)
            {
                self.reset();
                self.selected = Some(Selected {
                    key: key.to_owned(),
                    address: address.to_owned(),
                    seconds: stream::still_seconds(item),
                    playing: plan["play"] == true,
                });
            } else if let Some(selected) = &mut self.selected {
                selected.seconds = stream::still_seconds(item);
                selected.playing = plan["play"] == true;
            }
        } else if let Some(selected) = &mut self.selected {
            selected.playing = match transport {
                "pause" => false,
                "resume" => true,
                "toggle" => !selected.playing,
                _ => return,
            };
        }
        if let Some(selected) = self.selected.as_ref()
            && let Some(fallback) = &mut self.fallback
        {
            fallback.schedule(selected);
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.fallback.is_some()
    }

    pub(crate) fn failed(&mut self, command: &Value) -> bool {
        if command["code"] == "audio_track_unavailable" {
            return false;
        }
        let Some(selected) = self.selected.as_ref().filter(|s| command["key"] == s.key) else {
            return false;
        };
        if self.fallback.is_none() {
            let mut fallback = Fallback::default();
            fallback.schedule(selected);
            self.fallback = Some(fallback);
        }
        true
    }

    pub(crate) fn refresh(&mut self) -> Result<()> {
        let fallback = self.fallback.as_mut().context("No snapshot available.")?;
        if fallback.task.is_some() {
            fallback.manual = true;
        } else {
            fallback.due = Some((Instant::now(), true));
        }
        Ok(())
    }

    pub(crate) async fn event(&mut self) -> Value {
        let (Some(selected), Some(fallback)) = (self.selected.as_ref(), self.fallback.as_mut())
        else {
            return pending().await;
        };
        loop {
            if let Some(task) = &mut fallback.task {
                let result = task.await;
                fallback.task = None;
                let manual = std::mem::take(&mut fallback.manual);
                let frame = result.ok().and_then(|capture| {
                    fallback.source = capture.source;
                    capture.frame
                });
                let interval = fallback.interval(selected);
                if let Some((started, interval)) = fallback.started.zip(interval) {
                    // Measure from capture start, but never let a slow camera
                    // cause a series of immediate catch-up refreshes.
                    fallback.started =
                        Some(started.max(Instant::now() + Duration::from_secs(2) - interval));
                }
                fallback.schedule(selected);
                if !selected.playing && !manual {
                    continue;
                }
                let interval = interval.map(|d| d.as_secs());
                let Some(frame) = frame else {
                    return json!({"still":{
                        "key":selected.key,
                        "failed":true,
                        "unavailable":self.frame.is_none(),
                        "interval":interval,
                    }});
                };
                let path: &Path = frame.as_ref();
                self.token = self.token.wrapping_add(1);
                let at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let effect = json!({"still":{
                    "key":selected.key,"path":path,"token":self.token,"at":at,"interval":interval,
                }});
                self.frame = Some(frame);
                return effect;
            }
            let Some((due, manual)) = fallback.due else {
                return pending().await;
            };
            sleep_until(due).await;
            fallback.due = None;
            fallback.started = Some(Instant::now());
            fallback.looked_up = true;
            let source = fallback.source.take();
            let address = source.is_none().then(|| selected.address.clone());
            fallback.manual = manual;
            fallback.task = Some(tokio::spawn(capture(source, address, self.dir.clone())));
        }
    }
}

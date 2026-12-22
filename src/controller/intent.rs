use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{Controller, NEXT_PRIORITY, Phase, Prefetch, Status, Tier, media, playlists, queue};
use crate::{
    library::{number, text, youtube},
    source,
};

pub(super) enum Target {
    Paste,
    Entry(String),
    Resume(String),
    Next(String),
}

impl Target {
    fn key(&self) -> Option<&str> {
        match self {
            Self::Paste => None,
            Self::Entry(key) | Self::Resume(key) | Self::Next(key) => Some(key),
        }
    }
}

pub(super) struct Intent {
    // Stable playback key, not the live-queue alias or a list position.
    playlist: String,
    target: Target,
    pub job: Prefetch,
}

impl Intent {
    pub fn take_for(slot: &mut Option<Self>, playlist: &str, item: &Value) -> Option<Prefetch> {
        if slot.as_ref().is_some_and(|intent| {
            intent.playlist == playlist
                && intent.target.key().is_none_or(|key| item["key"] == key)
                && intent.job.matches(item)
        }) {
            slot.take().map(|intent| intent.job)
        } else {
            None
        }
    }

    fn valid(&self, controller: &Controller) -> bool {
        let Ok(items) = controller
            .lib
            .items_view(queue::list_selector(&self.playlist))
        else {
            return false;
        };
        let item = match &self.target {
            Target::Paste => return true,
            Target::Entry(key) => items.iter().find(|item| item["key"] == *key),
            Target::Resume(_) => controller.resume_candidate(&self.playlist),
            Target::Next(_) if self.playlist == controller.lib.active_playlist => {
                controller.order.next_item(&controller.lib, false)
            }
            Target::Next(_) => None,
        };
        item.is_some_and(|item| {
            self.target.key().is_some_and(|key| item["key"] == key)
                && self.job.matches(item)
                && eligible(item)
        })
    }
}

fn eligible(item: &Value) -> bool {
    youtube(item) && source::video_id(text(item, "id")) && !media::unavailable(item)
}

impl Controller {
    pub(super) fn resume_candidate(&self, playlist: &str) -> Option<&Value> {
        if playlist == self.lib.active_playlist {
            // Same selection as Play: the current clip, or the next playable
            // entry when no current clip is selected.
            self.current()
                .or_else(|| self.order.next_item(&self.lib, false))
        } else {
            playlists::tv_playlist_entry(&self.lib, playlist)
        }
    }

    pub(super) fn preload(&mut self, command: &Value) -> Result<()> {
        let playlist = command["playlist"].as_str().context("Choose a playlist")?;
        let selector = queue::list_selector(playlist);
        let items = self.lib.items_view(selector)?;
        let playlist = self.lib.playlist_key(selector);
        let candidate = if let Some(url) = command["url"].as_str() {
            ensure!(command["key"].is_null(), "Choose a clip or a link");
            let link = source::parse(url, false)?;
            ensure!(link["list"] != true, "Choose an individual YouTube clip");
            let item = queue::youtube_entry(&self.lib, text(&link, "id"), number(&link, "start"));
            Some((Target::Paste, item))
        } else if let Some(key) = command["key"].as_str() {
            let item = items
                .iter()
                .find(|item| item["key"] == key)
                .context("Entry missing")?;
            Some((Target::Entry(key.to_owned()), item.clone()))
        } else {
            self.resume_candidate(playlist)
                .map(|item| (Target::Resume(text(item, "key").to_owned()), item.clone()))
        };
        // A delayed TV hint older than this request must not replace it.
        let playlist = playlist.to_owned();
        self.focus_prefetch_at = None;
        self.prepare_intent(playlist, candidate);
        Ok(())
    }

    pub(super) fn revalidate_intent(&mut self) {
        if self
            .preview_job
            .as_ref()
            .is_some_and(|intent| !intent.valid(self))
        {
            self.preview_job = None;
        }
    }

    fn can_start_intent(&self) -> bool {
        if self.tool.is_none()
            || !self.can_prefetch()
            || self.source_loading.is_some()
            || self.seek.is_some()
            || self.prefetch.as_ref().is_some_and(Prefetch::is_running)
            || self.imports.iter().any(queue::Import::is_running)
        {
            return false;
        }
        self.phase != Phase::Loaded
            || self.paused
            || (self.player.status() == Some(Status::Playing)
                && self.usage_time >= 2.
                && (self.prefetch.is_none()
                    || self
                        .skips
                        .playable_remaining(self.position(), self.player.duration())
                        > NEXT_PRIORITY))
    }

    pub(super) fn prepare_intent(&mut self, playlist: String, candidate: Option<(Target, Value)>) {
        let Some((target, item)) = candidate else {
            self.preview_job = None;
            return;
        };
        let warm = !matches!(&target, Target::Next(_));
        if !warm
            && self
                .preview_job
                .as_ref()
                .is_some_and(|intent| !matches!(&intent.target, Target::Next(_)))
        {
            // Passive queue edits must never displace a user hint.
            return;
        }
        if !eligible(&item)
            || (self.phase.wants_media()
                && self
                    .current()
                    .is_some_and(|current| current["id"] == item["id"]))
            || (playlist == self.lib.active_playlist
                && self.prefetch.as_ref().is_some_and(|job| job.matches(&item)))
        {
            self.preview_job = None;
            return;
        }
        let id = text(&item, "id");
        let allowed = self.can_start_intent();
        let prior = if let Some(intent) = &mut self.preview_job
            && intent.job.reusable_for(id)
        {
            if allowed && warm && matches!(&intent.target, Target::Next(_)) {
                self.preview_job.take().map(|intent| intent.job)
            } else {
                // Same media; the latest authoritative location owns the work.
                intent.playlist = playlist;
                intent.target = target;
                return;
            }
        } else {
            self.preview_job = None;
            None
        };
        if allowed {
            let input = self.input(item, Tier::Default);
            self.preview_job = Some(Intent {
                playlist,
                target,
                job: Prefetch::intent(input, warm, prior),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{cache::Cache, immich::Photos, library::entry};

    #[tokio::test]
    async fn moving_an_entry_does_not_transfer_an_old_playlists_intent() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        let item = entry("0123456789A", 0.);
        let input = media::Input {
            cache: cache.clone(),
            photos: Photos::default(),
            resolver: source::Resolver::default(),
            lock: Default::default(),
            tool: None,
            item: item.clone(),
            local: None,
            settings: json!({"mode":"audio"}),
            device: Value::Null,
        };
        let mut pending = Some(Intent {
            playlist: "before-move".into(),
            target: Target::Entry(text(&item, "key").to_owned()),
            job: Prefetch::intent(input, true, None),
        });
        let copy = entry("0123456789A", 0.);
        assert!(Intent::take_for(&mut pending, "after-move", &item).is_none());
        assert!(Intent::take_for(&mut pending, "before-move", &copy).is_none());
        assert!(Intent::take_for(&mut pending, "before-move", &item).is_some());
        cache.shutdown().await.unwrap();
    }
}

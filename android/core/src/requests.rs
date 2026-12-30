//! Long-running work is correlated by request, never by the current queue item.
//! Neither a slow extractor nor a live relay can hold up the control channel.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::task::{AbortHandle, JoinSet};

use crate::{Reply, immich, live, queue::Queue, youtube};

#[derive(Default)]
pub(super) struct Calls {
    sequence: u32,
    pending: HashMap<u32, Pending>,
}

struct Pending {
    reply: Reply,
    preview: Option<youtube::Link>,
}

impl Calls {
    pub fn start(&mut self, mut command: Value, reply: Reply, queue: &Queue) -> Option<Value> {
        self.pending.retain(|_, pending| !pending.reply.is_closed());
        if self.pending.len() >= 32 {
            let _ = reply.send(Err("Player busy".into()));
            return None;
        }
        let preview = match prepare(&mut command, queue) {
            Ok(preview) => preview,
            Err(error) => {
                let _ = reply.send(Err(error.to_string()));
                return None;
            }
        };
        self.sequence = self.sequence.wrapping_add(1);
        self.pending
            .insert(self.sequence, Pending { reply, preview });
        Some(json!({"rpc":{"token":self.sequence,"command":command}}))
    }

    pub fn finish(&mut self, mut response: Value) {
        let Some(token) = response["token"].as_u64() else {
            return;
        };
        if let Some(Pending { reply, preview }) = self.pending.remove(&(token as u32)) {
            let result = response["result"].take();
            let response = if let Some(link) = preview {
                // Metadata is optional: even an offline preview can enqueue a valid URL.
                Ok(preview_result(link, result))
            } else if let Some(error) = result["error"].as_str().filter(|s| !s.is_empty())
                && !result["status"].is_number()
            {
                Err(error.to_owned())
            } else {
                Ok(result)
            };
            let _ = reply.send(response);
        }
    }
}

// Only public descriptive fields cross the HTTP boundary. Use the original
// parsed link for identity and seek time, not the extractor's current item.
fn preview_result(link: youtube::Link, mut metadata: Value) -> Value {
    if link.list {
        return json!({
            "list":true, "playlist_id":link.id,
            "title":metadata["title"].as_str().unwrap_or("YouTube playlist"),
            "author":metadata["author"], "count":metadata["count"]
        });
    }
    let mut item = json!({
        "id":link.id, "start":link.start,
        "title":metadata["title"].as_str().unwrap_or(&link.id),
        "channel":metadata["channel"].as_str().unwrap_or_default(),
        "duration":metadata["duration"].as_f64().unwrap_or_default(),
        "thumbnail":metadata["thumbnail"].as_str().map_or_else(
            || format!("https://i.ytimg.com/vi/{}/hqdefault.jpg",link.id),
            str::to_owned)
    });
    for key in ["upload_date", "view_count", "like_count", "dislike_count"] {
        if !metadata[key].is_null() {
            item[key] = metadata[key].take();
        }
    }
    json!({"list":false,"item":item})
}

fn prepare(command: &mut Value, queue: &Queue) -> Result<Option<youtube::Link>> {
    match command["op"].as_str() {
        Some("preview") => {
            let link = youtube::parse_link(
                command["url"].as_str().unwrap_or_default(),
                command["playlist"] == true,
            )?;
            *command = json!({"op":"preview","id":link.id,"list":link.list});
            return Ok(Some(link));
        }
        Some("preload") => {
            let item = if command["url"].is_null() {
                let item = queue.preload_item(
                    command["key"].as_str().unwrap_or_default(),
                    command["playlist"].as_str().unwrap_or_default(),
                )?;
                if item.is_null() {
                    *command = json!({"op":"prime"});
                    return Ok(None);
                }
                item
            } else {
                let link = youtube::parse_link(command["url"].as_str().unwrap_or_default(), false)?;
                ensure!(!link.list, "Expected a video");
                let mut item = json!({"id":link.id, "start":link.start});
                queue.apply_source_preferences(&mut item);
                item
            };
            ensure!(
                item["id"].as_str().is_some_and(youtube::video_id),
                "Expected a YouTube video"
            );
            *command = json!({"op":"preload","item":item});
        }
        _ => {}
    }
    Ok(None)
}

type Source = (Value, Option<live::Playback>);
type Completion = (u64, Result<Source>);

#[derive(Default)]
pub(super) struct Sources {
    tasks: JoinSet<Completion>,
    checks: JoinSet<String>,
    monitors: HashMap<u64, AbortHandle>,
    // Leases must outlive resolution, but not a stop or a superseded prefetch.
    leases: HashMap<u64, (String, AbortHandle, Option<live::Playback>)>,
}

impl Sources {
    pub fn start(&mut self, photos: &immich::Photos, mut request: Value) {
        let token = request["token"].as_u64().unwrap_or_default();
        let item = request["item"].take();
        let key = item["key"].as_str().unwrap_or_default().to_owned();
        self.revoke(|id| id == key);
        let backend = photos.clone();
        if item["provider"] == "immich" {
            let backend = backend.clone();
            let key = key.clone();
            let field = |k: &str| item[k].as_str().unwrap_or_default().to_owned();
            let (album, id, scope) = (field("album"), field("id"), field("scope"));
            let monitor = self.checks.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    if let Err(error) = backend.check_video(&scope, &album, &id).await
                        && matches!(
                            error.downcast_ref::<immich::Error>(),
                            Some(
                                immich::Error::Denied
                                    | immich::Error::Changed
                                    | immich::Error::Missing
                            )
                        )
                    {
                        break key;
                    }
                }
            });
            self.monitors.insert(token, monitor);
        }
        let task = self.tasks.spawn(async move {
            let source = tokio::time::timeout(Duration::from_secs(30), resolve(backend, item))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Media source timed out")));
            (token, source)
        });
        self.leases.insert(token, (key, task, None));
    }

    pub fn cancel(&mut self, token: u64) {
        if let Some(job) = self.monitors.remove(&token) {
            job.abort();
        }
        if let Some((_, task, _)) = self.leases.remove(&token) {
            task.abort();
        }
    }

    fn revoke(&mut self, discard: impl Fn(&str) -> bool) {
        self.leases.retain(|token, (id, task, _)| {
            if discard(id) {
                if let Some(job) = self.monitors.remove(token) {
                    job.abort();
                }
                task.abort();
                false
            } else {
                true
            }
        });
    }

    pub fn follow(&mut self, effects: &Value) {
        let plan = &effects["plan"];
        if effects["transport"]["op"] == "stop" {
            self.revoke(|_| true);
        } else if plan.is_object() {
            self.revoke(|key| plan["current"]["key"] != key && plan["next"]["key"] != key);
        }
    }

    pub async fn ready(&mut self) -> Result<Value, String> {
        loop {
            let done = tokio::select! {
                Some(done)=self.checks.join_next(), if !self.checks.is_empty() => {
                    if let Ok(key)=done{return Err(key);}
                    continue;
                }
                Some(done)=self.tasks.join_next(), if !self.tasks.is_empty() => done,
                else=>return std::future::pending().await,
            };
            let Ok((token, response)) = done else {
                continue;
            };
            let Some((_, _, lease)) = self.leases.get_mut(&token) else {
                continue;
            };
            let result = match response {
                Ok((media, playback)) => {
                    *lease = playback;
                    media
                }
                Err(error) => json!({"error":error.to_string()}),
            };
            return Ok(json!({"source":{"token":token,"result":result}}));
        }
    }
}

async fn resolve(photos: immich::Photos, item: Value) -> Result<Source> {
    let id = item["id"].as_str().context("Missing media ID")?;
    if item["provider"] == "immich" {
        let album = item["album"].as_str().context("Missing album")?;
        ensure!(
            photos.permits(item["scope"].as_str().unwrap_or_default(), album),
            "Immich access changed"
        );
        let url = photos.video(album, id).await?;
        Ok((
            json!({"id":id,"title":item["title"],"video":url,"audio":"","immich":true}),
            None,
        ))
    } else {
        let url = item["stream_url"]
            .as_str()
            .context("Missing stream address")?;
        let playback = live::resolve_playback(url).await?;
        let mut media = playback.media();
        media["id"] = json!(id);
        media["title"] = item["title"].clone();
        Ok((media, Some(playback)))
    }
}

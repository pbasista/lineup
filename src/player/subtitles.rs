use std::{io, path::Path};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::Mpv;

#[derive(Default)]
pub(super) struct Subtitles {
    track: Option<i64>,
    id: String,
    label: String,
    pending: Option<Pending>,
    next: Option<Choice>,
}

struct Choice {
    id: String,
    path: String,
    label: String,
}

struct Pending {
    choice: Choice,
    request: u64,
    step: Step,
}

enum Step {
    Remove,
    Add,
    Verify,
}

pub(super) async fn report(tx: &mpsc::Sender<Value>, generation: u64, id: &str, error: &str) {
    let _ = tx
        .send(json!({"event":"subtitle", "generation":generation, "id":id, "error":error}))
        .await;
}

fn local_vtt(path: &str) -> Option<String> {
    let path = Path::new(path);
    if !(path.is_absolute()
        && path.extension().is_some_and(|ext| ext == "vtt")
        && path.symlink_metadata().is_ok_and(|meta| meta.is_file()))
    {
        return None;
    }
    // mpv reports the normalized name in track-list. Use the same absolute
    // name for the command and lookup, including when runtime is a symlink.
    path.canonicalize()
        .ok()?
        .into_os_string()
        .into_string()
        .ok()
}

impl Subtitles {
    pub(super) fn selected_label(&self, track: &Value) -> Option<(&str, &str)> {
        (track["id"]
            .as_i64()
            .is_some_and(|id| self.track == Some(id)))
        .then_some((self.id.as_str(), self.label.as_str()))
    }

    pub(super) async fn select(
        &mut self,
        command: &Value,
        mpv: &mut Mpv,
        generation: u64,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        let id = command["id"].as_str().unwrap_or_default();
        let path = match (command["id"].as_str(), command["path"].as_str()) {
            (Some(""), Some("")) => Some(String::new()),
            (Some(_), Some(path)) if !id.is_empty() => local_vtt(path),
            _ => None,
        };
        let Some(path) = path else {
            report(tx, generation, id, "Expected a local WebVTT subtitle file").await;
            return Ok(());
        };
        let choice = Choice {
            id: id.into(),
            path,
            label: command["label"].as_str().unwrap_or_default().into(),
        };
        if self.pending.is_some() {
            // Serialize changes to the current file, keeping only the latest
            // choice if the user switches faster than mpv can open the file.
            self.next = Some(choice);
            return Ok(());
        }
        self.start(choice, mpv, generation, tx).await
    }

    async fn start(
        &mut self,
        choice: Choice,
        mpv: &mut Mpv,
        generation: u64,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        if let Some(track) = self.track {
            self.send(choice, Step::Remove, json!(["sub-remove", track]), mpv)
                .await
        } else {
            self.add(choice, mpv, generation, tx).await
        }
    }

    async fn add(
        &mut self,
        choice: Choice,
        mpv: &mut Mpv,
        generation: u64,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<()> {
        if choice.path.is_empty() {
            report(tx, generation, &choice.id, "").await;
            return Ok(());
        }
        // Native track selection updates the VO even when paused. There is no
        // shell, filter graph, playback restart, or change to pause state.
        let command = json!(["sub-add", choice.path, "select"]);
        self.send(choice, Step::Add, command, mpv).await
    }

    async fn send(
        &mut self,
        choice: Choice,
        step: Step,
        command: Value,
        mpv: &mut Mpv,
    ) -> io::Result<()> {
        let request = mpv.send(command).await?;
        self.pending = Some(Pending {
            choice,
            request,
            step,
        });
        Ok(())
    }

    pub(super) async fn reply(
        &mut self,
        message: &Value,
        mpv: &mut Mpv,
        generation: u64,
        tx: &mpsc::Sender<Value>,
    ) -> io::Result<bool> {
        let Some(Pending { choice, step, .. }) = self
            .pending
            .take_if(|pending| message["request_id"].as_u64() == Some(pending.request))
        else {
            return Ok(false);
        };
        let success = message["error"] == "success";
        let error = match step {
            Step::Remove if !success => "mpv could not remove the previous subtitles",
            Step::Remove => {
                self.track = None;
                self.id.clear();
                self.label.clear();
                let choice = self.next.take().unwrap_or(choice);
                self.add(choice, mpv, generation, tx).await?;
                return Ok(true);
            }
            Step::Add if !success => "mpv could not open the WebVTT subtitle file",
            Step::Add => {
                // sub-add replies without returning the track ID. Query it
                // explicitly rather than racing the track-list observer.
                self.send(
                    choice,
                    Step::Verify,
                    json!(["get_property", "track-list"]),
                    mpv,
                )
                .await?;
                return Ok(true);
            }
            Step::Verify => {
                let track = message["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|t| t["type"] == "sub" && t["external-filename"] == choice.path);
                self.track = track.and_then(|t| t["id"].as_i64());
                if success && self.track.is_some() && track.is_some_and(|t| t["selected"] == true) {
                    choice.id.as_str().clone_into(&mut self.id);
                    self.label = choice.label;
                    ""
                } else {
                    self.id.clear();
                    self.label.clear();
                    "mpv could not select the WebVTT subtitle track"
                }
            }
        };
        if let Some(next) = self.next.take() {
            self.start(next, mpv, generation, tx).await?;
        } else {
            report(tx, generation, &choice.id, error).await;
        }
        Ok(true)
    }
}

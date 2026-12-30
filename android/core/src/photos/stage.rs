use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use bytes::Bytes;
use serde_json::Value;
use tempfile::{NamedTempFile, TempPath};
use tokio::time::{Instant, timeout_at};

use crate::immich::{self, Photos};

const MAX_FRAME: usize = 12 * 1024 * 1024;
const FRAME_TIME: Duration = Duration::from_secs(12);
const IMAGE_TIME: Duration = Duration::from_secs(5);

pub(super) async fn open(data: &Path) -> Result<PathBuf> {
    let dir = data.join("photo-stage");
    tokio::task::spawn_blocking(move || {
        super::cache::private_dir(&dir)?;
        // Staging is only valid for a live native plan. Recover any files left
        // behind if Android killed the service between plans.
        for item in fs::read_dir(&dir)? {
            let item = item?;
            if !item.file_type()?.is_dir() {
                fs::remove_file(item.path())?;
            }
        }
        Ok(dir)
    })
    .await?
}

#[derive(Default)]
pub(super) struct Frame {
    images: Vec<(usize, TempPath, immich::AssetPermit)>,
}

impl Frame {
    pub(super) fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.images.iter().map(|(index, _, _)| *index)
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &Path> + '_ {
        self.images.iter().map(|(_, file, _)| file.as_ref())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    pub(super) fn revoked(&self) -> bool {
        self.images.iter().any(|(_, _, permit)| permit.revoked())
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        if !self.images.is_empty() {
            let images = std::mem::take(&mut self.images);
            // File removal is also off the queue actor. A native plan can only
            // hold paths until the next token, and checks its token after decode.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || drop(images));
            }
        }
    }
}

pub(super) async fn load(
    backend: Photos,
    dir: PathBuf,
    epoch: u64,
    assets: Vec<(usize, Value)>,
) -> Frame {
    let mut frame = Frame::default();
    let budget = MAX_FRAME / assets.len().max(1);
    let deadline = Instant::now() + FRAME_TIME;
    for (index, asset) in assets {
        if Instant::now() >= deadline {
            break;
        }
        let album = asset["album"].as_str().unwrap_or_default();
        let id = asset["id"].as_str().unwrap_or_default();
        let preview = asset["type"] == "image";
        // A prefetched reference may have been removed or edited since the show
        // was prepared. Do not stage a different rendition under the old plan.
        let Ok(Ok(permit)) = timeout_at(deadline, backend.asset_permit(epoch, &asset)).await else {
            continue;
        };
        for rendition in [preview, !preview] {
            let until = deadline.min(Instant::now() + IMAGE_TIME);
            if let Ok(Ok(bytes)) = timeout_at(until, backend.image(album, id, rendition)).await
                && bytes.len() <= budget
                && immich::image_type(&bytes).is_some()
                && !permit.revoked()
            {
                if let Ok(Ok(file)) = tokio::task::spawn_blocking({
                    let dir = dir.clone();
                    move || write_image(&dir, bytes)
                })
                .await
                {
                    frame.images.push((index, file, permit));
                }
                break;
            }
        }
    }
    frame
}

fn write_image(dir: &Path, bytes: Bytes) -> Result<TempPath> {
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(&bytes)?;
    Ok(file.into_temp_path())
}

use super::*;
use crate::{
    library_model::{entry, portability as exchange},
    live as camera,
};

impl Queue {
    pub(super) fn export(&self, command: &Value) -> Result<String> {
        let format = required(command, "format")?;
        ensure!(
            matches!(format, "json" | "m3u"),
            "Choose json or m3u export"
        );
        exchange::export(
            &self.library,
            text(command, "key"),
            format == "m3u",
            commands::youtube_item,
            video_id,
            immich_reference,
        )
    }

    pub(super) fn import_text(&mut self, command: &Value, effects: &mut Effects) -> Result<()> {
        let data = exchange::import_text(
            command["text"]
                .as_str()
                .context("Supply a JSON or M3U playlist document")?,
        );
        ensure!(data.len() <= 2 * 1024 * 1024, "Import too large");
        let confirm = flag(command, "confirm")?;
        effects.receipt = Some(exchange::import(
            &mut self.library,
            data,
            confirm,
            &command["_immich_import"],
            exchange::ImportReaders {
                youtube: |item, start| {
                    if !commands::youtube_item(item) {
                        return None;
                    }
                    let id = text(item, "id");
                    let mut clip = entry(id, start);
                    clip["title"] = json!(title(text(item, "title"), id, 400));
                    Some(clip)
                },
                link: |line| {
                    let link = parse_link(line, false)?;
                    Ok((!link.list).then(|| entry(&link.id, link.start)))
                },
                immich_reference,
                immich: |asset, trusted, start| {
                    let (album, id) = (text(asset, "album"), text(asset, "id"));
                    json!({"provider":"immich","key":key(),"id":id,"album":album,
                        "scope":trusted["scope"],"title":title(text(asset,"title"),"Immich video",400),
                        "channel":"Immich","duration":number(asset,"duration"),"start":start,"status":"queued",
                        "thumbnail":format!("/api/photos/image/{album}/{id}")})
                },
                preserve_still_seconds: |item, seconds| {
                    item.get("still_seconds").is_some()
                        && camera::validate_still_seconds(seconds).is_ok()
                },
                limit_to_capacity: true,
            },
        )?);
        effects.dirty = confirm;
        Ok(())
    }
}

fn immich_reference(item: &Value) -> Option<(&str, &str)> {
    let (album, id) = (text(item, "album"), text(item, "id"));
    let valid = |id: &str| {
        !id.is_empty()
            && id.len() <= 128
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    (item["provider"] == "immich" && valid(album) && valid(id)).then_some((album, id))
}

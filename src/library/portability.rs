use std::{collections::HashMap, fmt::Write};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{LIMIT, Library, MAX_PLAYLISTS, live, number, renamed, text};

pub(crate) fn import_text(data: &str) -> &str {
    data.trim_start_matches('\u{feff}').trim()
}

pub(crate) fn import_document(data: &str) -> Result<Value> {
    let doc: Value = serde_json::from_str(data)?;
    ensure!(doc["version"] == 1, "Unsupported playlist version");
    Ok(doc)
}

fn import_live(url: &str, title: &str) -> Option<Value> {
    crate::live::item(crate::live::parse(url).ok()??, title).ok()
}

fn line_control(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

type ImmichReference = fn(&Value) -> Option<(&str, &str)>;

pub(crate) fn export(
    library: &Library,
    key: &str,
    m3u: bool,
    youtube: fn(&Value) -> bool,
    video_id: fn(&str) -> bool,
    immich_reference: ImmichReference,
) -> Result<String> {
    let lists = library
        .playlists
        .iter()
        .filter(|list| key.is_empty() || list.key == key);
    ensure!(
        key.is_empty() || lists.clone().next().is_some(),
        "Playlist not found"
    );
    if m3u {
        let mut data = String::from("#EXTM3U\n");
        for item in lists.flat_map(|list| library.saved_items(list)) {
            if youtube(item) {
                let id = text(item, "id");
                ensure!(video_id(id), "Invalid saved YouTube video ID");
                writeln!(
                    data,
                    "https://www.youtube.com/watch?v={id}&t={}",
                    number(item, "start")
                )
                .expect("writing to String cannot fail");
            } else if live(item) && item["local"] != true {
                // Flatten the display title, never the address or credentials.
                let url = text(item, "stream_url");
                ensure!(
                    !url.is_empty()
                        && !url.trim_start().starts_with('#')
                        && !url.chars().any(line_control),
                    "Invalid saved stream address"
                );
                data.push_str("#EXTINF:-1,");
                data.extend(
                    text(item, "title")
                        .chars()
                        .map(|c| if line_control(c) { ' ' } else { c }),
                );
                data.push('\n');
                data.push_str(url);
                data.push('\n');
            }
        }
        return Ok(data);
    }
    let lists = lists.map(|list| {
        let items: Vec<_> = library.saved_items(list).iter().filter_map(|item| {
            if youtube(item) {
                Some(json!({"provider":"youtube","id":item["id"],"title":item["title"],"start":item["start"]}))
            } else if item["local"] == true {
                None
            } else if live(item) {
                Some(json!({"provider":"live","title":item["title"],"stream_url":item["stream_url"],
                    "still_seconds":crate::live::still_seconds(item)}))
            } else {
                immich_reference(item).map(|(album, id)| json!({"provider":"immich","album":album,"id":id,"start":item["start"]}))
            }
        }).collect();
        json!({"name":list.name,"items":items})
    }).collect::<Vec<_>>();
    Ok(serde_json::to_string_pretty(
        &json!({"version":1,"playlists":lists}),
    )?)
}

pub(crate) struct ImportReaders {
    pub(crate) youtube: fn(&Value, f64) -> Option<Value>,
    pub(crate) link: fn(&str) -> Result<Option<Value>>,
    pub(crate) immich_reference: ImmichReference,
    pub(crate) immich: fn(&Value, &Value, f64) -> Value,
    pub(crate) preserve_still_seconds: fn(&Value, u64) -> bool,
    // Android bounds conversions by remaining capacity as it parses; Linux
    // distinguishes a document exceeding LIMIT from a full destination.
    pub(crate) limit_to_capacity: bool,
}

pub(crate) fn import(
    library: &mut Library,
    data: &str,
    confirm: bool,
    trusted_photos: &Value,
    readers: ImportReaders,
) -> Result<Value> {
    let data = import_text(data);
    let mut incoming = Vec::new();
    let (mut valid, mut invalid) = (0, 0);
    let max_lists = MAX_PLAYLISTS.saturating_sub(library.playlists.len());
    let max_items = if readers.limit_to_capacity {
        LIMIT.saturating_sub(library.size())
    } else {
        LIMIT
    };
    let mut push = |items: &mut Vec<Value>, clip: Option<Value>| -> Result<()> {
        if let Some(clip) = clip {
            valid += 1;
            ensure!(
                valid <= max_items,
                if readers.limit_to_capacity {
                    "Library is full"
                } else {
                    "Import too large"
                }
            );
            items.push(clip);
        } else {
            invalid += 1;
        }
        Ok(())
    };
    if data.starts_with('{') {
        let doc = import_document(data)?;
        let lists = doc["playlists"].as_array().context("Missing playlists")?;
        if readers.limit_to_capacity {
            ensure!(lists.len() <= max_lists, "Library is full");
        }
        let assets: HashMap<_, _> = trusted_photos["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|asset| asset["type"] == "video")
            .map(|asset| ((text(asset, "album"), text(asset, "id")), asset))
            .collect();
        for list in lists {
            let name = renamed(text(list, "name"))?;
            let mut items = Vec::new();
            for item in list["items"].as_array().context("Missing items")? {
                let start = number(item, "start").clamp(0., 365. * 86400.);
                let clip = if live(item) {
                    import_live(text(item, "stream_url"), text(item, "title")).map(|mut clip| {
                        let seconds = crate::live::still_seconds(item);
                        if (readers.preserve_still_seconds)(item, seconds) {
                            clip["still_seconds"] = json!(seconds);
                        }
                        clip
                    })
                } else if item["provider"] == "immich" {
                    (readers.immich_reference)(item)
                        .and_then(|reference| assets.get(&reference))
                        .map(|asset| (readers.immich)(asset, trusted_photos, start))
                } else {
                    (readers.youtube)(item, start)
                };
                push(&mut items, clip)?;
            }
            incoming.push((name, items));
        }
    } else {
        if readers.limit_to_capacity {
            ensure!(max_lists > 0, "Library is full");
        }
        let mut items = Vec::new();
        let mut title = "";
        for line in data.lines().map(str::trim) {
            if let Some(info) = line.strip_prefix("#EXTINF:") {
                title = info.split_once(',').map_or("", |(_, title)| title);
            } else if !line.is_empty() && !line.starts_with('#') {
                let name = std::mem::take(&mut title);
                let clip = (readers.link)(line).unwrap_or_else(|_| import_live(line, name));
                push(&mut items, clip)?;
            }
        }
        incoming.push(("Imported".into(), items));
    }
    if !readers.limit_to_capacity {
        library.check_capacity(incoming.len(), valid)?;
    }
    let names = incoming.iter().map(|(name, _)| name).collect::<Vec<_>>();
    let receipt = json!({"names":names,"valid":valid,"invalid":invalid});
    if confirm {
        ensure!(valid > 0, "No valid videos");
        for (name, items) in incoming {
            library.add_list(&name, items)?;
        }
    }
    Ok(receipt)
}

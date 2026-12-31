use serde_json::{Map, Value, json};

use super::super::backend::{
    KodiMusicSelection, WebState,
    catalog::{Playlist, playlists},
    linux_only, music, number, text,
};
use super::{
    Params, RpcError, RpcResult, View,
    files::{Sort, Target, clean_label},
    view,
};

// Fixed FNV-1a, not Rust's version-dependent default hash. Keys cannot contain
// NUL. Keep IDs positive: pykodi drops zero-valued filters and detail IDs.
fn id(playlist: &str, clip: &str) -> i32 {
    let mut hash = 0xcbf29ce484222325_u64;
    for b in playlist.bytes().chain([0]).chain(clip.bytes()) {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x100000001b3);
    }
    (hash % i32::MAX as u64) as i32 + 1
}

fn numeric(value: &Value) -> RpcResult<i32> {
    value
        .as_u64()
        .and_then(|n| i32::try_from(n).ok())
        .ok_or(RpcError::Params)
}

fn unique<T>(mut matches: impl Iterator<Item = T>) -> RpcResult<T> {
    let found = matches.next().ok_or(RpcError::Params)?;
    if matches.next().is_some() {
        return Err(RpcError::Params);
    }
    Ok(found)
}

#[derive(Clone, Copy)]
struct Song<'a> {
    playlist: Playlist<'a>,
    item: &'a Value,
    track: usize,
}

impl<'a> Song<'a> {
    fn key(self) -> &'a str {
        text(self.item, "key")
    }

    fn id(self) -> i32 {
        id(self.playlist.key, self.key())
    }
}

fn songs(playlist: Playlist<'_>) -> impl Iterator<Item = Song<'_>> {
    playlist.clips().enumerate().map(move |(index, item)| Song {
        playlist,
        item,
        track: index + 1,
    })
}

fn album(view: View<'_>, wanted: i32) -> RpcResult<Playlist<'_>> {
    unique(playlists(view.0).filter(|playlist| id(playlist.key, "") == wanted))
}

fn song(view: View<'_>, wanted: i32) -> RpcResult<Song<'_>> {
    unique(
        playlists(view.0)
            .flat_map(songs)
            .filter(|song| song.id() == wanted),
    )
}

fn item_identity<'a>(
    view: View<'a>,
    item: &Map<String, Value>,
) -> RpcResult<Option<(Playlist<'a>, Option<&'a str>)>> {
    if let Some(value) = item.get("albumid") {
        if item.len() == 1 {
            return Ok(Some((album(view, numeric(value)?)?, None)));
        }
        return Err(RpcError::Params);
    }
    if let Some(value) = item.get("songid") {
        if item.len() == 1 {
            let song = song(view, numeric(value)?)?;
            return Ok(Some((song.playlist, Some(song.key()))));
        }
        return Err(RpcError::Params);
    }
    Ok(None)
}

pub(super) fn target<'a>(
    view: View<'a>,
    item: &Map<String, Value>,
) -> RpcResult<Option<Target<'a>>> {
    item_identity(view, item)?
        .map(|(playlist, clip)| playlist.select(view, clip))
        .transpose()
}

pub(super) fn stage(web: &WebState, view: View<'_>, item: &Value) -> RpcResult<Value> {
    let item = item.as_object().ok_or(RpcError::Params)?;
    let (playlist, clip) = item_identity(view, item)?.ok_or(RpcError::Params)?;
    if playlist.clips().next().is_none() {
        return Err(RpcError::Failed);
    }
    let mut selection = music(web).lock().unwrap();
    if selection.is_some() {
        return Err(RpcError::Failed);
    }
    *selection = Some(KodiMusicSelection {
        playlist: playlist.key.to_owned(),
        clip: clip.map(str::to_owned),
    });
    Ok(json!("OK"))
}

pub(super) fn staged_target<'a>(web: &WebState, view: View<'a>) -> RpcResult<Target<'a>> {
    let selection = music(web).lock().unwrap();
    let selection = selection.as_ref().ok_or(RpcError::Failed)?;
    let playlist = unique(playlists(view.0).filter(|playlist| playlist.key == selection.playlist))?;
    playlist.select(view, selection.clip.as_deref())
}

enum Row<'a> {
    Album(Playlist<'a>),
    Song(Song<'a>),
}

fn album_name(playlist: Playlist<'_>) -> &str {
    if playlist.name.is_empty() {
        "Playlist"
    } else {
        playlist.name
    }
}

impl<'a> Row<'a> {
    fn label(&self) -> &'a str {
        match self {
            Self::Album(playlist) => album_name(*playlist),
            Self::Song(song) => match text(song.item, "title") {
                "" => text(song.item, "id"),
                title => title,
            },
        }
    }

    fn key(&self) -> &'a str {
        match self {
            Self::Album(playlist) => playlist.key,
            Self::Song(song) => song.key(),
        }
    }

    fn duration(&self) -> f64 {
        match self {
            Self::Album(_) => 0.0,
            Self::Song(song) => number(song.item, "duration"),
        }
    }

    fn render(&self, fields: &[&str]) -> Value {
        match self {
            Self::Album(playlist) => {
                let label = clean_label(self.label());
                let mut row = json!({"albumid":id(playlist.key, ""),"label":label});
                if fields.contains(&"title") {
                    row["title"] = Value::String(label);
                }
                if fields.contains(&"art") || fields.contains(&"thumbnail") {
                    let mut cover = playlist
                        .clips()
                        .next()
                        .map(|clip| view::item(clip, &["art", "thumbnail"]));
                    if fields.contains(&"art") {
                        row["art"] = cover
                            .as_mut()
                            .map_or_else(|| json!({}), |cover| cover["art"].take());
                    }
                    if fields.contains(&"thumbnail")
                        && let Some(mut cover) = cover
                    {
                        row["thumbnail"] = cover["thumbnail"].take();
                    }
                }
                row
            }
            Self::Song(song) => {
                let mut row = view::item(song.item, fields);
                row.as_object_mut().unwrap().remove("type");
                row["songid"] = json!(song.id());
                for &field in fields {
                    match field {
                        "albumid" => row[field] = json!(id(song.playlist.key, "")),
                        "album" => row[field] = json!(clean_label(album_name(song.playlist))),
                        "track" => row[field] = json!(song.track),
                        _ => {}
                    }
                }
                row
            }
        }
    }
}

pub(super) fn browse(view: View<'_>, params: &Params<'_>) -> RpcResult<Value> {
    let mut fields = params.fields()?;
    fields.retain(|&field| field != "file");
    let filter = params
        .get("filter")
        .and_then(Value::as_object)
        .filter(|filter| !filter.is_empty());
    let (field, mut rows) = match params.method.name {
        "AudioLibrary.GetAlbumDetails" => {
            let row = Row::Album(album(view, numeric(params.value("albumid"))?)?);
            return Ok(json!({"albumdetails":row.render(&fields)}));
        }
        "AudioLibrary.GetSongDetails" => {
            let row = Row::Song(song(view, numeric(params.value("songid"))?)?);
            return Ok(json!({"songdetails":row.render(&fields)}));
        }
        "AudioLibrary.GetAlbums" if filter.is_none() => (
            "albums",
            playlists(view.0).map(Row::Album).collect::<Vec<_>>(),
        ),
        "AudioLibrary.GetSongs" => {
            let rows = if let Some(filter) = filter {
                let id = filter
                    .get("albumid")
                    .filter(|_| filter.len() == 1)
                    .ok_or(RpcError::Params)?;
                songs(album(view, numeric(id)?)?).map(Row::Song).collect()
            } else {
                playlists(view.0).flat_map(songs).map(Row::Song).collect()
            };
            ("songs", rows)
        }
        _ => return Err(RpcError::Params),
    };
    let sort = Sort::parse(params.value("sort"))?;
    let total = rows.len();
    let (start, end) = view::limits(params.value("limits"), total)?;
    if start < end {
        sort.apply(&mut rows, |row| row.label(), |row| row.key(), Row::duration);
    }
    let entries: Vec<_> = rows[start..end]
        .iter()
        .map(|row| row.render(&fields))
        .collect();
    Ok(json!({"limits":{"start":start,"end":end,"total":total},(field):entries}))
}

linux_only! {
#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::Snapshot;

    #[test]
    fn colliding_public_album_ids_do_not_resolve() {
        let clip = json!({"key":"one","id":"abcdefghijk"});
        let mut state = json!({"active_playlist":"1q5q05","queue":[clip],"playlists":[
            {"key":"1q5q05","name":"First","items":[clip]}
        ]});
        let item = json!({"albumid":187964903});
        let item = item.as_object().unwrap();
        assert_eq!(
            target(View(&Snapshot::from_json(state.clone())), item)
                .unwrap()
                .unwrap()
                .key,
            "one"
        );
        state["playlists"].as_array_mut().unwrap().push(
            json!({"key":"13zeleh","name":"Second","items":[{"key":"two","id":"bcdefghijkl"}]}),
        );
        assert_eq!(
            target(View(&Snapshot::from_json(state)), item).err(),
            Some(RpcError::Params)
        );
    }
}
}

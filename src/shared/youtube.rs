use anyhow::{Result, bail, ensure};
use serde::Serialize;
use url::Url;

#[path = "youtube_policy.rs"]
pub(crate) mod policy;

pub(super) const MAX_URL: usize = 8192;
const PLAYLIST_TITLE_LIMIT: usize = 120;

pub(crate) fn clean_playlist_title(value: &str) -> Option<String> {
    let mut title = String::new();
    let mut len = 0;
    for c in value.chars() {
        let c = if c.is_whitespace() {
            if title.is_empty() || title.ends_with(' ') {
                continue;
            }
            ' '
        } else if c.is_control() {
            continue;
        } else {
            c
        };
        title.push(c);
        len += 1;
        if len == PLAYLIST_TITLE_LIMIT {
            break;
        }
    }
    if title.ends_with(' ') {
        title.pop();
    }
    (!title.is_empty()).then_some(title)
}

pub(crate) fn playlist_import_name(mut title: String, owner: Option<String>) -> String {
    let Some(mut owner) = owner else {
        return title;
    };
    const SEPARATOR: &str = " - ";
    if title == owner
        || title
            .strip_prefix(owner.as_str())
            .is_some_and(|rest| rest.starts_with(SEPARATOR))
    {
        return title;
    }

    fn truncate(text: &mut String, limit: usize) {
        if let Some((end, _)) = text.char_indices().nth(limit) {
            text.truncate(text[..end].trim_end().len());
        }
    }
    // Keep the title visible even if the library appends a collision suffix.
    let budget = PLAYLIST_TITLE_LIMIT - SEPARATOR.len();
    let title_room = title
        .chars()
        .take(budget / 2)
        .count()
        .max(" (999)".len() + 1);
    truncate(&mut owner, budget - title_room);
    truncate(&mut title, budget - owner.chars().count());
    owner.push_str(SEPARATOR);
    owner.push_str(&title);
    owner
}

#[derive(Serialize)]
pub(crate) struct Link {
    pub(crate) id: String,
    pub(crate) start: f64,
    pub(crate) list: bool,
    pub(crate) url: String,
}

fn token(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn video_id(value: &str) -> bool {
    value.len() == 11 && token(value)
}

pub(super) fn playlist_id(value: &str) -> bool {
    value == "RDMM"
        || (value.len() <= 128
            && token(value)
            && [
                "PL", "RD", "UU", "OLAK5uy_", "FL", "LL", "UL", "PU", "TL", "EC",
            ]
            .iter()
            .any(|prefix| {
                value
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.len() >= 10)
            }))
}

fn seconds(value: &str) -> Option<f64> {
    fn decimal(value: &str) -> Option<f64> {
        (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            .then(|| value.parse::<f64>().ok())?
    }
    let total = if let Some(total) = decimal(value) {
        total
    } else {
        let mut total = 0.0;
        let mut previous = 3601;
        let mut start = 0;
        for (i, b) in value.bytes().enumerate() {
            let unit = match b {
                b'0'..=b'9' | b'.' => continue,
                b'h' => 3600,
                b'm' => 60,
                b's' => 1,
                _ => return None,
            };
            if unit >= previous {
                return None;
            }
            total += decimal(&value[start..i])? * f64::from(unit);
            previous = unit;
            start = i + 1;
        }
        if start == 0 || start != value.len() {
            return None;
        }
        total
    };
    (total <= 365.0 * 24.0 * 3600.0).then_some(total)
}

pub(crate) fn parse_link(input: &str, entire_playlist: bool) -> Result<Link> {
    let input = input.trim();
    ensure!(
        input.len() <= MAX_URL
            && !input.contains(['\\', '@'])
            && !input.bytes().any(|b| b.is_ascii_control()),
        "Invalid YouTube URL"
    );
    let url = Url::parse(input).map_err(|_| anyhow::anyhow!("Enter a complete YouTube URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "Invalid YouTube URL"
    );
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let (path_id, is_playlist_path) = match url.host_str() {
        Some("youtu.be") => (path.strip_prefix('/'), false),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com") => {
            match path {
                "/watch" => (None, false),
                "/playlist" => (None, true),
                _ => {
                    let id = ["/shorts/", "/live/", "/embed/"]
                        .iter()
                        .find_map(|prefix| path.strip_prefix(prefix));
                    ensure!(id.is_some(), "Unsupported YouTube link");
                    (id, false)
                }
            }
        }
        _ => bail!("Only YouTube links are supported"),
    };
    let (mut video, mut list, mut t, mut start, mut time_continue) = (None, None, None, None, None);
    for (name, value) in url.query_pairs() {
        let field = match name.as_ref() {
            "v" => &mut video,
            "list" => &mut list,
            "t" => &mut t,
            "start" => &mut start,
            "time_continue" => &mut time_continue,
            _ => continue,
        };
        ensure!(
            field.replace(value).is_none(),
            "Duplicate YouTube link parameter"
        );
    }
    let video = if is_playlist_path {
        None
    } else if let Some(id) = path_id {
        ensure!(video_id(id), "Invalid YouTube video ID");
        Some(id)
    } else {
        video.as_deref()
    };
    if is_playlist_path || entire_playlist || video.is_none() {
        let id = list
            .as_deref()
            .filter(|id| playlist_id(id))
            .ok_or_else(|| anyhow::anyhow!("Link does not contain a supported YouTube playlist"))?;
        return Ok(Link {
            id: id.into(),
            start: 0.0,
            list: true,
            url: format!("https://www.youtube.com/playlist?list={id}"),
        });
    }
    let id = video
        .filter(|id| video_id(id))
        .ok_or_else(|| anyhow::anyhow!("Invalid YouTube video ID"))?;
    let start = t
        .as_deref()
        .or(start.as_deref())
        .or(time_continue.as_deref())
        .or_else(|| url.fragment().and_then(|f| f.strip_prefix("t=")))
        .map(|value| seconds(value).ok_or_else(|| anyhow::anyhow!("Invalid YouTube start time")))
        .transpose()?
        .unwrap_or(0.0);
    let mut url = format!("https://www.youtube.com/watch?v={id}");
    if start > 0.0 {
        use std::fmt::Write;
        write!(url, "&t={start}").expect("writing to String cannot fail");
    }
    Ok(Link {
        id: id.into(),
        start,
        list: false,
        url,
    })
}

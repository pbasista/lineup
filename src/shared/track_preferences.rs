use serde_json::Value;

use super::{Platform, language_tag};

pub(crate) const PREFERENCE_LIMIT: usize = 8;

fn language(platform: Platform, tag: &str) -> bool {
    match platform {
        Platform::Linux => {
            language_tag(tag).is_some() && !tag.bytes().any(|b| b.is_ascii_uppercase())
        }
        // Keep accepting IDs stored by older Android versions.
        Platform::Android => {
            tag.len() <= 64
                && tag.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
        }
    }
}

pub(crate) fn audio(platform: Platform, id: &str) -> Option<(&str, &str, bool)> {
    let track = id.strip_prefix("audio_")?;
    let plain = track.strip_suffix("_drc");
    let (tag, role) = plain.unwrap_or(track).split_once('_')?;
    match role {
        "main" | "original" | "dub" | "auto" | "description" | "secondary"
            if language(platform, tag) =>
        {
            Some((tag, role, plain.is_some()))
        }
        _ => None,
    }
}

fn subtitle_parts(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix("sub_")?.split_once('_')
}

fn subtitle(platform: Platform, id: &str) -> Option<(&str, &str)> {
    let (kind, tag) = subtitle_parts(id)?;
    (matches!(kind, "manual" | "auto" | "translated") && language(platform, tag))
        .then_some((kind, tag))
}

pub(crate) fn valid_audio(platform: Platform, id: &str) -> bool {
    id == "original" || audio(platform, id).is_some()
}

pub(crate) fn valid_subtitle(platform: Platform, id: &str) -> bool {
    subtitle(platform, id).is_some()
}

pub(super) fn valid_list(value: &Value, valid: impl Fn(&str) -> bool) -> bool {
    value.as_array().is_some_and(|items| {
        items.len() <= PREFERENCE_LIMIT
            && items.iter().enumerate().all(|(index, item)| {
                item.as_str().is_some_and(&valid) && !items[..index].contains(item)
            })
    })
}

/// Move an already validated preference to the front of the persisted list.
pub(crate) fn promote(preferences: &mut Value, id: &str) -> bool {
    let items = preferences.as_array_mut().expect("validated preferences");
    match items.iter().position(|item| item == id) {
        Some(0) => false,
        Some(index) => {
            items[..=index].rotate_right(1);
            true
        }
        None => {
            items.truncate(PREFERENCE_LIMIT - 1);
            items.insert(0, id.into());
            true
        }
    }
}

pub(crate) fn region(want: &str, have: &str) -> Option<u8> {
    if want == have {
        return Some(0);
    }
    let (base, wanted) = want.split_once('-').unwrap_or((want, ""));
    let (other, available) = have.split_once('-').unwrap_or((have, ""));
    if base == "und" || other != base {
        return None;
    }
    fn script(tail: &str) -> Option<&str> {
        tail.split('-')
            .next()
            .filter(|part| part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()))
    }
    match (script(wanted), script(available)) {
        (Some(a), Some(b)) => (a == b).then_some(1),
        (Some(_), None) => Some(2),
        // Prefer the generic language to a different regional variant when
        // a preference doesn't specify a writing system.
        _ if available.is_empty() => Some(1),
        _ => Some(2),
    }
}

// Even the weakest allowed match for a preference should beat the next one.
fn priority(preferences: &Value, distance: impl Fn(&str) -> Option<u8>) -> Option<u8> {
    preferences
        .as_array()?
        .iter()
        .take(PREFERENCE_LIMIT)
        .enumerate()
        .find_map(|(index, want)| Some(u8::MAX - 30 * index as u8 - distance(want.as_str()?)?))
}

pub(crate) fn audio_priority(
    preferences: &Value,
    (tag, role, drc): (&str, &str, bool),
) -> Option<u8> {
    priority(preferences, |want| {
        if want == "original" {
            return (role == "original").then_some(u8::from(drc));
        }
        let (language, kind, stable) = audio(Platform::Linux, want)?;
        let variant = region(language, tag)?;
        let difference = match role {
            r if r == kind => 0,
            "original" => 1,
            "main" => 2,
            "dub" => 3,
            "auto" => 4,
            // Never opt into narration or commentary as a language fallback.
            _ => return None,
        };
        Some(variant * 10 + difference * 2 + u8::from(stable != drc))
    })
}

pub(crate) fn audio_target(preferences: &Value, has_dubs: bool) -> u8 {
    priority(preferences, |want| {
        let (tag, role, drc) = audio(Platform::Linux, want)?;
        // A single unlabeled/default stream is not evidence of a missing dub.
        (tag != "und" && (drc || has_dubs || !matches!(role, "main" | "original"))).then_some(0)
    })
    .unwrap_or_default()
}

pub(crate) fn preferred_subtitle<'a>(
    platform: Platform,
    preferences: &Value,
    tracks: impl Iterator<Item = &'a Value>,
) -> Option<(u8, &'a Value)> {
    if preferences.as_array()?.is_empty() {
        return None;
    }
    let mut best = None;
    for (score, track) in tracks.filter_map(|track| {
        let id = track["id"].as_str()?;
        let (kind, tag) = match platform {
            Platform::Linux => subtitle(platform, id)?,
            Platform::Android => subtitle_parts(id)?,
        };
        let score = priority(preferences, |want| match platform {
            Platform::Linux => {
                let (source, language) = subtitle(platform, want)?;
                let difference = match kind {
                    k if k == source => 0,
                    "manual" => 1,
                    "auto" => 2,
                    _ => 3,
                };
                Some(region(language, tag)? * 4 + difference)
            }
            // Android's native catalog only distinguishes exact IDs and the
            // first same-language fallback, in the order reported by the player.
            Platform::Android if id == want => Some(0),
            Platform::Android => {
                let (_, language) = subtitle_parts(want)?;
                (language.split('-').next() == tag.split('-').next()).then_some(1)
            }
        })?;
        Some((score, track))
    }) {
        if score == u8::MAX {
            return Some((score, track));
        }
        if best.is_none_or(|(current, _)| score > current) {
            best = Some((score, track));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn android_subtitle_fallback_keeps_catalog_order_but_prefers_an_exact_id() {
        let catalog = [
            json!({"id":"sub_manual_en"}),
            json!({"id":"sub_translated_fr"}),
            json!({"id":"sub_manual_fr-ca"}),
        ];
        let choose = |prefs| {
            preferred_subtitle(Platform::Android, &prefs, catalog.iter())
                .map(|(_, row)| row["id"].as_str().unwrap())
        };
        assert_eq!(
            choose(json!(["sub_manual_fr", "sub_manual_en"])),
            Some("sub_translated_fr")
        );
        assert_eq!(
            choose(json!(["sub_manual_fr-ca", "sub_manual_en"])),
            Some("sub_manual_fr-ca")
        );
        assert_eq!(choose(json!(["sub_manual_de"])), None);
    }
}

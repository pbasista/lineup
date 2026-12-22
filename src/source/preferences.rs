use serde_json::Value;

use super::subtitles::language_tag;
use crate::library::PREFERENCE_LIMIT;

// Track IDs are generated from stream metadata, not localized display names.
// Parse the same grammar at the settings boundary and when ranking a catalog.
fn language(tag: &str) -> Option<&str> {
    language_tag(tag).filter(|tag| !tag.bytes().any(|b| b.is_ascii_uppercase()))
}

fn audio(id: &str) -> Option<(&str, &str, bool)> {
    let track = id.strip_prefix("audio_")?;
    let plain = track.strip_suffix("_drc");
    let (tag, role) = plain.unwrap_or(track).split_once('_')?;
    match role {
        "main" | "original" | "dub" | "auto" | "description" | "secondary" => {
            Some((language(tag)?, role, plain.is_some()))
        }
        _ => None,
    }
}

fn subtitle(id: &str) -> Option<(&str, &str)> {
    let (kind, tag) = id.strip_prefix("sub_")?.split_once('_')?;
    match kind {
        "manual" | "auto" | "translated" => Some((language(tag)?, kind)),
        _ => None,
    }
}

pub(crate) fn valid_audio_preference(id: &str) -> bool {
    id == "original" || audio(id).is_some()
}

pub(crate) fn valid_subtitle_preference(id: &str) -> bool {
    subtitle(id).is_some()
}

pub(crate) fn audio_preference(id: &str) -> Option<&str> {
    // Choosing the original soundtrack means the original of *each* video,
    // not a dub into the language of the video playing at the time.
    if id.is_empty() {
        return Some("original");
    }
    match audio(id)? {
        (_, "original", false) => Some("original"),
        _ => Some(id),
    }
}

fn region(want: &str, have: &str) -> Option<u8> {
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
        // Without an explicit script, prefer the generic language to a
        // different regional variant.
        _ if available.is_empty() => Some(1),
        _ => Some(2),
    }
}

// Reserve a complete range of regional, role and volume ranks for every
// preference so that its weakest allowed match still beats the next choice.
fn priority(preferences: &Value, distance: impl Fn(&str) -> Option<u8>) -> Option<u8> {
    preferences
        .as_array()?
        .iter()
        .take(PREFERENCE_LIMIT)
        .enumerate()
        .find_map(|(index, want)| Some(u8::MAX - 30 * index as u8 - distance(want.as_str()?)?))
}

pub(crate) fn audio_priority(preferences: &Value, id: &str) -> Option<u8> {
    let (tag, role, drc) = audio(id)?;
    priority(preferences, |want| {
        if want == "original" {
            return (role == "original").then_some(u8::from(drc));
        }
        let (language, kind, stable) = audio(want)?;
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

pub(super) fn probe_audio(settings: &Value, selected: &Value) -> bool {
    if super::media::requested_audio(settings).is_some() {
        return false;
    }
    let Some(score) = selected["audio_priority"].as_u64() else {
        return false;
    };
    let score = score as u8;
    if score == u8::MAX {
        return false;
    }
    let has_dubs = selected["tracks"]["audio"]
        .as_array()
        .is_some_and(|tracks| {
            tracks.iter().any(|track| {
                track["id"]
                    .as_str()
                    .and_then(audio)
                    .is_some_and(|(_, role, _)| matches!(role, "dub" | "auto"))
            })
        });
    priority(&settings["audio_preferences"], |want| {
        let (tag, role, drc) = audio(want)?;
        // An unlabeled/default stream on an ordinary single-track video is
        // not evidence of a missing dub. Spend the extra call only for a
        // specifically preferred variant or a catalog known to include dubs.
        (tag != "und" && (drc || has_dubs || !matches!(role, "main" | "original"))).then_some(0)
    })
    .is_some_and(|ideal| ideal > score)
}

pub(crate) fn preferred_subtitle<'a>(
    preferences: &Value,
    tracks: impl Iterator<Item = &'a Value>,
) -> Option<(u8, &'a Value)> {
    let mut best = None;
    for (score, track) in tracks.filter_map(|track| {
        let (tag, kind) = subtitle(track["id"].as_str()?)?;
        let score = priority(preferences, |want| {
            let (language, source) = subtitle(want)?;
            let difference = match kind {
                k if k == source => 0,
                "manual" => 1,
                "auto" => 2,
                _ => 3,
            };
            Some(region(language, tag)? * 4 + difference)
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
    fn regional_audio_matches_keep_order_and_prefer_the_requested_role_and_volume() {
        let prefs = json!(["audio_fr-ca_auto_drc", "audio_en_dub", "original"]);
        let score = |id| audio_priority(&prefs, id).unwrap();
        assert_eq!(score("audio_fr-ca_auto_drc"), u8::MAX);
        assert!(score("audio_fr-ca_auto") > score("audio_fr-ca_dub_drc"));
        assert!(score("audio_fr_dub") > score("audio_fr-fr_auto"));
        assert!(score("audio_fr-fr_auto") > score("audio_en_dub"));
        assert!(score("audio_en_auto") > score("audio_es_original"));
        assert!(audio_priority(&prefs, "audio_fr-ca_description").is_none());
        assert!(audio_priority(&prefs, "audio_fr_secondary").is_none());
        assert!(audio_priority(&prefs, "audio_fra_main").is_none());
    }

    #[test]
    fn captions_never_choose_an_unrelated_language() {
        let tracks = json!([
            {"id":"sub_manual_en"}, {"id":"sub_translated_fr"},
            {"id":"sub_manual_fr"}, {"id":"sub_auto_fr"}
        ]);
        let choose = |prefs: Value| {
            preferred_subtitle(&prefs, tracks.as_array().unwrap().iter())
                .map(|(_, track)| track["id"].as_str().unwrap())
        };
        assert_eq!(
            choose(json!(["sub_auto_fr-ca", "sub_manual_en"])),
            Some("sub_auto_fr")
        );
        assert_eq!(
            choose(json!(["sub_translated_fr"])),
            Some("sub_translated_fr")
        );
        assert_eq!(
            choose(json!(["sub_auto_de", "sub_manual_fr-fr"])),
            Some("sub_manual_fr")
        );
        assert!(choose(json!(["sub_manual_de"])).is_none());
        assert!(choose(json!([])).is_none());
    }

    #[test]
    fn fallback_does_not_replace_an_explicit_writing_system() {
        let prefs = json!(["audio_zh-hant-tw_auto", "audio_en_main"]);
        assert!(audio_priority(&prefs, "audio_zh-hans_main").is_none());
        assert!(
            audio_priority(&prefs, "audio_zh-hant-hk_dub")
                > audio_priority(&prefs, "audio_zh-cn_dub")
        );
        let tracks = json!([{"id":"sub_manual_zh-hans"}, {"id":"sub_manual_en"}]);
        let result = preferred_subtitle(
            &json!(["sub_manual_zh-hant", "sub_manual_en"]),
            tracks.as_array().unwrap().iter(),
        );
        assert_eq!(result.unwrap().1["id"], "sub_manual_en");
    }
}

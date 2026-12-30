use serde_json::Value;

use crate::settings::{Platform, tracks};

pub(crate) fn valid_audio_preference(id: &str) -> bool {
    tracks::valid_audio(Platform::Linux, id)
}

pub(crate) fn valid_subtitle_preference(id: &str) -> bool {
    tracks::valid_subtitle(Platform::Linux, id)
}

pub(crate) fn audio_preference(id: &str) -> Option<&str> {
    // Choosing the original soundtrack means the original of *each* video,
    // not a dub into the language of the video playing at the time.
    if id.is_empty() {
        return Some("original");
    }
    match tracks::audio(Platform::Linux, id)? {
        (_, "original", false) => Some("original"),
        _ => Some(id),
    }
}

pub(crate) fn audio_priority(preferences: &Value, id: &str) -> Option<u8> {
    tracks::audio_priority(preferences, tracks::audio(Platform::Linux, id)?)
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
        .is_some_and(|catalog| {
            catalog.iter().any(|track| {
                track["id"]
                    .as_str()
                    .and_then(|id| tracks::audio(Platform::Linux, id))
                    .is_some_and(|(_, role, _)| matches!(role, "dub" | "auto"))
            })
        });
    tracks::audio_target(&settings["audio_preferences"], has_dubs) > score
}

pub(crate) fn preferred_subtitle<'a>(
    preferences: &Value,
    catalog: impl Iterator<Item = &'a Value>,
) -> Option<(u8, &'a Value)> {
    tracks::preferred_subtitle(Platform::Linux, preferences, catalog)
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

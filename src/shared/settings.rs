use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[path = "track_preferences.rs"]
pub(crate) mod tracks;

// Both applications link this policy; each constructs only its own variant.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    Android,
}

pub(crate) const MAX_SLEEP_SECONDS: u64 = 86_400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Language {
    #[default]
    En,
    Fr,
    Es,
    Sk,
    Cs,
    Pl,
    Uk,
    Hu,
    De,
}

// Keep remote-control order and endonyms, regardless of the current language.
pub(crate) const LANGUAGES: [(&str, &str, Language); 9] = [
    ("en", "English", Language::En),
    ("fr", "Français", Language::Fr),
    ("es", "Español", Language::Es),
    ("sk", "Slovenčina", Language::Sk),
    ("cs", "Čeština", Language::Cs),
    ("pl", "Polski", Language::Pl),
    ("uk", "Українська", Language::Uk),
    ("hu", "Magyar", Language::Hu),
    ("de", "Deutsch", Language::De),
];

impl Language {
    pub(crate) fn parse(code: &str) -> Option<Self> {
        LANGUAGES.iter().find(|row| row.0 == code).map(|row| row.2)
    }

    pub(crate) fn code(self) -> &'static str {
        LANGUAGES[self as usize].0
    }

    pub(crate) fn name(self) -> &'static str {
        LANGUAGES[self as usize].1
    }
}

pub(crate) fn language_name(code: &str) -> Option<&'static str> {
    Language::parse(code).map(Language::name)
}

pub(crate) fn language_tag(tag: &str) -> Option<&str> {
    let mut parts = tag.split('-');
    let primary = parts.next()?;
    (tag.len() <= 48
        && (2..=8).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|part| {
            !part.is_empty() && part.len() <= 8 && part.bytes().all(|b| b.is_ascii_alphanumeric())
        }))
    .then_some(tag)
}

pub(crate) fn valid_skip_category(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|category| crate::playback::category_bit(category) != 0)
}

impl Platform {
    fn visit_defaults(self, mut visit: impl FnMut(&'static str, fn() -> Value)) {
        visit("mode", || "auto".into());
        visit("max_height", || 0.into());
        visit("prefer_fps", || false.into());
        visit("hwdec", || true.into());
        visit("volume", || 55.into());
        visit("categories", || {
            json!(["sponsor", "intro", "outro", "selfpromo", "interaction"])
        });
        visit("scenes", || "auto".into());
        visit("tv_theme", || "dark".into());
        visit("tv_language", || Language::default().code().into());
        visit("cache_percent", || 20.into());
        visit("cache_gib", || 0.into());
        visit("audio_device", || "auto".into());
        visit("autoplay", || false.into());
        visit("wake_on_play", || true.into());
        visit("sleep_seconds", || 0.into());
        visit("remote_map", || Value::Object(Map::new()));
        visit("audio_preferences", || Value::Array(Vec::new()));
        visit("subtitle_preferences", || Value::Array(Vec::new()));
        visit("subtitles_enabled", || false.into());
        visit("slideshow_audio_boost", || false.into());
        if self == Self::Android {
            visit("dim_seconds", || 85.into());
            visit("prefer_sdr", || false.into());
            visit("correct_white_point", || false.into());
        } else {
            visit("dim_seconds", || 300.into());
        }
    }

    pub(crate) fn defaults(self) -> Value {
        let mut settings = Map::new();
        self.visit_defaults(|field, default| {
            settings.insert(field.into(), default());
        });
        Value::Object(settings)
    }

    pub(crate) fn normalize(self, settings: &mut Value) -> bool {
        let Some(saved) = settings.as_object_mut() else {
            *settings = self.defaults();
            return true;
        };
        let mut changed = false;
        self.visit_defaults(|field, default| {
            // Linux's SQLite store historically backfilled only these added
            // fields. Leave older sparse records and opaque keys untouched.
            if self == Self::Linux
                && !matches!(
                    field,
                    "tv_theme"
                        | "tv_language"
                        | "audio_preferences"
                        | "subtitle_preferences"
                        | "subtitles_enabled"
                        | "slideshow_audio_boost"
                        | "wake_on_play"
                        | "sleep_seconds"
                        | "prefer_fps"
                )
            {
                return;
            }
            if let Some(value) = saved.get_mut(field) {
                let repair = if self == Self::Linux && field == "tv_theme" {
                    value.is_null()
                } else {
                    !self.valid(field, value)
                };
                if !repair {
                    return;
                }
                *value = default();
            } else {
                saved.insert(field.into(), default());
            }
            changed = true;
        });
        changed
    }

    pub(crate) fn validate_patch(self, patch: &Value) -> Result<&Map<String, Value>> {
        let fields = patch.as_object().context("Invalid settings")?;
        for (field, value) in fields {
            ensure!(self.valid(field, value), "Invalid setting: {field}");
        }
        Ok(fields)
    }

    fn valid(self, field: &str, value: &Value) -> bool {
        let bounded = |max| value.as_u64().is_some_and(|n| n <= max);
        match field {
            "mode" => matches!(value.as_str(), Some("auto" | "audio" | "video")),
            "scenes" => matches!(value.as_str(), Some("auto" | "artwork" | "clips")),
            "tv_theme" => matches!(value.as_str(), Some("light" | "dark")),
            "tv_language" => value.as_str().and_then(language_name).is_some(),
            "volume" | "cache_percent" => bounded(100),
            "max_height" => bounded(8640),
            "cache_gib" | "dim_seconds" => bounded(100_000),
            "sleep_seconds" => bounded(MAX_SLEEP_SECONDS),
            "hwdec"
            | "prefer_fps"
            | "autoplay"
            | "wake_on_play"
            | "subtitles_enabled"
            | "slideshow_audio_boost" => value.is_boolean(),
            "prefer_sdr" | "correct_white_point" => self == Self::Android && value.is_boolean(),
            "audio_preferences" => tracks::valid_list(value, |id| tracks::valid_audio(self, id)),
            "subtitle_preferences" => {
                tracks::valid_list(value, |id| tracks::valid_subtitle(self, id))
            }
            "audio_device" => value.as_str().is_some_and(|id| {
                !id.is_empty()
                    && id.len() < 160
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:/,=".contains(&b))
            }),
            "categories" => value
                .as_array()
                .is_some_and(|items| items.len() <= 12 && items.iter().all(valid_skip_category)),
            "remote_map" => value.as_object().is_some_and(|map| {
                let valid = |s: &str| {
                    s.len() < 32 && (self == Self::Linux || !s.chars().any(char::is_control))
                };
                map.len() <= 64
                    && map
                        .iter()
                        .all(|(k, v)| valid(k) && v.as_str().is_some_and(valid))
            }),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_priority_migrates_without_overwriting_an_explicit_choice() {
        for platform in [Platform::Linux, Platform::Android] {
            let mut saved = json!({"max_height": 1080});
            platform.normalize(&mut saved);
            assert_eq!(saved["prefer_fps"], false);
            saved["prefer_fps"] = json!(true);
            assert!(!platform.normalize(&mut saved));
            assert_eq!(saved["prefer_fps"], true);
            assert_eq!(saved["max_height"], 1080);
            assert!(platform.validate_patch(&json!({"prefer_fps": 60})).is_err());
        }
    }

    #[test]
    fn persisted_android_track_ids_keep_the_legacy_tag_grammar() {
        let preferences = json!(["sub_manual_419", "sub_auto_en"]);
        let saved = json!({
            "subtitle_preferences": preferences,
            "dim_seconds": "invalid",
            "prefer_sdr": true,
            "opaque": "preserved"
        });
        let mut android = saved.clone();
        assert!(Platform::Android.normalize(&mut android));
        assert_eq!(android["subtitle_preferences"], preferences);
        assert_eq!(android["dim_seconds"], 85);
        assert_eq!(android["prefer_sdr"], true);
        assert_eq!(android["opaque"], "preserved");
        assert!(!Platform::Android.normalize(&mut android));

        let mut linux = saved;
        assert!(Platform::Linux.normalize(&mut linux));
        assert_eq!(linux["subtitle_preferences"], json!([]));
        assert_eq!(linux["opaque"], "preserved");
        assert!(!Platform::Linux.normalize(&mut linux));
    }
}

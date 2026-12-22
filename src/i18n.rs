//! Translate LineUp copy, never stream, playlist or user-supplied names.
use std::{borrow::Cow, collections::HashMap, sync::OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

// Keep the English path allocation-free and parse only catalogs actually used by the TV.
type Catalog = HashMap<String, Value>;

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

// In remote-control order. The browser uses these same endonyms even when the
// selected language isn't readable to the person changing it.
const LANGUAGES: [(&str, &str, Language); 9] = [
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

/// Mark a static key in a table whose lookup occurs later, at render time.
pub(crate) const fn mark(key: &'static str) -> &'static str {
    key
}

impl Language {
    pub(crate) fn parse(code: &str) -> Option<Self> {
        LANGUAGES.iter().find(|row| row.0 == code).map(|row| row.2)
    }

    pub(crate) fn from_settings(settings: &Value) -> Self {
        settings["tv_language"]
            .as_str()
            .and_then(Self::parse)
            .unwrap_or_default()
    }

    pub(crate) fn code(self) -> &'static str {
        LANGUAGES[self as usize].0
    }

    pub(crate) fn name(self) -> &'static str {
        LANGUAGES[self as usize].1
    }

    pub(crate) fn next(self) -> Self {
        LANGUAGES[(self as usize + 1) % LANGUAGES.len()].2
    }

    fn lookup(self, key: &str) -> Option<&'static Value> {
        static CATALOGS: [OnceLock<Catalog>; LANGUAGES.len()] =
            [const { OnceLock::new() }; LANGUAGES.len()];
        if self == Self::En {
            return None;
        }
        CATALOGS[self as usize]
            .get_or_init(|| {
                let path = format!("locales/{}.json", self.code());
                crate::server::WEB
                    .get_file(path)
                    .and_then(|file| serde_json::from_slice(file.contents()).ok())
                    .unwrap_or_default()
            })
            .get(key)
    }

    pub(crate) fn message(self, value: &str) -> &str {
        self.lookup(value).and_then(Value::as_str).unwrap_or(value)
    }

    // Older, persisted hardware reports contain complete sentences, not structured
    // translations. Keep codec, display mode and driver identifiers verbatim.
    pub(crate) fn diagnostic(self, value: &str) -> Cow<'_, str> {
        if self == Self::En {
            return value.into();
        }
        let translated = if let Some((sample, result)) =
            value.split_once(" passed the muted local playback test (")
            && let Some((decoder, more)) = result.split_once(')')
        {
            let mut description = self.fmt(
                "{sample} passed the muted local playback test ({decoder})",
                &[("sample", sample), ("decoder", self.message(decoder))],
            );
            if let Some((label, reason)) = more.split_once(": ") {
                description.push_str(label);
                description.push_str(": ");
                description.push_str(&self.diagnostic(reason));
            }
            description
        } else if let Some(reason) =
            value.strip_suffix(". Retest after checking the display and audio outputs")
        {
            self.fmt(
                "{reason}. Retest after checking the display and audio outputs",
                &[("reason", &self.diagnostic(reason))],
            )
        } else if let Some(reason) = value.strip_prefix("Audio not verified: ") {
            self.fmt(
                "Audio not verified: {reason}",
                &[("reason", &self.diagnostic(reason))],
            )
        } else if let Some((sample, reason)) = value
            .strip_prefix("Audio passed; ")
            .and_then(|row| row.split_once(" did not pass: "))
        {
            self.fmt(
                "Audio passed; {sample} did not pass: {reason}",
                &[("sample", sample), ("reason", &self.diagnostic(reason))],
            )
        } else if let Some(count) = value.strip_prefix("Dropped frames after startup: ") {
            self.fmt("Dropped frames after startup: {count}", &[("count", count)])
        } else if let Some((mode, source)) =
            value.strip_suffix(')').and_then(|s| s.rsplit_once(" ("))
            && matches!(
                source,
                "selected for DRM" | "active" | "advertised" | "advertised; refresh unknown"
            )
        {
            format!("{mode} ({})", self.message(source))
        } else {
            return self.message(value).into();
        };
        translated.into()
    }

    pub(crate) fn tr(self, key: &'static str) -> &'static str {
        self.lookup(key)
            .and_then(Value::as_str)
            .unwrap_or_else(|| key.split_once('|').map_or(key, |(_, value)| value))
    }

    pub(crate) fn fmt(self, key: &'static str, args: &[(&str, &str)]) -> String {
        let mut rest = self.tr(key);
        let mut out = String::with_capacity(rest.len());
        // One pass: inserted titles may themselves contain braces.
        while let Some((prefix, tail)) = rest.split_once('{')
            && let Some((name, suffix)) = tail.split_once('}')
        {
            out.push_str(prefix);
            if let Some((_, value)) = args.iter().find(|(k, _)| *k == name) {
                out.push_str(value);
            } else {
                out.push_str(&rest[prefix.len()..rest.len() - suffix.len()]);
            }
            rest = suffix;
        }
        out.push_str(rest);
        out
    }

    // CLDR cardinal categories for nonnegative integer counts on the OSD.
    fn category(self, n: usize) -> &'static str {
        match self {
            Self::Fr if n == 0 => "one",
            Self::Fr | Self::Es if n != 0 && n.is_multiple_of(1_000_000) => "many",
            Self::Sk | Self::Cs if (2..=4).contains(&n) => "few",
            Self::Uk if n % 10 == 1 && n % 100 != 11 => "one",
            _ if n == 1 => "one",
            Self::Uk | Self::Pl
                if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) =>
            {
                "few"
            }
            Self::Uk | Self::Pl => "many",
            _ => "other",
        }
    }

    pub(crate) fn plural(self, one: &'static str, other: &'static str, count: usize) -> String {
        let pattern = self
            .lookup(one)
            .and_then(|forms| forms.get(self.category(count)))
            .and_then(Value::as_str)
            .unwrap_or(if count == 1 { one } else { other });
        pattern.replace("{count}", &count.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_and_web_languages_round_trip() {
        let mut current = Language::default();
        for (code, name, lang) in LANGUAGES {
            assert_eq!(current, lang);
            assert_eq!(current.name(), name);
            assert_eq!(serde_json::to_value(current).unwrap(), code);
            assert_eq!(Language::parse(code), Some(lang));
            if lang != Language::En {
                assert_ne!(lang.tr("Playlists"), "Playlists", "{code}");
            }
            current = current.next();
        }
        assert_eq!(current, Language::En);
    }

    #[test]
    fn device_reports_keep_native_identifiers_and_translate_nested_reasons() {
        let lang = Language::Sk;
        let result = lang.diagnostic("H.264 1080p60 passed the muted local playback test (v4l2m2m-copy); VP9: Dropped frames after startup: 42");
        for text in ["H.264 1080p60", "v4l2m2m-copy", "VP9", "42"] {
            assert!(result.contains(text));
        }
        assert!(!result.contains("passed the muted"));
        assert!(!result.contains("Dropped frames"));
        assert_eq!(lang.diagnostic("vc4_hdmi"), "vc4_hdmi");
    }

    #[test]
    fn integer_plural_boundaries() {
        for (lang, expected) in [
            (
                Language::Fr,
                ["one", "one", "other", "other", "other", "other"],
            ),
            (
                Language::Sk,
                ["other", "one", "few", "other", "other", "other"],
            ),
            (Language::Uk, ["many", "one", "few", "many", "one", "few"]),
            (Language::Pl, ["many", "one", "few", "many", "many", "few"]),
        ] {
            assert_eq!([0, 1, 4, 12, 21, 22].map(|n| lang.category(n)), expected);
        }
    }
}

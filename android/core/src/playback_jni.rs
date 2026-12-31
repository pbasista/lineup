//! Cold decisions at the Media3 adapter boundary; no renderer or sample callbacks.
mod prepared;
mod sponsor;

use std::borrow::Cow;

use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{jboolean, jint, jstring},
};
use serde_json::{Value, json};

fn json_input(env: &mut JNIEnv<'_>, input: &JString<'_>) -> Value {
    if input.is_null() {
        return Value::Null;
    }
    let Ok(input) = env.get_string(input) else {
        return Value::Null;
    };
    let input: Cow<'_, str> = (&input).into();
    serde_json::from_str(&input).unwrap_or_default()
}

fn text(value: Option<&Value>) -> Cow<'_, str> {
    match value {
        None => Cow::Borrowed(""),
        Some(Value::String(value)) => Cow::Borrowed(value),
        Some(value) => Cow::Owned(value.to_string()),
    }
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .unwrap_or(f64::NAN)
}

fn boolean(value: &Value) -> bool {
    value == &Value::Bool(true)
        || value
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("true"))
}

fn int(value: &Value) -> i32 {
    value
        .as_i64()
        .map_or_else(|| number(value) as i32, |n| n as i32)
}

fn is_local(item: &Value) -> bool {
    text(item.get("id")).starts_with("local:")
}

fn prepared_video_matches_policy(
    height: i32,
    fps: f64,
    max_height: i32,
    minimum_height: i32,
    minimum_fps: f64,
) -> bool {
    if max_height > 0 {
        height >= minimum_height && height <= max_height
    } else {
        crate::youtube_policy::nominal_fps(fps) >= crate::youtube_policy::nominal_fps(minimum_fps)
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_PreparedHdr_nativeMatchesPolicy(
    _: JNIEnv,
    _: JClass,
    height: jint,
    fps: jni::sys::jfloat,
    max_height: jint,
    minimum_height: jint,
    minimum_fps: jni::sys::jdouble,
) -> jboolean {
    prepared_video_matches_policy(
        height,
        f64::from(fps),
        max_height,
        minimum_height,
        minimum_fps,
    )
    .into()
}

fn source_settings_match(left: &Value, right: &Value) -> bool {
    if int(&left["max_height"]) != int(&right["max_height"])
        || (left["prefer_fps"] == true) != (right["prefer_fps"] == true)
    {
        return false;
    }
    match (left.get("audio_track"), right.get("audio_track")) {
        (Some(a), Some(b)) => text(Some(a)) == text(Some(b)),
        (None, None) => {
            let a = left["audio_preferences"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let b = right["audio_preferences"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| text(Some(a)) == text(Some(b)))
        }
        _ => false,
    }
}

const REPLACE: jint = 1;
const PROMOTE: jint = 2;
const PRESERVE_POSITION: jint = 4;
const CURRENT_SDR: jint = 8;
const PROBE_HDR: jint = 16;
const REPEAT_ONE: jint = 32;
const KEEP_NEXT: jint = 64;
const REPLACE_NEXT: jint = 128;
const NEXT_SDR: jint = 256;

struct Entry<'a> {
    item: &'a Value,
    mode: &'a str,
    sdr: bool,
    failed: bool,
}

impl Entry<'_> {
    fn same(&self, item: &Value, mode: &str, sdr: bool) -> bool {
        self.item.is_object()
            && item.is_object()
            && text(self.item.get("key")) == text(item.get("key"))
            && self.mode == mode
            && self.sdr == sdr
            && source_settings_match(self.item, item)
    }
}

fn plan_policy(plan: &Value, current: Entry<'_>, next: Entry<'_>) -> jint {
    let mode = plan
        .get("mode")
        .map_or(Cow::Borrowed("video"), |value| text(Some(value)));
    let item = &plan["current"];
    let upcoming = &plan["next"];
    let prefer_sdr = boolean(&plan["prefer_sdr"]) && mode == "video";
    let sdr = prefer_sdr && !is_local(item);
    let next_sdr = upcoming.is_object() && prefer_sdr && !is_local(upcoming);
    let mut flags = if sdr { CURRENT_SDR } else { 0 };
    if next_sdr {
        flags |= NEXT_SDR;
    }
    if !current.same(item, &mode, sdr) || current.failed {
        flags |= REPLACE;
        let same_clip =
            current.item.is_object() && text(current.item.get("key")) == text(item.get("key"));
        let range_changed =
            same_clip && current.mode == "video" && mode == "video" && current.sdr != sdr;
        if !boolean(&plan["restart"])
            && same_clip
            && (current.mode != &*mode
                || range_changed
                || !source_settings_match(current.item, item))
        {
            flags |= PRESERVE_POSITION;
        }
        if next.same(item, &mode, sdr) && !next.failed {
            flags |= PROMOTE;
        } else if range_changed && !sdr {
            flags |= PROBE_HDR;
        }
    }
    let same_upcoming = item.is_object()
        && upcoming.is_object()
        && text(item.get("key")) == text(upcoming.get("key"))
        && sdr == next_sdr
        && source_settings_match(item, upcoming);
    let repeat = text(plan.get("repeat"));
    if repeat == "one" || repeat == "all" && same_upcoming {
        flags |= REPEAT_ONE;
    } else if upcoming.is_object() && !same_upcoming {
        if flags & PROMOTE == 0 && next.same(upcoming, &mode, next_sdr) {
            flags |= KEEP_NEXT;
        } else {
            flags |= REPLACE_NEXT;
        }
    }
    flags
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Engine_nativePlan(
    mut env: JNIEnv,
    _: JClass,
    plan: JString,
    current: JString,
    current_mode: JString,
    current_sdr: jboolean,
    current_failed: jboolean,
    next: JString,
    next_mode: JString,
    next_sdr: jboolean,
    next_failed: jboolean,
) -> jint {
    let plan = json_input(&mut env, &plan);
    let current = json_input(&mut env, &current);
    let next = json_input(&mut env, &next);
    let mut mode = |value: &JString<'_>| -> String {
        if value.is_null() {
            return String::new();
        }
        env.get_string(value).map(String::from).unwrap_or_default()
    };
    plan_policy(
        &plan,
        Entry {
            item: &current,
            mode: &mode(&current_mode),
            sdr: current_sdr != 0,
            failed: current_failed != 0,
        },
        Entry {
            item: &next,
            mode: &mode(&next_mode),
            sdr: next_sdr != 0,
            failed: next_failed != 0,
        },
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Engine_nativeEntryFlags(
    mut env: JNIEnv,
    _: JClass,
    item: JString,
) -> jint {
    let item = json_input(&mut env, &item);
    let provider = text(item.get("provider"));
    let local = is_local(&item);
    let live = provider == "live";
    let youtube = !local
        && !boolean(&item["local"])
        && (provider == "youtube"
            || provider.is_empty() && text(item.get("id")).encode_utf16().count() == 11);
    (local as jint) | ((live as jint) << 1) | ((youtube as jint) << 2)
}

fn public_tracks(tracks: &Value) -> Value {
    Value::Array(
        tracks
            .as_array()
            .into_iter()
            .flatten()
            .take(160)
            .filter_map(|row| {
                let id = text(row.get("id"));
                (!id.is_empty()).then(|| {
                    json!({
                        "id": id,
                        "label": text(row.get("label")),
                        "language": text(row.get("language")),
                    })
                })
            })
            .collect(),
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Engine_nativeTrackRows(
    mut env: JNIEnv,
    _: JClass,
    tracks: JString,
) -> jstring {
    crate::bridge::json(&mut env, tracks, |tracks| Ok(public_tracks(&tracks)))
}

#[repr(i32)]
enum Fallback {
    Fail,
    UnexpectedHdr,
    Refresh,
    Rejected,
    DisableTunnel,
    DropPrepared,
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Engine_nativeFallback(
    _: JNIEnv,
    _: JClass,
    unexpected_hdr: jboolean,
    rejected: jboolean,
    refreshed: jboolean,
    tunneled: jboolean,
    renderer: jboolean,
    source: jboolean,
    video_renderer: jboolean,
    http: jboolean,
    prepared: jboolean,
) -> jint {
    let action = if unexpected_hdr != 0 {
        Fallback::UnexpectedHdr
    } else if rejected != 0 {
        if refreshed == 0 {
            Fallback::Refresh
        } else {
            Fallback::Rejected
        }
    } else if tunneled != 0 && renderer != 0 {
        Fallback::DisableTunnel
    } else if prepared != 0 && http == 0 && (source != 0 || video_renderer != 0) {
        Fallback::DropPrepared
    } else {
        Fallback::Fail
    };
    action as jint
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_range_to_auto_preserves_cursor_without_reusing_sdr_successor() {
        let clip = json!({"key":"clip", "id":"abcdefghijk"});
        let next = json!({"key":"next", "id":"abcdefghijl"});
        let plan = json!({"current":clip, "next":next});
        let flags = plan_policy(
            &plan,
            Entry {
                item: &clip,
                mode: "video",
                sdr: true,
                failed: false,
            },
            Entry {
                item: &next,
                mode: "video",
                sdr: true,
                failed: false,
            },
        );
        assert_eq!(
            flags,
            REPLACE | PRESERVE_POSITION | PROBE_HDR | REPLACE_NEXT
        );
    }

    #[test]
    fn frame_rate_priority_does_not_let_prepared_hdr_override_faster_video_or_the_cap() {
        assert!(!prepared_video_matches_policy(2160, 30.0, 0, 0, 59.94));
        assert!(prepared_video_matches_policy(2160, 59.94, 0, 0, 60.0));
        assert!(!prepared_video_matches_policy(2160, 60.0, 1080, 0, 60.0));
        // With no playable online/cache source, keep the slower local track.
        assert!(prepared_video_matches_policy(2160, 30.0, 0, 0, 0.0));
    }

    #[test]
    fn explicit_cap_prioritizes_prepared_height_over_frame_rate() {
        assert!(!prepared_video_matches_policy(1080, 60.0, 2160, 1440, 0.0));
        assert!(prepared_video_matches_policy(1440, 30.0, 2160, 1440, 60.0));
        assert!(prepared_video_matches_policy(1080, 30.0, 2160, 0, 0.0));
    }

    #[test]
    fn changing_fps_policy_preserves_cursor_and_does_not_reuse_the_old_sdr_successor() {
        let clip = json!({"key":"clip", "id":"abcdefghijk"});
        let next = json!({"key":"next", "id":"abcdefghijl"});
        let plan = json!({
            "prefer_sdr": true,
            "current": {"key":"clip", "id":"abcdefghijk", "prefer_fps":true},
            "next": {"key":"next", "id":"abcdefghijl", "prefer_fps":true},
        });
        let flags = plan_policy(
            &plan,
            Entry {
                item: &clip,
                mode: "video",
                sdr: true,
                failed: false,
            },
            Entry {
                item: &next,
                mode: "video",
                sdr: true,
                failed: false,
            },
        );
        assert_eq!(
            flags,
            REPLACE | PRESERVE_POSITION | CURRENT_SDR | REPLACE_NEXT | NEXT_SDR,
        );
    }

    #[test]
    fn promoting_the_last_copy_of_the_same_video_does_not_keep_or_repeat_it() {
        let first = json!({"key":"first","id":"abcdefghijk","resume":12});
        let last = json!({"key":"last","id":"abcdefghijk","resume":24});
        let plan = json!({"current":last,"repeat":"off"});
        let flags = plan_policy(
            &plan,
            Entry {
                item: &first,
                mode: "video",
                sdr: false,
                failed: false,
            },
            Entry {
                item: &last,
                mode: "video",
                sdr: false,
                failed: false,
            },
        );
        assert_eq!(flags, REPLACE | PROMOTE);
    }

    #[test]
    fn promoting_successor_does_not_keep_its_old_slot_when_repeated() {
        let old = json!({"key":"old"});
        let queued = json!({"key":"queued"});
        let plan = json!({"current":queued, "next":queued, "repeat":"all"});
        let flags = plan_policy(
            &plan,
            Entry {
                item: &old,
                mode: "video",
                sdr: false,
                failed: false,
            },
            Entry {
                item: &queued,
                mode: "video",
                sdr: false,
                failed: false,
            },
        );
        assert_eq!(flags, REPLACE | PROMOTE | REPEAT_ONE);
    }
}

use std::slice;

use anyhow::Result;
use jni::{
    JNIEnv,
    objects::{JByteBuffer, JClass, JLongArray, JString, JValue},
    sys::{jboolean, jdouble, jint, jlong, jobject, jstring},
};
use serde_json::Value;

use crate::playback::{
    SPONSOR_CATEGORIES, SegmentMark, SkipPlay, SkipRange, category_bit, terminal,
};

use super::{json_input, number, text};

const MS: f64 = 1_000.;
const HEADER: usize = 8;
const ROW: usize = 32;

fn milliseconds(seconds: f64) -> i64 {
    if seconds.is_finite() && seconds >= 0. {
        (seconds * MS).round() as i64
    } else {
        0
    }
}

fn near_end(position: i64, duration: i64, fps: f64) -> bool {
    let final_frame = if fps > 0. && fps.is_finite() {
        ((MS / fps).ceil() as i64).min(100)
    } else {
        50
    };
    position >= duration - (duration / 4).min(final_frame)
}

#[derive(Clone, Copy)]
struct Segment {
    start: i64,
    end: i64,
    duration: i64,
    bit: u16,
}

impl Segment {
    fn bounds(self, duration: i64) -> Option<SkipRange> {
        SkipRange {
            start: self.start as f64,
            end: self.end as f64,
        }
        .clip(self.duration as f64, duration as f64, MS)
    }
}

fn parse(input: &Value) -> Vec<Segment> {
    let Some(rows) = input.as_array() else {
        return Vec::new();
    };
    let mut segments = Vec::with_capacity(rows.len());
    for row in rows {
        let bit = category_bit(&text(row.get("category")));
        let start = number(&row["start"]);
        let end = number(&row["end"]);
        if bit == 0 || !(start >= 0. && end > start && end.is_finite()) {
            continue;
        }
        let (start, end) = (milliseconds(start), milliseconds(end));
        if start < end {
            segments.push(Segment {
                start,
                end,
                duration: milliseconds(number(&row["videoDuration"])),
                bit,
            });
        }
    }
    segments.sort_by_key(|row| row.start);
    segments
}

// Java owns the lifetime of these immutable bytes. A published timeline and the current
// Engine entry may refer to different buffers, with no locks or native handle to retire.
fn data<'buffer>(env: &JNIEnv<'_>, buffer: &'buffer JByteBuffer<'_>) -> Result<&'buffer [u8]> {
    if buffer.is_null() {
        return Ok(&[]);
    }
    let len = env.get_direct_buffer_capacity(buffer)?;
    let bytes = env.get_direct_buffer_address(buffer)?;
    // Java allocated the direct buffer. It is not exposed or mutated after publication.
    Ok(unsafe { slice::from_raw_parts(bytes, len) })
}

fn rows(bytes: &[u8]) -> impl Iterator<Item = Segment> {
    bytes
        .get(HEADER..)
        .unwrap_or_default()
        .chunks_exact(ROW)
        .map(|row| {
            let read = |from: usize| i64::from_ne_bytes(row[from..from + 8].try_into().unwrap());
            Segment {
                start: read(0),
                end: read(8),
                duration: read(16),
                bit: read(24) as u16,
            }
        })
}

fn skip_ranges(bytes: &[u8], duration: i64, enabled: u16) -> impl Iterator<Item = SkipRange> {
    rows(bytes).filter_map(move |row| {
        (row.bit & enabled != 0)
            .then(|| row.bounds(duration))
            .flatten()
    })
}

fn containing(bytes: &[u8], duration: i64, enabled: u16, position: f64) -> Option<SkipRange> {
    let mut range: Option<SkipRange> = None;
    for next in skip_ranges(bytes, duration, enabled) {
        if range.as_mut().is_some_and(|last| last.join(next)) {
            continue;
        }
        if let Some(last) = range.filter(|r| r.contains(position)) {
            return Some(last);
        }
        if next.start > position {
            return None;
        }
        range = Some(next);
    }
    range.filter(|r| r.contains(position))
}

fn skip(bytes: &[u8], position: i64, duration: i64, enabled: u16) -> i64 {
    containing(bytes, duration, enabled, position as f64).map_or(position, |range| range.end as i64)
}

fn next_start(bytes: &[u8], position: i64, duration: i64, enabled: u16) -> i64 {
    skip_ranges(bytes, duration, enabled)
        .find(|range| range.start > position as f64)
        .map_or(-1, |range| range.start as i64)
}

fn playback_start(bytes: &[u8], position: i64, duration: i64, fps: f64, enabled: u16) -> i64 {
    if duration <= 0 {
        return position;
    }
    let position = if near_end(position, duration, fps) {
        0
    } else {
        position
    };
    let target = skip(bytes, position, duration, enabled);
    // Starting at EOF can strand the player; a running outro can advance normally.
    if terminal(target as f64, duration as f64, MS) {
        position
    } else {
        target
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeCategories(
    mut env: JNIEnv,
    _: JClass,
    categories: JString,
) -> jint {
    if categories.is_null() {
        return (1 << 5) - 1;
    }
    json_input(&mut env, &categories)
        .as_array()
        .into_iter()
        .flatten()
        .fold(0, |mask, category| {
            mask | jint::from(category_bit(&text(Some(category))))
        })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeData(
    mut env: JNIEnv,
    _: JClass,
    segments: JString,
) -> jobject {
    let result = (|| -> Result<jobject> {
        let rows = parse(&json_input(&mut env, &segments));
        if rows.is_empty() {
            return Ok(std::ptr::null_mut());
        }
        let len = i32::try_from(HEADER + rows.len() * ROW)?;
        let buffer = JByteBuffer::from(
            env.call_static_method(
                "java/nio/ByteBuffer",
                "allocateDirect",
                "(I)Ljava/nio/ByteBuffer;",
                &[JValue::Int(len)],
            )?
            .l()?,
        );
        // Exclusive access until returning the buffer to Java.
        let bytes = unsafe {
            slice::from_raw_parts_mut(env.get_direct_buffer_address(&buffer)?, len as usize)
        };
        let categories = rows
            .iter()
            .fold(0i64, |seen, row| seen | i64::from(row.bit));
        bytes[..HEADER].copy_from_slice(&categories.to_ne_bytes());
        for (row, slot) in rows.into_iter().zip(bytes[HEADER..].chunks_exact_mut(ROW)) {
            for (field, bytes) in [row.start, row.end, row.duration, i64::from(row.bit)]
                .into_iter()
                .zip(slot.chunks_exact_mut(8))
            {
                bytes.copy_from_slice(&field.to_ne_bytes());
            }
        }
        Ok(buffer.into_raw())
    })();
    result.unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeMarkers<'a>(
    env: JNIEnv<'a>,
    _: JClass,
    buffer: JByteBuffer<'a>,
    duration: jlong,
    enabled: jint,
) -> jstring {
    let result = (|| -> Result<jstring> {
        let bytes = data(&env, &buffer)?;
        let markers: Vec<_> = rows(bytes)
            .filter_map(|row| {
                let range = row.bounds(duration)?;
                Some(SegmentMark {
                    start: range.start / MS,
                    end: range.end / MS,
                    category: SPONSOR_CATEGORIES[row.bit.trailing_zeros() as usize],
                    skip: row.bit & enabled as u16 != 0,
                })
            })
            .collect();
        Ok(env.new_string(serde_json::to_string(&markers)?)?.into_raw())
    })();
    result.unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeNearEnd(
    _: JNIEnv,
    _: JClass,
    position: jlong,
    duration: jlong,
    fps: jdouble,
) -> jboolean {
    near_end(position, duration, fps).into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeStart<'a>(
    env: JNIEnv<'a>,
    _: JClass,
    buffer: JByteBuffer<'a>,
    position: jlong,
    duration: jlong,
    fps: jdouble,
    enabled: jint,
    state: JLongArray<'a>,
    recorded: jlong,
) -> jlong {
    let target = playback_start(
        data(&env, &buffer).unwrap_or_default(),
        position,
        duration,
        fps,
        enabled as u16,
    );
    if !state.is_null() && (recorded < 0 || target == recorded) {
        let start = if duration > 0 && near_end(position, duration, fps) {
            0
        } else {
            position
        };
        let mut play = SkipPlay::default();
        play.remember_start(start as f64, target as f64);
        if let Some(undo) = play.undo {
            let _ = env.set_long_array_region(&state, 0, &[undo as i64, undo as i64]);
        }
    }
    target
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeSkip<'a>(
    env: JNIEnv<'a>,
    _: JClass,
    buffer: JByteBuffer<'a>,
    position: jlong,
    duration: jlong,
    enabled: jint,
) -> jlong {
    skip(
        data(&env, &buffer).unwrap_or_default(),
        position,
        duration,
        enabled as u16,
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeNextStart<'a>(
    env: JNIEnv<'a>,
    _: JClass,
    buffer: JByteBuffer<'a>,
    position: jlong,
    duration: jlong,
    enabled: jint,
) -> jlong {
    next_start(
        data(&env, &buffer).unwrap_or_default(),
        position,
        duration,
        enabled as u16,
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_SponsorRanges_nativeAdvance<'a>(
    env: JNIEnv<'a>,
    _: JClass,
    buffer: JByteBuffer<'a>,
    position: jlong,
    duration: jlong,
    enabled: jint,
    undo: jlong,
    suppressed: jlong,
    state: JLongArray<'a>,
) -> jlong {
    let bytes = data(&env, &buffer).unwrap_or_default();
    let enabled = enabled as u16;
    // Do not skip away a completely covered item, even if a real frame has started.
    if skip(bytes, 0, duration, enabled) >= duration {
        return position;
    }
    let mut play = SkipPlay {
        undo: (undo >= 0).then_some(undo as f64),
        suppressed: (suppressed >= 0).then_some(suppressed as f64),
    };
    let target = play.advance(position as f64, MS, |at| {
        containing(bytes, duration, enabled, at)
    });
    let updated = [
        play.undo.map_or(-1, |at| at as i64),
        play.suppressed.map_or(-1, |at| at as i64),
    ];
    if updated != [undo, suppressed] {
        let _ = env.set_long_array_region(&state, 0, &updated);
    }
    target.map_or(position, |at| {
        if terminal(at, duration as f64, MS) {
            duration
        } else {
            at as i64
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opening_overlap_uses_duration_before_choosing_start() {
        let ranges = parse(&json!([
            {"start": 3, "end": 9, "category": "sponsor", "videoDuration": 120},
            {"start": 0, "end": 4, "category": "intro"},
            {"start": 8, "end": 12, "category": "filler"}
        ]));
        let mut bytes = vec![0; HEADER];
        for row in ranges {
            for part in [row.start, row.end, row.duration, i64::from(row.bit)] {
                bytes.extend(part.to_ne_bytes());
            }
        }
        let mask = category_bit("sponsor") | category_bit("intro");
        assert_eq!(playback_start(&bytes, 119_990, 120_000, 30., mask), 9_000);
        assert_eq!(playback_start(&bytes, 0, 100_000, 30., mask), 4_000);
        assert_eq!(playback_start(&bytes, 0, 4_040, 30., mask), 0);
    }
}

//! Owns the policy and catalogue for the Media3 byte store. JNI exchanges span
//! events, fragment decisions, and periodic catalogue snapshots, never payload bytes.
mod budget;
mod catalog;

use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    mem::MaybeUninit,
    ptr,
    sync::Mutex,
};

use jni::{
    JNIEnv,
    objects::{GlobalRef, JClass, JObject, JString},
    sys::{jboolean, jdouble, jint, jlong, jlongArray, jobjectArray, jstring},
};
use serde::Serialize;

use budget::Budget;
pub(crate) use budget::FREE_RESERVE;
use catalog::{Catalogue, Metadata, Row, playback_key};

struct Cache {
    disk: CString,
    budget: Budget<GlobalRef>,
    catalogue: Catalogue,
    retired: bool,
}

// A store may close while an export with its own open files is still running.
// Keep that lease valid until it closes, without sharing state with the next store.
struct Sessions {
    next: i64,
    caches: BTreeMap<i64, Cache>,
}

static SESSIONS: Mutex<Sessions> = Mutex::new(Sessions {
    next: 1,
    caches: BTreeMap::new(),
});

fn with_cache<T>(handle: i64, run: impl FnOnce(&mut Cache) -> T) -> Option<T> {
    SESSIONS.lock().unwrap().caches.get_mut(&handle).map(run)
}

fn available(path: &CStr) -> i64 {
    let mut stats = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the output on success and path is NUL terminated.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return 0;
    }
    let stats = unsafe { stats.assume_init() };
    let unit = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    ((stats.f_bavail as u64).saturating_mul(unit as u64)).min(i64::MAX as u64) as i64
}

fn text(env: &mut JNIEnv, input: &JString) -> Option<String> {
    Some(env.get_string(input).ok()?.into())
}

fn java_text(env: &JNIEnv, value: &str) -> jstring {
    env.new_string(value)
        .map_or(ptr::null_mut(), JString::into_raw)
}

fn json(env: &JNIEnv, value: &impl Serialize) -> jstring {
    serde_json::to_string(value).map_or(ptr::null_mut(), |s| java_text(env, &s))
}

fn victims(env: &mut JNIEnv, budget: &Budget<GlobalRef>, used: i64, reserve: i64) -> jobjectArray {
    let spans = budget.victims(used, reserve);
    if spans.is_empty() {
        return ptr::null_mut();
    }
    let Ok(result) = env.new_object_array(
        spans.len() as jint,
        "androidx/media3/datasource/cache/CacheSpan",
        JObject::null(),
    ) else {
        return ptr::null_mut();
    };
    for (index, span) in spans.into_iter().enumerate() {
        if env
            .set_object_array_element(&result, index as jint, span.as_obj())
            .is_err()
        {
            return ptr::null_mut();
        }
    }
    result.into_raw()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeOpen(
    mut env: JNIEnv,
    _: JClass,
    disk: JString,
) -> jlong {
    let Some(disk) = text(&mut env, &disk).and_then(|path| CString::new(path).ok()) else {
        return 0;
    };
    let mut sessions = SESSIONS.lock().unwrap();
    let id = sessions.next;
    sessions.next += 1;
    sessions.caches.insert(
        id,
        Cache {
            disk,
            budget: Budget::default(),
            catalogue: Catalogue::default(),
            retired: false,
        },
    );
    id
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeClose(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) {
    let mut sessions = SESSIONS.lock().unwrap();
    if let Some(cache) = sessions.caches.get_mut(&handle)
        && cache.budget.has_pins()
    {
        cache.retired = true;
        cache.budget.forget_spans();
        cache.catalogue = Catalogue::default();
    } else {
        sessions.caches.remove(&handle);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeConfigure(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    now: jlong,
    used: jlong,
    percent: jint,
    gib: jlong,
) -> jobjectArray {
    with_cache(handle, |cache| {
        cache.budget.configure(percent, gib);
        cache
            .budget
            .refresh(now, used, true, || available(&cache.disk));
        cache.budget.invalidate_over_limit(used);
        victims(&mut env, &cache.budget, used, 0)
    })
    .unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeTrim(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    now: jlong,
    used: jlong,
    reserve: jlong,
    epoch: jlong,
    force: jboolean,
) -> jobjectArray {
    with_cache(handle, |cache| {
        let budget = &mut cache.budget;
        if cache.retired || (epoch >= 0 && epoch != budget.generation) {
            return ptr::null_mut();
        }
        let refreshed = budget.refresh(now, used, force != 0, || available(&cache.disk));
        if reserve > budget.limit || reserve == 0 {
            if refreshed {
                victims(&mut env, budget, used, 0)
            } else {
                ptr::null_mut()
            }
        } else {
            victims(&mut env, budget, used, reserve)
        }
    })
    .unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeInvalidate(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) {
    with_cache(handle, |cache| cache.budget.invalidate());
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeGeneration(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) -> jlong {
    with_cache(handle, |cache| cache.budget.generation).unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeEnabled(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) -> jboolean {
    with_cache(handle, |cache| !cache.retired && cache.budget.limit > 0).unwrap_or(false)
        as jboolean
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeAdmit(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    epoch: jlong,
    used: jlong,
    bytes: jlong,
    writing: jboolean,
) -> jboolean {
    with_cache(handle, |cache| {
        !cache.retired
            && epoch == cache.budget.generation
            && cache
                .budget
                .admit(used, bytes, writing != 0, || available(&cache.disk))
    })
    .unwrap_or(false) as jboolean
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeAdded(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    key: JString,
    position: jlong,
    bytes: jlong,
    touch: jlong,
    span: JObject,
) {
    if let (Some(key), Ok(span)) = (text(&mut env, &key), env.new_global_ref(span)) {
        with_cache(handle, |cache| {
            cache.budget.add(&key, position, bytes, touch, span)
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeRemoved(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    key: JString,
    position: jlong,
    touch: jlong,
) {
    if let Some(key) = text(&mut env, &key) {
        with_cache(handle, |cache| {
            if cache.budget.remove(&key, position, touch) {
                cache.catalogue.removed(&key);
            }
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheBudget_nativeTouched(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    key: JString,
    position: jlong,
    old_touch: jlong,
    touch: jlong,
    span: JObject,
) {
    if let (Some(key), Ok(span)) = (text(&mut env, &key), env.new_global_ref(span)) {
        with_cache(handle, |cache| {
            cache.budget.touch(&key, position, old_touch, touch, span)
        });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativeRemember(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    key: JString,
    height: jint,
    fps: jdouble,
    muxed: jboolean,
    old_height: jlong,
    old_fps: jlong,
    old_muxed: jlong,
) -> jlong {
    let Some(key) = text(&mut env, &key) else {
        return -1;
    };
    let fields = Metadata::new(height, fps, muxed != 0);
    let previous = Metadata {
        height: old_height,
        fps: old_fps,
        muxed: old_muxed,
    };
    with_cache(handle, |cache| {
        let cached = cache.budget.resources.contains_key(key.as_str());
        if cache.catalogue.remember(key, fields, previous, cached) {
            fields.fps
        } else {
            -1
        }
    })
    .unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativeChanged(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) {
    with_cache(handle, |cache| cache.budget.changed());
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativePlan(
    env: JNIEnv,
    _: JClass,
    handle: jlong,
) -> jstring {
    with_cache(handle, |cache| {
        cache
            .catalogue
            .plan(
                cache.budget.revision,
                cache.budget.resources.keys().map(AsRef::as_ref),
            )
            .map_or(ptr::null_mut(), |plan| json(&env, &plan))
    })
    .unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativeRebuild(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    revision: jlong,
    input: JString,
) -> jstring {
    let Some(rows) = text(&mut env, &input).and_then(|s| serde_json::from_str::<Vec<Row>>(&s).ok())
    else {
        return ptr::null_mut();
    };
    with_cache(handle, |cache| cache.catalogue.rebuild(revision, rows))
        .map_or(ptr::null_mut(), |summary| json(&env, &summary))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativeStats(
    env: JNIEnv,
    _: JClass,
    handle: jlong,
) -> jlongArray {
    let Some(stats) = with_cache(handle, |cache| {
        [
            cache.budget.limit,
            cache.budget.free,
            cache.catalogue.entries() as i64,
        ]
    }) else {
        return ptr::null_mut();
    };
    let Ok(array) = env.new_long_array(stats.len() as jint) else {
        return ptr::null_mut();
    };
    if env.set_long_array_region(&array, 0, &stats).is_err() {
        return ptr::null_mut();
    }
    array.into_raw()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativeRecipe(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    id: JString,
    audio: jboolean,
) -> jstring {
    let Some(id) = text(&mut env, &id) else {
        return ptr::null_mut();
    };
    with_cache(handle, |cache| {
        cache
            .catalogue
            .recipe(&id, audio != 0)
            .map_or(ptr::null_mut(), |recipe| json(&env, &recipe))
    })
    .unwrap_or(ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativePin(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    primary: JString,
    secondary: JString,
) -> jlong {
    let Some(primary) = text(&mut env, &primary) else {
        return -1;
    };
    let secondary = (!secondary.is_null())
        .then(|| text(&mut env, &secondary))
        .flatten();
    with_cache(handle, |cache| cache.budget.pin(primary, secondary)).unwrap_or(-1)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheCatalog_nativeUnpin(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    epoch: jlong,
    primary: JString,
    secondary: JString,
) {
    let Some(primary) = text(&mut env, &primary) else {
        return;
    };
    let secondary = (!secondary.is_null())
        .then(|| text(&mut env, &secondary))
        .flatten();
    let mut sessions = SESSIONS.lock().unwrap();
    if let Some(cache) = sessions.caches.get_mut(&handle) {
        cache.budget.unpin(epoch, &primary, secondary.as_deref());
        if cache.retired && !cache.budget.has_pins() {
            sessions.caches.remove(&handle);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_PlaybackCache_validId(
    mut env: JNIEnv,
    _: JClass,
    id: JString,
) -> jboolean {
    text(&mut env, &id)
        .as_deref()
        .is_some_and(crate::youtube::video_id) as jboolean
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_PlaybackCache_nativeKey(
    mut env: JNIEnv,
    _: JClass,
    id: JString,
    kind: JString,
    representation: JString,
) -> jstring {
    let key = (|| {
        playback_key(
            &text(&mut env, &id)?,
            &text(&mut env, &kind)?,
            &text(&mut env, &representation)?,
        )
    })();
    key.map_or(ptr::null_mut(), |key| java_text(&env, &key))
}

//! JNI for the main-thread OSD. Canvas draws and ordinary clock ticks use the
//! cached projection. Only input, geometry, model and pending seek updates enter Rust.
mod layout;
mod state;

use jni::{
    JNIEnv,
    objects::{JClass, JDoubleArray, JFloatArray, JIntArray, JString},
    sys::{jboolean, jdouble, jfloat, jint, jintArray, jlong, jstring},
};

use crate::osd::{Color, Theme};

use state::{DIM_SECONDS, IDLE_BUTTONS, Model, Overlay, Reply};

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_OverlayState_nativeCreate(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    tv: jboolean,
) -> jlong {
    Box::into_raw(Box::new(Overlay::new(tv != 0))) as jlong
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_OverlayState_nativeDrop(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    // OverlayState owns this handle, calls only on the activity thread, and
    // clears the handle before freeing it in release().
    drop(unsafe { Box::from_raw(handle as *mut Overlay) });
}

fn publish(
    env: &JNIEnv<'_>,
    overlay: &mut Overlay,
    state: &JDoubleArray<'_>,
    projection: &JFloatArray<'_>,
    reply: &Reply,
) -> jni::errors::Result<()> {
    overlay.reconcile_focus();
    let layout = overlay.layout();
    if overlay.projected != Some(layout) {
        env.set_float_array_region(projection, 0, &layout.projection())?;
        overlay.projected = Some(layout);
    }
    env.set_double_array_region(state, 0, &overlay.snapshot(reply))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_OverlayState_nativeEvent(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    event: jint,
    a: jint,
    b: jint,
    x: jfloat,
    y: jfloat,
    position: jdouble,
    duration: jdouble,
    uptime: jlong,
    realtime: jlong,
    key: JString<'_>,
    model: JIntArray<'_>,
    state: JDoubleArray<'_>,
    projection: JFloatArray<'_>,
) -> jstring {
    // No Rust or Java callback outlives this call or re-enters the handle.
    let overlay = unsafe { &mut *(handle as *mut Overlay) };
    let now = uptime as u64;
    let elapsed = realtime as u64;
    let mut reply = Reply::default();
    let result = (|| -> jni::errors::Result<jstring> {
        match event {
            0 => {
                let mut fields = [0; Model::LEN];
                env.get_int_array_region(&model, 0, &mut fields)?;
                overlay.update(
                    Model::from_fields(fields),
                    a,
                    b,
                    position,
                    duration,
                    now,
                    elapsed,
                );
            }
            1 => overlay.resize(a, b, x),
            2 => overlay.set_resumed(a != 0, now),
            3 => reply.flags = u8::from(overlay.interact(now)) << 2,
            4 => overlay.tick(now, &mut reply),
            5 | 6 => {
                let key = env.get_string(&key)?;
                let key: std::borrow::Cow<'_, str> = (&key).into();
                if event == 5 {
                    overlay.navigate(&key, position, now, elapsed, &mut reply);
                } else {
                    overlay.key_down(
                        a,
                        b & 1 != 0,
                        b & 2 != 0,
                        &key,
                        position,
                        now,
                        elapsed,
                        &mut reply,
                    );
                }
            }
            7 => overlay.key_up(a, &mut reply),
            8 => overlay.touch(a, x, y, position, now, elapsed, &mut reply),
            _ => unreachable!("invalid overlay event"),
        }
        publish(&env, overlay, &state, &projection, &reply)?;
        match reply.action {
            Some(action) => Ok(env.new_string(action.to_string())?.into_raw()),
            None => Ok(std::ptr::null_mut()),
        }
    })();
    result.unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_OverlayState_nativeScenes(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    seconds: JDoubleArray<'_>,
    state: JDoubleArray<'_>,
    projection: JFloatArray<'_>,
) {
    let overlay = unsafe { &mut *(handle as *mut Overlay) };
    let _ = (|| -> jni::errors::Result<()> {
        if seconds.is_null() {
            overlay.scenes.clear();
        } else {
            overlay
                .scenes
                .resize(env.get_array_length(&seconds)? as usize, 0.0);
            env.get_double_array_region(&seconds, 0, &mut overlay.scenes)?;
        }
        overlay.set_scenes();
        publish(&env, overlay, &state, &projection, &Reply::default())
    })();
}

fn ints(env: &JNIEnv<'_>, values: &[i32]) -> jintArray {
    let result = (|| -> jni::errors::Result<jintArray> {
        let array = env.new_int_array(values.len() as i32)?;
        env.set_int_array_region(&array, 0, values)?;
        Ok(array.into_raw())
    })();
    result.unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_OverlayState_nativeDimPresets(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jintArray {
    ints(&env, &DIM_SECONDS)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_OverlayState_nativeIdleButtons(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jintArray {
    ints(&env, &IDLE_BUTTONS)
}

fn argb([r, g, b]: Color) -> i32 {
    (0xff00_0000u32 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)) as i32
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_TvPaint_nativePalette(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    light: jboolean,
) -> jintArray {
    let theme = if light != 0 {
        Theme::Light
    } else {
        Theme::Dark
    };
    let p = theme.palette();
    let mut colors = [0; 20];
    colors[..11].copy_from_slice(&[
        argb(p.background),
        argb(p.panel),
        argb(p.raised),
        argb(p.text),
        argb(p.muted),
        argb(p.accent),
        argb(p.accent_well),
        argb(p.outline),
        argb(p.rail),
        argb(p.marker_mute),
        if light != 0 { -1 } else { argb([38, 8, 13]) },
    ]);
    for (out, category) in colors[11..].iter_mut().zip([
        "sponsor",
        "intro",
        "outro",
        "selfpromo",
        "interaction",
        "filler",
        "preview",
        "music_offtopic",
        "hook",
    ]) {
        *out = argb(theme.marker(category));
    }
    ints(&env, &colors)
}

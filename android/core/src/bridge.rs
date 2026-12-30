//! Short, synchronous JNI calls for policy decisions. Only the Java caller
//! interprets a missing result; the codec and rendering paths keep their buffers.
use std::{borrow::Cow, ptr};

use crate::{settings::LANGUAGES, web::ASSETS};
use anyhow::Result;
use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{jbyteArray, jint, jstring},
};
use serde_json::Value;

// The OSD and controller read the same embedded catalogs. Transfer one
// language only on selection; never cross JNI for individual draw calls.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_TvStrings_languages(env: JNIEnv, _: JClass) -> jstring {
    let rows = LANGUAGES
        .iter()
        .flat_map(|&(code, name, _)| [code, name])
        .collect::<Vec<_>>();
    env.new_string(rows.join("\n"))
        .map_or(ptr::null_mut(), JString::into_raw)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_TvStrings_catalog(
    env: JNIEnv,
    _: JClass,
    index: jint,
) -> jbyteArray {
    let Some(&(code, _, _)) = LANGUAGES.get(index as usize) else {
        return ptr::null_mut();
    };
    let Some(file) = ASSETS.get_file(format!("locales/{code}.json")) else {
        return ptr::null_mut();
    };
    env.byte_array_from_slice(file.contents())
        .map_or(ptr::null_mut(), |array| array.into_raw())
}

pub(crate) fn string(
    env: &mut JNIEnv<'_>,
    input: JString<'_>,
    handle: impl FnOnce(&str) -> Result<String>,
) -> jstring {
    let Ok(input) = env.get_string(&input) else {
        return ptr::null_mut();
    };
    // Java uses modified UTF-8. Borrow ASCII directly and transcode only when needed.
    let text: Cow<'_, str> = (&input).into();
    let Ok(output) = handle(&text) else {
        return ptr::null_mut();
    };
    env.new_string(output)
        .map_or(ptr::null_mut(), JString::into_raw)
}

pub(crate) fn json(
    env: &mut JNIEnv<'_>,
    input: JString<'_>,
    handle: impl FnOnce(Value) -> Result<Value>,
) -> jstring {
    string(env, input, |text| {
        let output = handle(serde_json::from_str(text)?)?;
        Ok(serde_json::to_string(&output)?)
    })
}

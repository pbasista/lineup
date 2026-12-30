use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use jni::{
    JNIEnv,
    objects::{JClass, JString},
    sys::{jboolean, jfloat, jint, jlong, jstring},
};

fn find(external: &Path, id: &str, duration_ms: i64) -> Option<String> {
    if duration_ms <= 0 || !crate::youtube::video_id(id) {
        return None;
    }
    let path = external
        .canonicalize()
        .ok()?
        .join("hdr")
        .join(format!("{id}.mp4"));
    if !path.is_file() || path.canonicalize().ok()? != path {
        return None;
    }
    let mut file = File::open(&path).ok()?;
    let len = file.metadata().ok()?.len();
    if !fast_start(&mut file, len).ok()? {
        return None;
    }
    path.into_os_string().into_string().ok()
}

/// Validate only top-level box bounds and ordering, never read the media payload.
fn fast_start(input: &mut (impl Read + Seek), len: u64) -> io::Result<bool> {
    let (mut movie, mut media) = (false, false);
    let mut offset = 0;
    let mut header = [0; 8];
    while offset < len {
        let remaining = len - offset;
        if remaining < 8 {
            return Ok(false);
        }
        input.seek(SeekFrom::Start(offset))?;
        input.read_exact(&mut header)?;
        let mut size = u64::from(u32::from_be_bytes(header[..4].try_into().unwrap()));
        let kind: [u8; 4] = header[4..].try_into().unwrap();
        let mut minimum = 8;
        if size == 1 {
            if remaining < 16 {
                return Ok(false);
            }
            input.read_exact(&mut header)?;
            size = u64::from_be_bytes(header);
            minimum = 16;
        } else if size == 0 {
            size = remaining;
        }
        if size < minimum || size > remaining {
            return Ok(false);
        }
        match &kind {
            b"moov" if !movie => movie = true,
            b"mdat" if movie => media = true,
            b"moov" | b"mdat" | b"moof" => return Ok(false),
            _ => {}
        }
        offset += size;
    }
    Ok(media)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_PreparedHdr_nativeFile(
    mut env: JNIEnv,
    _: JClass,
    directory: JString,
    id: JString,
    duration: jlong,
) -> jstring {
    let result = (|| {
        let directory = String::from(env.get_string(&directory).ok()?);
        let id = String::from(env.get_string(&id).ok()?);
        env.new_string(find(Path::new(&directory), &id, duration)?)
            .ok()
    })();
    result.map_or(std::ptr::null_mut(), JString::into_raw)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_PreparedHdr_nativeUsable(
    _: JNIEnv,
    _: JClass,
    main10: jboolean,
    hdr_color: jboolean,
    supported_transfer: jboolean,
    duration_us: jlong,
    expected_ms: jlong,
    width: jint,
    height: jint,
    level: jint,
    fps: jfloat,
) -> jboolean {
    (main10 != 0 && hdr_color != 0 && supported_transfer != 0 && duration_us > 0
        // YouTube often reports integral seconds.
        && (duration_us as f64 / 1_000. - expected_ms as f64).abs() < 1_000.
        && width > 0 && height > 0 && level > 0 && fps.is_finite() && fps > 0.)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_extended_and_terminal_box_lengths_without_reading_payload() {
        let mut file = b"\0\0\0\x01moov\0\0\0\0\0\0\0\x10\0\0\0\x0cmdatdata".to_vec();
        assert!(fast_start(&mut io::Cursor::new(&file), file.len() as u64).unwrap());
        assert!(!fast_start(&mut io::Cursor::new(&file), file.len() as u64 - 1).unwrap());
        file[12] = 1;
        assert!(!fast_start(&mut io::Cursor::new(&file), file.len() as u64).unwrap());
        assert!(!fast_start(&mut io::Cursor::new(b"\0\0\0\0mdat"), 8).unwrap());
    }
}

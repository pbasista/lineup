mod matroska;

use std::{
    ffi::{CStr, CString},
    fs,
    io::{self, Write},
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr,
    time::{Duration, Instant},
};

use jni::{
    JNIEnv,
    objects::{
        AutoLocal, JByteArray, JByteBuffer, JClass, JLongArray, JMethodID, JObject, JString, JValue,
    },
    signature::{Primitive, ReturnType},
    sys::{jboolean, jstring},
};
use serde_json::json;
use tempfile::NamedTempFile;

use crate::media_cache::FREE_RESERVE;

const COPY_CHUNK: usize = 128 * 1024;
const MAX_SAMPLE: usize = 32 * 1024 * 1024;
const MAX_CODEC_PRIVATE: usize = 256 * 1024;
const MIB: u64 = 1024 * 1024;

pub(super) const DIRECTORY: &str = "lineup-exports";
const PREFIX: &str = "media-";
const SUFFIX: &str = ".tmp";

pub(super) fn temp_name(name: &str) -> bool {
    name.starts_with(PREFIX) && name.ends_with(SUFFIX)
}

#[derive(Clone, Copy)]
enum Failure {
    NotCached,
    NoSpace,
    Unavailable,
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        if error.raw_os_error() == Some(libc::ENOSPC) {
            Self::NoSpace
        } else {
            Self::Unavailable
        }
    }
}

impl From<jni::errors::Error> for Failure {
    fn from(_: jni::errors::Error) -> Self {
        Self::Unavailable
    }
}

type Result<T, E = Failure> = std::result::Result<T, E>;

impl Failure {
    fn response(self) -> serde_json::Value {
        let (status, error) = match self {
            Self::NotCached => super::NOT_CACHED,
            Self::NoSpace => super::NO_SPACE,
            Self::Unavailable => super::UNAVAILABLE,
        };
        json!({"status": status.as_u16(), "error": error})
    }
}

#[derive(Clone, Copy)]
enum Container {
    Mp4,
    Webm,
    Matroska,
}

impl Container {
    fn presentation(self, video: bool) -> (&'static str, &'static str) {
        match (self, video) {
            (Self::Mp4, true) => ("mp4", "video/mp4"),
            (Self::Mp4, false) => ("m4a", "audio/mp4"),
            (Self::Webm, true) => ("webm", "video/webm"),
            (Self::Webm, false) => ("webm", "audio/webm"),
            (Self::Matroska, _) => ("mkv", "video/x-matroska"),
        }
    }
}

#[derive(Clone, Copy)]
enum Codec {
    Avc,
    Hevc,
    Av1,
    Vp8,
    Vp9,
    Opus,
    Vorbis,
    Aac,
}

impl Codec {
    fn from_mime(mime: &str) -> Option<Self> {
        Some(match mime {
            "video/avc" => Self::Avc,
            "video/hevc" => Self::Hevc,
            "video/av01" => Self::Av1,
            "video/x-vnd.on2.vp8" => Self::Vp8,
            "video/x-vnd.on2.vp9" => Self::Vp9,
            "audio/opus" => Self::Opus,
            "audio/vorbis" => Self::Vorbis,
            "audio/mp4a-latm" => Self::Aac,
            _ => return None,
        })
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheExport_nativeSweep(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    cache: JString<'_>,
) {
    if let Ok(cache) = env.get_string(&cache) {
        let cache: String = cache.into();
        if let Ok(files) = fs::read_dir(Path::new(&cache).join(DIRECTORY)) {
            for file in files.flatten() {
                if file.file_name().to_str().is_some_and(temp_name) {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_CacheExport_nativePrepare<'local>(
    mut env: JNIEnv<'local>,
    platform: JObject<'local>,
    cache: JString<'local>,
    lease: JObject<'local>,
    primary: JObject<'local>,
    secondary: JObject<'local>,
    video: jboolean,
    primary_has_video: jboolean,
    webm: jboolean,
) -> jstring {
    let Ok(cache) = env.get_string(&cache) else {
        return ptr::null_mut();
    };
    let cache: String = cache.into();
    let directory = Path::new(&cache).join(DIRECTORY);
    let request = Request {
        video: video != 0,
        primary_has_video: primary_has_video != 0,
        webm: webm != 0,
    };
    let failure = match prepare(
        &mut env, &platform, &lease, &directory, &primary, &secondary, request,
    ) {
        Ok((file, container)) => {
            let (extension, mime) = container.presentation(request.video);
            let response = json!({"path": file.path(), "extension": extension, "mime": mime});
            // Until the response exists, NamedTempFile removes an incomplete export on drop.
            if let Ok(response) = env.new_string(response.to_string())
                && file.keep().is_ok()
            {
                return response.into_raw();
            }
            Failure::Unavailable
        }
        Err(failure) => failure,
    };
    // MediaExtractor/MediaMuxer failures arrive as Java exceptions. Clear them
    // before querying the lease or returning a structured failure to PlaybackCache.
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    let failure = match failure {
        Failure::Unavailable if matches!(lease_valid(&mut env, &lease), Ok(false)) => {
            Failure::NotCached
        }
        Failure::Unavailable
            if CString::new(cache.as_bytes())
                .is_ok_and(|path| working_space(&path).is_ok_and(|space| space < reserve())) =>
        {
            Failure::NoSpace
        }
        failure => failure,
    };
    env.new_string(failure.response().to_string())
        .map_or(ptr::null_mut(), JString::into_raw)
}

#[derive(Clone, Copy)]
struct Request {
    video: bool,
    primary_has_video: bool,
    webm: bool,
}

fn prepare<'local>(
    env: &mut JNIEnv<'local>,
    platform: &JObject<'local>,
    lease: &JObject<'local>,
    directory: &Path,
    primary: &JObject<'local>,
    secondary: &JObject<'local>,
    request: Request,
) -> Result<(NamedTempFile, Container)> {
    fs::create_dir_all(directory)?;
    let length = env.call_method(primary, "getSize", "()J", &[])?.j()? as u64;
    let mut input = length;
    if !secondary.is_null() {
        input += env.call_method(secondary, "getSize", "()J", &[])?.j()? as u64;
    }
    if !request.video && request.primary_has_video {
        input = input.min(16 * MIB);
    }
    let disk = CString::new(directory.as_os_str().as_bytes()).map_err(io::Error::from)?;
    if working_space(&disk)?.saturating_sub(reserve() + MIB) < input {
        return Err(Failure::NoSpace);
    }
    let mut output = tempfile::Builder::new()
        .prefix(PREFIX)
        .suffix(SUFFIX)
        .tempfile_in(directory)?;
    let mut guard = Guard {
        lease,
        directory,
        disk: &disk,
        deadline: Instant::now() + Duration::from_secs(80),
        bytes: 0,
    };
    let container = if secondary.is_null() && (request.video || !request.primary_has_video) {
        copy(env, primary, length, output.as_file_mut(), &mut guard)?;
        if request.webm {
            Container::Webm
        } else {
            Container::Mp4
        }
    } else {
        let video = if request.video {
            Some(Track::open(env, platform, primary, true)?)
        } else {
            None
        };
        let audio = Track::open(
            env,
            platform,
            if secondary.is_null() {
                primary
            } else {
                secondary
            },
            false,
        )?;
        remux(
            env,
            platform,
            video,
            audio,
            primary,
            length,
            &mut output,
            &mut guard,
        )?
    };
    guard.check(env)?;
    if output.as_file().metadata()?.len() == 0 {
        return Err(Failure::Unavailable);
    }
    Ok((output, container))
}

fn reserve() -> u64 {
    FREE_RESERVE as u64
}

fn lease_valid(env: &mut JNIEnv<'_>, lease: &JObject<'_>) -> jni::errors::Result<bool> {
    env.call_method(lease, "valid", "()Z", &[])?.z()
}

fn working_space(path: &CStr) -> io::Result<u64> {
    let mut data = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes data on success and neither pointer is retained.
    if unsafe { libc::statvfs(path.as_ptr(), data.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let data = unsafe { data.assume_init() };
    Ok((data.f_bavail as u64).saturating_mul(data.f_frsize as u64))
}

struct Guard<'a, 'local> {
    lease: &'a JObject<'local>,
    directory: &'a Path,
    disk: &'a CStr,
    deadline: Instant,
    bytes: u64,
}

impl Guard<'_, '_> {
    fn check(&self, env: &mut JNIEnv<'_>) -> Result<()> {
        if !lease_valid(env, self.lease)? {
            return Err(Failure::NotCached);
        }
        if Instant::now() > self.deadline {
            return Err(Failure::Unavailable);
        }
        if working_space(self.disk)? < reserve() {
            return Err(Failure::NoSpace);
        }
        Ok(())
    }

    fn written(&mut self, env: &mut JNIEnv<'_>, bytes: usize) -> Result<()> {
        self.bytes += bytes as u64;
        if self.bytes >= MIB {
            self.bytes = 0;
            self.check(env)?;
        }
        Ok(())
    }
}

fn copy(
    env: &mut JNIEnv<'_>,
    source: &JObject<'_>,
    length: u64,
    output: &mut fs::File,
    guard: &mut Guard<'_, '_>,
) -> Result<()> {
    let capacity = length.min(COPY_CHUNK as u64) as usize;
    let scratch = env.new_byte_array(capacity as i32)?;
    let mut data = vec![0; capacity];
    let mut position = 0;
    while position < length {
        let amount = (length - position).min(capacity as u64) as usize;
        read_source(env, source, &scratch, position, &mut data[..amount])?;
        output.write_all(&data[..amount])?;
        position += amount as u64;
        guard.written(env, amount)?;
    }
    Ok(())
}

fn read_source(
    env: &mut JNIEnv<'_>,
    source: &JObject<'_>,
    scratch: &JByteArray<'_>,
    mut offset: u64,
    output: &mut [u8],
) -> io::Result<()> {
    for chunk in output.chunks_mut(COPY_CHUNK) {
        let got = env
            .call_method(
                source,
                "readAt",
                "(J[BII)I",
                &[
                    JValue::Long(offset as i64),
                    JValue::Object(scratch),
                    JValue::Int(0),
                    JValue::Int(chunk.len() as i32),
                ],
            )
            .and_then(|value| value.i())
            .map_err(io::Error::other)?;
        if got as usize != chunk.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // JNI byte[] is signed; both byte types have the same size, alignment,
        // and valid bit patterns.
        let signed =
            unsafe { std::slice::from_raw_parts_mut(chunk.as_mut_ptr().cast(), chunk.len()) };
        env.get_byte_array_region(scratch, 0, signed)
            .map_err(io::Error::other)?;
        offset += chunk.len() as u64;
    }
    Ok(())
}

struct Track<'local> {
    object: JObject<'local>,
    codec: Codec,
    time: i64,
    advance: JMethodID,
    sample_capacity: JMethodID,
    extract: JMethodID,
}

impl<'local> Track<'local> {
    fn open(
        env: &mut JNIEnv<'local>,
        platform: &JObject<'local>,
        source: &JObject<'local>,
        video: bool,
    ) -> Result<Self> {
        let object = env
            .call_method(
                platform,
                "openTrack",
                "(Lorg/lineup/tv/CacheCatalog$Source;Z)Lorg/lineup/tv/CacheExport$Track;",
                &[JValue::Object(source), JValue::Bool(video.into())],
            )?
            .l()?;
        let mime = JString::from(env.get_field(&object, "mime", "Ljava/lang/String;")?.l()?);
        let codec = Codec::from_mime(&env.get_string(&mime)?.to_string_lossy())
            .ok_or(Failure::Unavailable)?;
        let time = env.call_method(&object, "time", "()J", &[])?.j()?;
        if time < 0 {
            return Err(Failure::Unavailable);
        }
        let class = env.get_object_class(&object)?;
        let advance = env.get_method_id(&class, "advance", "()J")?;
        let sample_capacity = env.get_method_id(&class, "sampleCapacity", "()J")?;
        let extract = env.get_method_id(&class, "extract", "(Ljava/nio/ByteBuffer;)J")?;
        Ok(Self {
            object,
            codec,
            time,
            advance,
            sample_capacity,
            extract,
        })
    }

    fn step(&mut self, env: &mut JNIEnv<'local>) -> Result<()> {
        // This ID was looked up on this object's class with signature ()J.
        self.time = unsafe {
            env.call_method_unchecked(
                &self.object,
                self.advance,
                ReturnType::Primitive(Primitive::Long),
                &[],
            )
        }?
        .j()?;
        Ok(())
    }

    fn csd(&self, env: &mut JNIEnv<'local>, index: i32) -> Result<Vec<u8>> {
        let data = env
            .call_method(
                &self.object,
                "codecData",
                "(II)[B",
                &[JValue::Int(index), JValue::Int(MAX_CODEC_PRIVATE as i32)],
            )?
            .l()?;
        if data.is_null() {
            Ok(Vec::new())
        } else {
            Ok(env.convert_byte_array(JByteArray::from(data))?)
        }
    }

    fn required_csd(&self, env: &mut JNIEnv<'local>, index: i32) -> Result<Vec<u8>> {
        let data = self.csd(env, index)?;
        if data.is_empty() {
            Err(Failure::Unavailable)
        } else {
            Ok(data)
        }
    }

    fn matroska_track(
        &self,
        env: &mut JNIEnv<'local>,
        source: Option<(&JObject<'local>, u64)>,
    ) -> Result<matroska::Track> {
        let fields = JLongArray::from(
            env.call_method(&self.object, "parameters", "()[J", &[])?
                .l()?,
        );
        let mut meta = [0; 6];
        env.get_long_array_region(fields, 0, &mut meta)?;
        let [duration, first, second, standard, range, transfer] = meta;
        if first <= 0 || second <= 0 {
            return Err(Failure::Unavailable);
        }
        let (parameters, private) = if let Some((source, length)) = source {
            let parameters = matroska::Parameters::Picture {
                width: first as u64,
                height: second as u64,
                standard,
                range,
                transfer,
            };
            (parameters, self.video_private(env, source, length)?)
        } else {
            let parameters = matroska::Parameters::Sound {
                sample_rate: first as u64,
                channels: second as u64,
            };
            let private = match self.codec {
                Codec::Opus | Codec::Aac => self.required_csd(env, 0)?,
                Codec::Vorbis => matroska::vorbis_private(
                    &self.required_csd(env, 0)?,
                    &self.required_csd(env, 1)?,
                ),
                _ => return Err(Failure::Unavailable),
            };
            (parameters, private)
        };
        Ok(matroska::Track {
            codec: self.codec,
            duration_us: duration.max(0) as u64,
            private,
            parameters,
        })
    }

    fn video_private(
        &self,
        env: &mut JNIEnv<'local>,
        source: &JObject<'local>,
        length: u64,
    ) -> Result<Vec<u8>> {
        if matches!(self.codec, Codec::Vp8) {
            return Ok(Vec::new());
        }
        if matches!(self.codec, Codec::Vp9) {
            return self.csd(env, 0);
        }
        let scratch = env.new_byte_array(COPY_CHUNK as i32)?;
        let mut read = |offset, data: &mut [u8]| read_source(env, source, &scratch, offset, data);
        let (entries, configuration, lengths) = match self.codec {
            Codec::Avc => ([*b"avc1", *b"avc3"], *b"avcC", Some(4)),
            Codec::Hevc => ([*b"hvc1", *b"hev1"], *b"hvcC", Some(21)),
            Codec::Av1 => {
                let mut header = [0; 8];
                read(0, &mut header)?;
                if &header[4..] != b"ftyp" {
                    return self.required_csd(env, 0);
                }
                ([*b"av01", *b"av01"], *b"av1C", None)
            }
            _ => return Err(Failure::Unavailable),
        };
        let mut data = matroska::mp4_config(&mut read, length, entries, configuration)?;
        if let Some(index) = lengths {
            *data.get_mut(index).ok_or(Failure::Unavailable)? |= 3;
        }
        Ok(data)
    }
}

#[derive(Default)]
struct SampleBuffer<'local> {
    data: Option<AutoLocal<'local, JByteBuffer<'local>>>,
    capacity: usize,
}

impl<'local> SampleBuffer<'local> {
    fn object(&self) -> &JByteBuffer<'local> {
        self.data.as_deref().unwrap()
    }

    fn read(&mut self, env: &mut JNIEnv<'local>, track: &Track<'local>) -> Result<(usize, bool)> {
        // Both sample method IDs were resolved on track.object's class.
        let bound = unsafe {
            env.call_method_unchecked(
                &track.object,
                track.sample_capacity,
                ReturnType::Primitive(Primitive::Long),
                &[],
            )
        }?
        .j()?;
        if bound <= 0 || bound > MAX_SAMPLE as i64 {
            return Err(Failure::Unavailable);
        }
        if self.capacity < bound as usize {
            let capacity = (bound as usize).next_power_of_two().max(COPY_CHUNK);
            let data = env
                .call_static_method(
                    "java/nio/ByteBuffer",
                    "allocateDirect",
                    "(I)Ljava/nio/ByteBuffer;",
                    &[JValue::Int(capacity as i32)],
                )?
                .l()?;
            self.data = Some(env.auto_local(JByteBuffer::from(data)));
            self.capacity = capacity;
        }
        // extract takes one java.nio.ByteBuffer and returns a long.
        let sample = unsafe {
            env.call_method_unchecked(
                &track.object,
                track.extract,
                ReturnType::Primitive(Primitive::Long),
                &[JValue::Object(self.object()).as_jni()],
            )
        }?
        .j()?;
        let length = (sample >> 1) as usize;
        if length == 0 || length > self.capacity {
            return Err(Failure::Unavailable);
        }
        Ok((length, sample & 1 != 0))
    }

    fn bytes(&mut self, env: &JNIEnv<'local>, length: usize) -> Result<&mut [u8]> {
        let ptr = env.get_direct_buffer_address(self.object())?;
        // This direct buffer belongs to this worker. No Java calls occur while
        // the slice is live, and the local reference keeps the storage alive.
        Ok(unsafe { std::slice::from_raw_parts_mut(ptr, length) })
    }
}

enum Muxer<'output> {
    Android(JMethodID),
    Matroska(matroska::Writer<&'output mut fs::File>),
}

fn remux<'local>(
    env: &mut JNIEnv<'local>,
    platform: &JObject<'local>,
    mut video: Option<Track<'local>>,
    mut audio: Track<'local>,
    primary: &JObject<'local>,
    primary_length: u64,
    output: &mut NamedTempFile,
    guard: &mut Guard<'_, 'local>,
) -> Result<Container> {
    let container = match (video.as_ref().map(|track| track.codec), audio.codec) {
        (None | Some(Codec::Vp8 | Codec::Vp9), Codec::Opus | Codec::Vorbis) => Container::Webm,
        (None | Some(Codec::Avc | Codec::Hevc), Codec::Aac) => Container::Mp4,
        (Some(_), _) => Container::Matroska,
        _ => return Err(Failure::Unavailable),
    };
    let mut muxer = if matches!(container, Container::Matroska) {
        let video = video
            .as_ref()
            .unwrap()
            .matroska_track(env, Some((primary, primary_length)))?;
        let audio = audio.matroska_track(env, None)?;
        let index = tempfile::tempfile_in(guard.directory)?;
        Muxer::Matroska(matroska::Writer::new(
            output.as_file_mut(),
            index,
            &video,
            &audio,
        )?)
    } else {
        let path = env.new_string(output.path().to_str().ok_or(Failure::Unavailable)?)?;
        env.call_method(
            platform,
            "startMux",
            "(Ljava/lang/String;Z)V",
            &[
                JValue::Object(&path),
                JValue::Bool(matches!(container, Container::Webm).into()),
            ],
        )?;
        let class = env.get_object_class(platform)?;
        let write = env.get_method_id(&class, "writeSample", "(Ljava/nio/ByteBuffer;IJZZ)V")?;
        Muxer::Android(write)
    };
    let mut sample = SampleBuffer::default();
    loop {
        let (track, picture) = match video.as_mut() {
            Some(video) if video.time >= 0 && (audio.time < 0 || video.time <= audio.time) => {
                (video, true)
            }
            _ if audio.time >= 0 => (&mut audio, false),
            _ => break,
        };
        let (length, sync) = sample.read(env, track)?;
        match &mut muxer {
            Muxer::Matroska(mkv) => {
                mkv.sample(track.time as u64, picture, sync, sample.bytes(env, length)?)?;
            }
            Muxer::Android(write) => {
                // writeSample was resolved on platform's class with (ByteBuffer, int, long, boolean, boolean).
                unsafe {
                    env.call_method_unchecked(
                        platform,
                        *write,
                        ReturnType::Primitive(Primitive::Void),
                        &[
                            JValue::Object(sample.object()).as_jni(),
                            JValue::Int(length as i32).as_jni(),
                            JValue::Long(track.time).as_jni(),
                            JValue::Bool(picture.into()).as_jni(),
                            JValue::Bool(sync.into()).as_jni(),
                        ],
                    )
                }?;
            }
        }
        guard.written(env, length)?;
        track.step(env)?;
    }
    match muxer {
        Muxer::Matroska(mkv) => mkv.finish()?,
        Muxer::Android(_) => {
            env.call_method(platform, "finishMux", "()V", &[])?;
        }
    }
    Ok(container)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

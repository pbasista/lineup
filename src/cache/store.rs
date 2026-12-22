use super::{
    BUDGET_STEP, Coverage, CoverageMap, DownloadInfo, DownloadKind, DownloadMap, DownloadMode, GIB,
    MAX_PHOTO_BYTES, Replay, Span, random_name, valid_photo_key,
};
use crate::source::{VideoPolicy, video_id};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    ops::Bound::{Included, Unbounded},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const MAX_SCENE_BYTES: usize = 256 * 1024;
const SCENE_STAGE: &str = ".scene-stage-";
const JPEG_START: [u8; 3] = [0xff, 0xd8, 0xff];
const JPEG_END: [u8; 2] = [0xff, 0xd9];
const MIN_JPEG_BYTES: usize = JPEG_START.len() + JPEG_END.len();
const SCENE_DIGEST_BYTES: usize = 32;

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Eviction {
    Scene(Arc<str>, u64),
    Media(String),
    Photo(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Identity {
    pub key: String,
    pub item: String,
    pub track: Value,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) enum Kind {
    Audio,
    Combined,
    Video,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Revision {
    pub total: u64,
    pub validator: Option<String>,
    pub mime: Option<String>,
    pub expires: Option<u64>,
    // Earlier indexes stored only the time bound, not this directive.
    #[serde(default)]
    pub must_revalidate: bool,
}

impl Revision {
    pub fn matches(&self, other: &Self) -> bool {
        self.total == other.total && self.validator.is_some() && self.validator == other.validator
    }

    pub(super) fn fresh(&self) -> bool {
        self.fresh_at(now())
    }

    fn fresh_at(&self, at: u64) -> bool {
        self.expires
            .map_or(!self.must_revalidate, |expires| expires > at)
    }

    pub(super) fn allows_replay_at(&self, at: u64) -> bool {
        !self.must_revalidate || self.fresh_at(at)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Row {
    identity: Identity,
    revision: Revision,
    ranges: Vec<Span>,
    purge: bool,
}

impl Row {
    fn complete(&self) -> bool {
        self.ranges == [Span::whole(self.revision.total)]
    }

    fn replayable_at(&self, at: u64) -> bool {
        // A complete, permitted local copy needs neither revalidation nor
        // origin bytes. Partial data still follows the HTTP freshness rules.
        !self.purge && self.complete() && self.revision.allows_replay_at(at)
    }

    fn retainable_at(&self, at: u64) -> bool {
        !self.purge
            && (self.revision.validator.is_some()
                || self.revision.fresh_at(at)
                || self.replayable_at(at))
    }
}

pub(super) struct MediaFile {
    name: String,
    path: PathBuf,
}

impl MediaFile {
    pub fn open(&self) -> io::Result<File> {
        media_file(&self.path, false)
    }

    pub async fn read(&self) -> io::Result<tokio::fs::File> {
        tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .await
    }
}

#[derive(Clone)]
pub(crate) enum Download {
    Direct(DownloadTrack),
    Split {
        video: DownloadTrack,
        audio: DownloadTrack,
    },
    ExtractAudio {
        track: DownloadTrack,
        codec: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct DownloadTrack {
    pub(crate) kind: Kind,
    pub(crate) bytes: u64,
    pub(crate) ext: String,
    pub(crate) codec: String,
    // Eviction skips entries with a live lease, even after they are retired.
    file: Arc<MediaFile>,
}

impl DownloadTrack {
    fn lease(entry: &Entry) -> Self {
        let row = &entry.row;
        Self {
            kind: row.identity.kind,
            bytes: row.revision.total,
            ext: download_extension(row).to_owned(),
            codec: entry.codec().to_owned(),
            file: entry.file.clone(),
        }
    }

    pub(crate) fn open(&self) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.file.path)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() == self.bytes,
            "Cached download file changed"
        );
        Ok(file)
    }

    #[cfg(test)]
    pub(crate) fn fixture(path: PathBuf, kind: Kind, ext: &str, codec: &str) -> Self {
        Self {
            kind,
            bytes: fs::metadata(&path).unwrap().len(),
            ext: ext.to_owned(),
            codec: codec.to_owned(),
            file: Arc::new(MediaFile {
                name: String::new(),
                path,
            }),
        }
    }
}

fn download_extension(row: &Row) -> &'static str {
    if let Some(ext) = row.identity.track["ext"].as_str()
        && let Some(ext) = [
            "mp4", "m4a", "mov", "webm", "mkv", "mka", "ogg", "oga", "opus",
        ]
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(ext))
    {
        return ext;
    }

    // Older rows can have only the origin's Content-Type, without the extractor's extension.
    let mime = row.revision.mime.as_deref().unwrap_or_default();
    let mime = mime.split(';').next().unwrap_or_default().trim();
    let audio = row.identity.kind == Kind::Audio;
    [
        ("video/mp4", "mp4", "m4a"),
        ("audio/mp4", "mp4", "m4a"),
        ("application/mp4", "mp4", "m4a"),
        ("audio/x-m4a", "mp4", "m4a"),
        ("video/webm", "webm", "webm"),
        ("audio/webm", "webm", "webm"),
        ("video/x-matroska", "mkv", "mka"),
        ("audio/x-matroska", "mkv", "mka"),
        ("application/x-matroska", "mkv", "mka"),
        ("video/ogg", "ogg", "oga"),
        ("audio/ogg", "ogg", "oga"),
        ("application/ogg", "ogg", "oga"),
        ("video/quicktime", "mov", "mov"),
        ("audio/opus", "opus", "opus"),
    ]
    .into_iter()
    .find_map(|(known, video_ext, audio_ext)| {
        known
            .eq_ignore_ascii_case(mime)
            .then_some(if audio { audio_ext } else { video_ext })
    })
    .unwrap_or_default()
}

struct Entry {
    file: Arc<MediaFile>,
    row: Row,
    allocated: u64,
}

type VideoRank<'a> = ((u8, u64, u64, u32, bool), bool, u64, &'a str);
type RankedVideo<'a> = (&'a Entry, (VideoRank<'a>, &'a str));

#[derive(Default)]
struct DownloadCandidates<'a> {
    audio: Option<&'a Entry>,
    combined: Option<RankedVideo<'a>>,
    video: Option<RankedVideo<'a>>,
}

impl<'a> DownloadCandidates<'a> {
    fn add(&mut self, entry: &'a Entry) {
        let best = match entry.row.identity.kind {
            Kind::Audio => {
                fn rank(e: &Entry) -> (u64, &str, &str) {
                    (e.row.revision.total, &e.row.identity.key, &e.file.name)
                }
                if self.audio.is_none_or(|best| rank(entry) > rank(best)) {
                    self.audio = Some(entry);
                }
                return;
            }
            Kind::Combined => &mut self.combined,
            Kind::Video => &mut self.video,
        };
        // Rank saved variants by intrinsic quality, without a device's codec or resolution limits.
        let rank = (entry.video_rank(0), entry.file.name.as_str());
        if best.is_none_or(|(_, current)| rank > current) {
            *best = Some((entry, rank));
        }
    }

    fn select(self) -> Option<DownloadSelection<'a>> {
        let main = self
            .combined
            .into_iter()
            .chain(self.video.filter(|_| self.audio.is_some()))
            .max_by_key(|&(_, rank)| rank)
            .map(|(entry, _)| entry)
            .or(self.audio)?;
        let audio = if main.row.identity.kind == Kind::Video {
            self.audio
        } else {
            None
        };
        Some(DownloadSelection { main, audio })
    }

    fn lease_audio(self) -> Option<Download> {
        if let Some(audio) = self.audio {
            return Some(Download::Direct(DownloadTrack::lease(audio)));
        }
        let (combined, _) = self.combined?;
        Some(Download::ExtractAudio {
            track: DownloadTrack::lease(combined),
            codec: combined.row.identity.track["audio_codec"]
                .as_str()
                .map(str::to_owned),
        })
    }
}

struct DownloadSelection<'a> {
    main: &'a Entry,
    audio: Option<&'a Entry>,
}

impl DownloadSelection<'_> {
    fn info(self) -> DownloadInfo {
        let row = &self.main.row;
        let (kind, height, fps) = if row.identity.kind == Kind::Audio {
            (DownloadKind::Audio, 0, 0.0)
        } else {
            (DownloadKind::Video, self.main.height(), self.main.fps())
        };
        DownloadInfo {
            kind,
            height,
            fps,
            bytes: row.revision.total + self.audio.map_or(0, |audio| audio.row.revision.total),
            codec: self.main.codec().to_owned(),
        }
    }

    fn lease(self) -> Download {
        let main = DownloadTrack::lease(self.main);
        match self.audio {
            Some(audio) => Download::Split {
                video: main,
                audio: DownloadTrack::lease(audio),
            },
            None => Download::Direct(main),
        }
    }
}

#[derive(Clone)]
pub(super) struct Snapshot {
    pub identity: Identity,
    pub revision: Revision,
    pub ranges: Vec<Span>,
    pub file: Arc<MediaFile>,
}

impl Entry {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            identity: self.row.identity.clone(),
            revision: self.row.revision.clone(),
            ranges: self.row.ranges.clone(),
            file: self.file.clone(),
        }
    }
    fn reusable(&self) -> bool {
        !self.row.purge && self.row.revision.fresh()
    }
    fn reusable_at(&self, at: u64) -> bool {
        !self.row.purge && self.row.revision.fresh_at(at)
    }
    fn codec(&self) -> &str {
        self.row.identity.track["codec"]
            .as_str()
            .unwrap_or_default()
    }
    fn height(&self) -> u64 {
        self.row.identity.track["height"]
            .as_u64()
            .unwrap_or_default()
    }
    fn fps(&self) -> f64 {
        self.row.identity.track["fps"].as_f64().unwrap_or_default()
    }
    fn video_rank(&self, priority: u8) -> VideoRank<'_> {
        let identity = &self.row.identity;
        (
            VideoPolicy::rank(
                self.codec(),
                self.height(),
                identity.track["width"].as_u64().unwrap_or_default(),
                self.fps(),
                priority,
            ),
            identity.kind == Kind::Combined,
            self.row.revision.total,
            &identity.key,
        )
    }
}

pub(super) type Metrics = (u64, u64, u64, usize);

struct Photo {
    name: String,
    len: usize,
    allocated: u64,
    pinned: bool,
    accessed: u64,
}

pub(super) struct Store {
    db: Connection,
    dir: PathBuf,
    fs_dir: Arc<File>,
    block: u64,
    // Gate new disk allocations without blocking index access during preallocation.
    allocation: Arc<Mutex<()>>,
    entries: HashMap<String, Entry>,
    // Posters are indexed by their filenames, not by playable media coverage.
    scenes: HashMap<Arc<str>, BTreeMap<u64, u64>>,
    photos: BTreeMap<String, Photo>,
    pins: HashSet<String>,
    quota: Option<(u64, u64)>,
    reserved: u64,
    used: u64,
    pub epoch: u64,
    last_prune_day: u64,
    #[cfg(test)]
    test_pool: Option<u64>,
    // Drop the database and index before letting another process open this cache.
    _lock: File,
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let info = fs::symlink_metadata(path)?;
    ensure!(
        info.is_dir() && info.mode() & 0o077 == 0,
        "cache directory must be private"
    );
    Ok(())
}

fn space(file: &File) -> io::Result<(u64, u64)> {
    let mut fs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: file owns the descriptor and fstatvfs initializes fs on success.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let fs = unsafe { fs.assume_init() };
    let block = fs.f_frsize as u64;
    Ok(((fs.f_bavail as u64).saturating_mul(block), block.max(512)))
}

fn limit(free: u64, used: u64, percent: u64, gib: u64) -> u64 {
    let pool = free.saturating_add(used);
    let cap = if gib != 0 {
        gib.saturating_mul(GIB)
    } else {
        (u128::from(pool) * u128::from(percent) / 100) as u64
    };
    cap.min(pool.saturating_sub(GIB))
}

fn lower_hex(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn media_name(name: &str) -> bool {
    name.strip_suffix(".track")
        .is_some_and(|s| lower_hex(s, 32))
}

fn photo_name(name: &str) -> bool {
    name.strip_suffix(".photo")
        .is_some_and(|s| lower_hex(s, 32))
}

fn photo_allocation(metadata: fs::Metadata, len: usize, block: u64) -> Result<u64> {
    ensure!(
        (1..=MAX_PHOTO_BYTES).contains(&len)
            && metadata.is_file()
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0
            && metadata.len() == len as u64,
        "Invalid cached photo file"
    );
    // Bound the footprint of small markers even on filesystems with inline data.
    Ok(metadata.blocks().saturating_mul(512).max(block))
}

fn scene_name(name: &str) -> Option<(&str, u64)> {
    let (id, time) = name.strip_suffix(".scene")?.split_once('.')?;
    if !video_id(id) || !lower_hex(time, 16) {
        return None;
    }
    Some((id, u64::from_str_radix(time, 16).ok()?))
}

fn scene_path(dir: &Path, id: &str, ms: u64) -> PathBuf {
    dir.join(format!("{id}.{ms:016x}.scene"))
}

fn scene_metadata(file: &File) -> Result<fs::Metadata> {
    let metadata = file.metadata()?;
    let payload = metadata.len().saturating_sub(SCENE_DIGEST_BYTES as u64);
    ensure!(
        metadata.is_file()
            && metadata.nlink() == 1
            && (MIN_JPEG_BYTES as u64..=MAX_SCENE_BYTES as u64).contains(&payload),
        "invalid cached scene file"
    );
    Ok(metadata)
}

fn recover_scene(path: &Path) -> Result<u64> {
    let file = media_file(path, false)?;
    let metadata = scene_metadata(&file)?;
    let mut start = [0; JPEG_START.len()];
    let mut end = [0; JPEG_END.len()];
    file.read_exact_at(&mut start, 0)?;
    file.read_exact_at(
        &mut end,
        metadata.len() - (SCENE_DIGEST_BYTES + JPEG_END.len()) as u64,
    )?;
    ensure!(start == JPEG_START && end == JPEG_END, "invalid scene JPEG");
    Ok(metadata.blocks().saturating_mul(512))
}

fn is_scene_jpeg(jpeg: &[u8]) -> bool {
    jpeg.len() >= MIN_JPEG_BYTES && jpeg.starts_with(&JPEG_START) && jpeg.ends_with(&JPEG_END)
}

fn unlink(path: impl AsRef<Path>) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn media_file(path: &Path, create: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn valid_ranges(file: &File, row: &Row) -> Result<u64> {
    let metadata = file.metadata()?;
    let total = row.revision.total;
    ensure!(
        metadata.is_file()
            && metadata.nlink() == 1
            && total != 0
            && total <= i64::MAX as u64
            && !row.ranges.is_empty()
            && row.ranges.iter().all(|r| r.start < r.end && r.end <= total)
            && row.ranges.windows(2).all(|w| w[0].end < w[1].start),
        "invalid coverage"
    );
    let end = row.ranges.last().unwrap().end;
    ensure!(end <= metadata.len(), "truncated cache file");
    ensure!(
        row.revision.validator.is_some() || row.complete(),
        "unvalidated partial"
    );
    for &range in &row.ranges {
        // SEEK_HOLE verifies persisted coverage on filesystems that report sparse extents.
        let hole = unsafe { libc::lseek64(file.as_raw_fd(), range.start as i64, libc::SEEK_HOLE) };
        if hole < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) {
                break;
            }
            return Err(error.into());
        }
        ensure!(hole as u64 >= range.end, "hole in committed cache coverage");
    }
    if metadata.len() > end {
        file.set_len(end)?;
    }
    Ok(file.metadata()?.blocks().saturating_mul(512))
}

impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        private_dir(&root)?;
        let dir = root.join("media");
        private_dir(&dir)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join("cache.lock"))?;
        // SAFETY: lock is retained for the lifetime of the index.
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "cache is already in use"
        );
        let fs_dir = Arc::new(File::open(&dir)?);
        let (_, block) = space(&fs_dir)?;
        let db_path = root.join("index.sqlite3");
        let db = match Connection::open(&db_path).and_then(|db| {
            Self::schema(&db)?;
            Ok(db)
        }) {
            Ok(db) => db,
            Err(rusqlite::Error::SqliteFailure(code, _))
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                ) =>
            {
                // A corrupt cache index has no authority over media files.
                for name in [
                    "index.sqlite3",
                    "index.sqlite3-wal",
                    "index.sqlite3-shm",
                    "index.sqlite3-journal",
                ] {
                    match fs::remove_file(root.join(name)) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                let db = Connection::open(db_path)?;
                Self::schema(&db)?;
                db
            }
            Err(e) => return Err(e.into()),
        };
        let mut store = Self {
            db,
            dir,
            fs_dir,
            block,
            allocation: Arc::new(Mutex::new(())),
            entries: HashMap::new(),
            scenes: HashMap::new(),
            photos: BTreeMap::new(),
            pins: HashSet::new(),
            quota: None,
            reserved: 0,
            used: 0,
            epoch: 0,
            last_prune_day: 0,
            #[cfg(test)]
            test_pool: None,
            _lock: lock,
        };
        // Recovery removes invalid data, but quota eviction must wait for the saved settings.
        store.recover()?;
        Ok(store)
    }

    fn schema(db: &Connection) -> rusqlite::Result<()> {
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS media(name TEXT PRIMARY KEY, detail TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS photos(key TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                len INTEGER NOT NULL, pinned INTEGER NOT NULL, accessed INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS plays(item TEXT NOT NULL, day INTEGER NOT NULL,
                count INTEGER NOT NULL, last INTEGER NOT NULL, PRIMARY KEY(item, day));",
        )
    }

    fn recover(&mut self) -> Result<()> {
        let indexed = {
            let mut query = self.db.prepare("SELECT name, detail FROM media")?;
            query
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let at = now();
        for (name, detail) in indexed {
            let recovered = (|| -> Result<Entry> {
                ensure!(media_name(&name), "invalid cache file name");
                let row: Row = serde_json::from_str(&detail)?;
                ensure!(row.retainable_at(at), "unusable cache entry");
                let path = self.dir.join(&name);
                let file = media_file(&path, false)?;
                let allocated = valid_ranges(&file, &row)?;
                Ok(Entry {
                    file: Arc::new(MediaFile {
                        name: name.clone(),
                        path,
                    }),
                    row,
                    allocated,
                })
            })();
            match recovered {
                Ok(entry) => {
                    self.used = self.used.saturating_add(entry.allocated);
                    self.entries.insert(name, entry);
                }
                Err(_) => {
                    self.db
                        .execute("DELETE FROM media WHERE name=?1", [&name])?;
                }
            }
        }
        let photos = self.recover_photos()?;
        let known_photos: HashSet<_> = photos.values().map(|p| p.name.as_str()).collect();
        for path in fs::read_dir(&self.dir)? {
            let path = path?;
            let name = path.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some((id, ms)) = scene_name(name) {
                if let Ok(allocated) = recover_scene(&path.path()) {
                    self.add_scene(id, ms, allocated);
                    continue;
                }
            } else if !name.starts_with(SCENE_STAGE)
                && !(media_name(name) && !self.entries.contains_key(name))
                && !(photo_name(name) && !known_photos.contains(name))
            {
                continue;
            }
            if !path.file_type()?.is_dir() {
                unlink(path.path())?;
            }
        }
        drop(known_photos);
        self.photos = photos;
        self.prune_plays()?;
        Ok(())
    }

    fn recover_photos(&mut self) -> Result<BTreeMap<String, Photo>> {
        let mut photos = BTreeMap::new();
        let mut invalid = Vec::new();
        {
            let mut query = self
                .db
                .prepare("SELECT key, name, len, pinned, accessed FROM photos")?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let recovered = (|| -> Result<Photo> {
                    let name: String = row.get(1)?;
                    let len = row.get(2)?;
                    ensure!(
                        !key.is_empty() && valid_photo_key(&key) && photo_name(&name),
                        "Invalid photo cache index entry"
                    );
                    let allocated = photo_allocation(
                        fs::symlink_metadata(self.dir.join(&name))?,
                        len,
                        self.block,
                    )?;
                    Ok(Photo {
                        name,
                        len,
                        allocated,
                        pinned: row.get(3)?,
                        accessed: row.get(4)?,
                    })
                })();
                match recovered {
                    Ok(entry) => {
                        self.used = self.used.saturating_add(entry.allocated);
                        photos.insert(key, entry);
                    }
                    Err(_) => invalid.push(key),
                }
            }
        }
        self.forget_photos(&invalid)?;
        Ok(photos)
    }

    fn persist(&self, name: &str, row: &Row) -> Result<()> {
        self.db.execute("INSERT INTO media VALUES(?1, ?2) ON CONFLICT(name) DO UPDATE SET detail=excluded.detail",
            params![name, serde_json::to_string(row)?])?;
        Ok(())
    }

    pub fn configure(&mut self, percent: u64, gib: u64) {
        self.quota = Some((percent.min(100), gib));
        self.trim(0);
    }

    pub fn enabled(&self) -> bool {
        self.quota
            .is_some_and(|(percent, gib)| percent != 0 || gib != 0)
    }
    pub fn pin(&mut self, id: &str) {
        self.pins.insert(id.to_owned());
    }
    pub fn unpin(&mut self, id: &str) {
        self.pins.remove(id);
        self.trim(0);
    }

    pub fn release_all(&mut self) {
        self.pins.clear();
        self.trim(0);
    }

    pub fn find(&self, key: &str) -> Option<Snapshot> {
        self.candidate(key, false)
    }

    pub fn candidate(&self, key: &str, allow_stale: bool) -> Option<Snapshot> {
        let at = now();
        self.entries
            .values()
            .filter(|e| {
                e.row.identity.key == key
                    && !e.row.purge
                    && !e.row.ranges.is_empty()
                    && (e.row.revision.fresh_at(at)
                        || (allow_stale && e.row.revision.validator.is_some()))
            })
            .max_by_key(|e| {
                (
                    e.row.revision.fresh_at(at),
                    e.row.complete(),
                    e.row.ranges.iter().map(|r| r.len()).sum::<u64>(),
                )
            })
            .map(Entry::snapshot)
    }

    // Only a fresh response for this exact representation can renew existing
    // ranges. The old file may have been cleared or retired during the probe.
    pub fn renew(
        &mut self,
        snapshot: Snapshot,
        revision: Revision,
        epoch: u64,
    ) -> Option<Snapshot> {
        let name = &snapshot.file.name;
        let entry = self.entries.get(name)?;
        if self.epoch != epoch
            || !self.enabled()
            || entry.row.purge
            || !revision.fresh()
            || !entry.row.revision.matches(&revision)
        {
            return None;
        }
        let mut row = entry.row.clone();
        row.revision = revision;
        self.persist(name, &row).ok()?;
        let entry = self.entries.get_mut(name)?;
        entry.row = row;
        Some(entry.snapshot())
    }

    pub fn lookup(
        &self,
        id: &str,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8>,
    ) -> Option<(Option<Snapshot>, Option<Snapshot>)> {
        let (video, audio) = self.replay(id, mode, priority)?;
        Some((video.map(Entry::snapshot), audio.map(Entry::snapshot)))
    }

    pub fn has_replay(
        &self,
        id: &str,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8>,
    ) -> bool {
        // An optional scene can't determine whether audio can start.
        let mode = if mode == Replay::AudioScenes {
            Replay::Audio
        } else {
            mode
        };
        self.replay(id, mode, priority).is_some()
    }

    fn replay(
        &self,
        id: &str,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8>,
    ) -> Option<(Option<&Entry>, Option<&Entry>)> {
        if !self.enabled() {
            return None;
        }
        let at = now();
        let candidates = || {
            self.entries
                .values()
                .filter(|e| e.row.identity.item == id && e.row.replayable_at(at))
        };
        let audio = candidates()
            .filter_map(|e| {
                let identity = &e.row.identity;
                if identity.kind != Kind::Audio
                    && !(mode != Replay::Video && identity.kind == Kind::Combined)
                {
                    return None;
                }
                Some((e, priority(identity.kind, &identity.track)?))
            })
            .max_by_key(|&(e, rank)| {
                let identity = &e.row.identity;
                (
                    rank,
                    identity.kind == Kind::Audio,
                    e.row.revision.total,
                    &identity.key,
                )
            });
        if mode != Replay::Video {
            let audio = audio?.0;
            let preview = if mode == Replay::AudioScenes {
                candidates()
                    .filter(|e| {
                        let identity = &e.row.identity;
                        match identity.kind {
                            Kind::Video => priority(identity.kind, &identity.track).is_some(),
                            Kind::Combined => VideoPolicy::scene_codec(
                                identity.track["codec"].as_str().unwrap_or_default(),
                            ),
                            Kind::Audio => false,
                        }
                    })
                    .min_by_key(|e| {
                        (
                            e.row.identity.track["height"].as_u64().unwrap_or_default(),
                            e.row.revision.total,
                        )
                    })
            } else {
                None
            };
            return Some((preview, Some(audio)));
        }
        let (video, _) = candidates()
            .filter_map(|e| {
                let identity = &e.row.identity;
                if identity.kind == Kind::Audio || (identity.kind == Kind::Video && audio.is_none())
                {
                    return None;
                }
                let rank = priority(identity.kind, &identity.track)?;
                Some((e, rank))
            })
            .max_by_key(|&(e, priority)| {
                let audio_rank = if e.row.identity.kind == Kind::Video {
                    audio.unwrap().1
                } else {
                    0
                };
                (audio_rank, e.video_rank(priority))
            })?;
        Some((
            Some(video),
            (video.row.identity.kind == Kind::Video).then(|| audio.unwrap().0),
        ))
    }

    pub fn scene_times(&self, id: &str) -> Vec<u64> {
        if !self.enabled() {
            return Vec::new();
        }
        self.scenes
            .get(id)
            .map_or_else(Vec::new, |times| times.keys().copied().collect())
    }

    pub fn scene_jpeg(&mut self, id: &str, ms: u64) -> Option<Vec<u8>> {
        if !self.enabled() || !self.scenes.get(id)?.contains_key(&ms) {
            return None;
        }
        let jpeg = (|| -> Result<Vec<u8>> {
            let mut file = media_file(&scene_path(&self.dir, id, ms), false)?;
            let len = scene_metadata(&file)?.len() as usize - SCENE_DIGEST_BYTES;
            let mut jpeg = vec![0; len];
            file.read_exact(&mut jpeg)?;
            let mut digest = [0; SCENE_DIGEST_BYTES];
            file.read_exact(&mut digest)?;
            let expected: [u8; SCENE_DIGEST_BYTES] = Sha256::digest(&jpeg).into();
            ensure!(
                is_scene_jpeg(&jpeg) && expected == digest,
                "invalid scene JPEG"
            );
            Ok(jpeg)
        })()
        .ok();
        if jpeg.is_none() {
            let _ = self.remove_scene(id, ms);
        }
        jpeg
    }

    pub fn save_scene(&mut self, id: &str, ms: u64, jpeg: &[u8]) -> Result<()> {
        ensure!(
            self.enabled() && video_id(id) && jpeg.len() <= MAX_SCENE_BYTES && is_scene_jpeg(jpeg),
            "invalid scene or cache disabled"
        );
        if self
            .scenes
            .get(id)
            .is_some_and(|times| times.contains_key(&ms))
        {
            return Ok(());
        }
        let size = (jpeg.len() + SCENE_DIGEST_BYTES) as u64;
        let estimated = size.div_ceil(self.block) * self.block;
        ensure!(self.trim(estimated), "cache is full or pinned");

        let mut file = tempfile::Builder::new()
            .prefix(SCENE_STAGE)
            .tempfile_in(&self.dir)?;
        file.write_all(jpeg)?;
        // Keep integrity metadata with the poster; check it only when requested.
        file.write_all(&Sha256::digest(jpeg))?;
        file.as_file().sync_data()?;
        let allocated = file.as_file().metadata()?.blocks().saturating_mul(512);
        if allocated > estimated {
            // Account for filesystems with coarser allocation than f_frsize.
            self.used += allocated;
            let fits = self.trim(0);
            self.used -= allocated;
            ensure!(fits, "cache is full or pinned");
        }

        // Publish only the fully written file, with no second index write.
        let path = scene_path(&self.dir, id, ms);
        let dir = File::open(&self.dir)?;
        file.persist(&path).map_err(|e| e.error)?;
        self.add_scene(id, ms, allocated);
        if let Err(e) = dir.sync_all() {
            let _ = self.remove_scene(id, ms);
            return Err(e.into());
        }
        Ok(())
    }

    fn add_scene(&mut self, id: &str, ms: u64, allocated: u64) {
        if let Some(times) = self.scenes.get_mut(id) {
            times.insert(ms, allocated);
        } else {
            self.scenes
                .insert(Arc::from(id), BTreeMap::from([(ms, allocated)]));
        }
        self.used = self.used.saturating_add(allocated);
    }

    fn remove_scene(&mut self, id: &str, ms: u64) -> Result<()> {
        unlink(scene_path(&self.dir, id, ms))?;
        let times = self.scenes.get_mut(id).unwrap();
        let allocated = times.remove(&ms).unwrap();
        self.used = self.used.saturating_sub(allocated);
        if times.is_empty() {
            self.scenes.remove(id);
        }
        Ok(())
    }

    fn clear_scenes(&mut self) -> Result<()> {
        let mut changed = false;
        let mut error = None;
        self.scenes.retain(|id, times| {
            times.retain(
                |&ms, allocated| match unlink(scene_path(&self.dir, id, ms)) {
                    Ok(()) => {
                        changed = true;
                        self.used = self.used.saturating_sub(*allocated);
                        false
                    }
                    Err(e) => {
                        error.get_or_insert(e);
                        true
                    }
                },
            );
            !times.is_empty()
        });
        if changed {
            File::open(&self.dir)?.sync_all()?;
        }
        error.map_or(Ok(()), |e| Err(e.into()))
    }

    fn photo_entries<'a>(
        &'a self,
        prefix: &'a str,
    ) -> impl Iterator<Item = (&'a String, &'a Photo)> {
        self.photos
            .range::<str, _>((Included(prefix), Unbounded))
            .take_while(move |(key, _)| key.starts_with(prefix))
    }

    pub(super) fn photo_keys(&self, prefix: &str) -> HashSet<String> {
        self.photo_entries(prefix)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(super) fn contains_photo(&self, key: &str) -> bool {
        self.photos.contains_key(key)
    }

    pub(super) fn read_photo(store: &Mutex<Self>, key: &str) -> Result<Option<Bytes>> {
        let (file, len) = {
            let mut store = store.lock().unwrap();
            let Some(entry) = store.photos.get(key) else {
                return Ok(None);
            };
            let file = (|| -> Result<File> {
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(store.dir.join(&entry.name))?;
                photo_allocation(file.metadata()?, entry.len, store.block)?;
                Ok(file)
            })();
            let Ok(file) = file else {
                store.unlink_photo(key)?;
                store.db.execute("DELETE FROM photos WHERE key=?1", [key])?;
                return Ok(None);
            };
            let entry = store.photos.get_mut(key).unwrap();
            // Touch in memory, not SQLite, on the read path.
            entry.accessed = now();
            (file, entry.len)
        };
        // Do not hold the shared index while reading an entire preview or chunk.
        let mut data = Vec::with_capacity(len);
        file.take(len as u64).read_to_end(&mut data)?;
        ensure!(data.len() == len, "Truncated cached photo file");
        Ok(Some(Bytes::from(data)))
    }

    pub(super) fn put_photo(
        store: &Mutex<Self>,
        key: String,
        data: &[u8],
        pinned: bool,
    ) -> Result<()> {
        let allocation = store.lock().unwrap().allocation_gate();
        let (name, path, dir, block, estimated, epoch) = {
            let _allocation = allocation.lock().unwrap();
            let mut store = store.lock().unwrap();
            ensure!(store.enabled(), "Cache writes disabled");
            let estimated = (data.len() as u64).div_ceil(store.block) * store.block;
            ensure!(store.trim(estimated), "Cache is full or pinned");
            store.reserved += estimated;
            let name = format!("{}.photo", random_name());
            let path = store.dir.join(&name);
            (
                name,
                path,
                store.fs_dir.clone(),
                store.block,
                estimated,
                store.epoch,
            )
        };

        let output = media_file(&path, true);
        let created = output.is_ok();
        let result = (|| {
            let mut file = output?;
            file.write_all(data)?;
            file.sync_data()?;
            let allocated = photo_allocation(file.metadata()?, data.len(), block)?;
            dir.sync_all()?;
            Ok::<_, anyhow::Error>(allocated)
        })();

        let result = {
            let _allocation = allocation.lock().unwrap();
            let mut store = store.lock().unwrap();
            store.reserved -= estimated;
            result.and_then(|allocated| {
                ensure!(
                    store.enabled() && store.epoch == epoch,
                    "Cache writes disabled"
                );
                // Actual allocation can exceed the estimate, or the quota can
                // have changed while the body was being written.
                store.used += allocated;
                let (limit, free) = store.budget();
                let fits = (store.used.saturating_add(store.reserved) <= limit
                    && store.reserved <= free.saturating_sub(GIB))
                    || store.trim(0);
                store.used -= allocated;
                ensure!(fits, "Cache is full or pinned");
                let previous = store.unlink_photo(&key)?;
                let pinned = pinned || previous.is_some_and(|entry| entry.pinned);
                let accessed = now();
                store.db.execute(
                    "INSERT INTO photos VALUES(?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(key) DO UPDATE SET name=excluded.name, len=excluded.len,
                     pinned=excluded.pinned, accessed=excluded.accessed",
                    params![key, name, data.len(), pinned, accessed],
                )?;
                store.photos.insert(
                    key,
                    Photo {
                        name,
                        len: data.len(),
                        allocated,
                        pinned,
                        accessed,
                    },
                );
                store.used += allocated;
                Ok(())
            })
        };
        if created && result.is_err() {
            let _ = unlink(path);
        }
        result
    }

    fn unlink_photo(&mut self, key: &str) -> Result<Option<Photo>> {
        let Some(entry) = self.photos.get(key) else {
            return Ok(None);
        };
        unlink(self.dir.join(&entry.name))?;
        self.used -= entry.allocated;
        Ok(self.photos.remove(key))
    }

    fn forget_photos(&mut self, keys: &[String]) -> Result<()> {
        if !keys.is_empty() {
            let transaction = self.db.transaction()?;
            {
                let mut delete = transaction.prepare_cached("DELETE FROM photos WHERE key=?1")?;
                for key in keys {
                    delete.execute([key])?;
                }
            }
            transaction.commit()?;
        }
        Ok(())
    }

    pub(super) fn remove_photo_prefix(&mut self, prefix: &str) -> Result<()> {
        let mut keys: Vec<_> = self
            .photo_entries(prefix)
            .map(|(key, _)| key.clone())
            .collect();
        let mut error = None;
        keys.retain(|key| match self.unlink_photo(key) {
            Ok(_) => true,
            Err(e) => {
                error.get_or_insert(e);
                false
            }
        });
        self.forget_photos(&keys)?;
        error.map_or(Ok(()), Err)
    }

    pub(super) fn pin_photo_prefix(&mut self, prefix: &str, pinned: bool) -> Result<()> {
        if !self
            .photo_entries(prefix)
            .any(|(_, entry)| entry.pinned != pinned)
        {
            return Ok(());
        }
        // Keys and prefixes never contain glob metacharacters.
        self.db.execute(
            "UPDATE photos SET pinned=?2 WHERE key GLOB ?1 AND pinned<>?2",
            params![format!("{prefix}*"), pinned],
        )?;
        for (_, entry) in self
            .photos
            .range_mut::<str, _>((Included(prefix), Unbounded))
            .take_while(|(key, _)| key.starts_with(prefix))
        {
            entry.pinned = pinned;
        }
        if !pinned {
            self.trim(0);
        }
        Ok(())
    }

    pub fn clear(&mut self) -> Result<()> {
        self.epoch = self.epoch.wrapping_add(1);
        self.remove_photo_prefix("")?;
        self.retire(|_, _| true)?;
        self.clear_scenes()?;
        self.db.execute("DELETE FROM plays", [])?;
        self.trim(0);
        Ok(())
    }

    fn retire(&mut self, test: impl Fn(&str, &Row) -> bool) -> Result<()> {
        let names = self
            .entries
            .iter()
            .filter(|(name, e)| !e.row.purge && test(name, &e.row))
            .map(|(n, _)| n.clone())
            .collect::<Vec<_>>();
        for name in names {
            let e = self.entries.get_mut(&name).unwrap();
            e.row.purge = true;
            let detail = serde_json::to_string(&e.row)?;
            self.db.execute(
                "UPDATE media SET detail=?2 WHERE name=?1",
                params![name, detail],
            )?;
        }
        Ok(())
    }

    pub fn invalidate(&mut self, key: &str, epoch: u64) -> Result<()> {
        if epoch == self.epoch {
            self.retire(|_, r| r.identity.key == key)?;
            self.trim(0);
        }
        Ok(())
    }

    pub fn start(
        &mut self,
        identity: &Identity,
        revision: &Revision,
        epoch: u64,
    ) -> Result<Arc<MediaFile>> {
        ensure!(
            epoch == self.epoch && self.enabled() && revision.fresh(),
            "cache writes disabled"
        );
        let (limit, _) = self.budget();
        ensure!(
            revision
                .total
                .div_ceil(self.block)
                .saturating_mul(self.block)
                <= limit,
            "track exceeds cache budget"
        );
        if let Some(e) = self.entries.values().find(|e| {
            e.row.identity.key == identity.key && e.reusable() && e.row.revision.matches(revision)
        }) {
            return Ok(e.file.clone());
        }
        if revision.validator.is_some() {
            self.retire(|_, r| {
                r.identity.key == identity.key
                    && (!r.revision.fresh() || !r.revision.matches(revision))
            })?;
        }
        let name = format!("{}.track", random_name());
        let path = self.dir.join(&name);
        media_file(&path, true)?;
        let file = Arc::new(MediaFile {
            name: name.clone(),
            path,
        });
        // The unindexed name is staging. A committed SQLite row is the publication point.
        self.entries.insert(
            name,
            Entry {
                file: file.clone(),
                allocated: 0,
                row: Row {
                    identity: identity.clone(),
                    revision: revision.clone(),
                    ranges: Vec::new(),
                    purge: false,
                },
            },
        );
        Ok(file)
    }

    pub fn reserve(
        &mut self,
        file: &MediaFile,
        epoch: u64,
        start: u64,
        end: u64,
    ) -> Result<(u64, u64)> {
        ensure!(
            epoch == self.epoch && self.enabled(),
            "cache writes disabled"
        );
        let e = &self.entries[&file.name];
        ensure!(e.reusable(), "cache revision retired");
        let size = e
            .row
            .revision
            .total
            .div_ceil(self.block)
            .saturating_mul(self.block);
        ensure!(size <= self.budget().0, "track exceeds cache budget");
        let through = end.min(start.saturating_add(BUDGET_STEP));
        let mut through = through;
        let mut needed = through
            .div_ceil(self.block)
            .saturating_sub(start / self.block)
            .saturating_mul(self.block);
        if !self.trim(needed) {
            // A small residual budget may still accept the current buffer.
            through = end.min(start.saturating_add(super::CHUNK as u64));
            needed = through
                .div_ceil(self.block)
                .saturating_sub(start / self.block)
                .saturating_mul(self.block);
            ensure!(self.trim(needed), "cache is full or pinned");
        }
        self.reserved = self.reserved.saturating_add(needed);
        Ok((through, needed))
    }

    pub fn unreserve(&mut self, file: &MediaFile, output: &File, bytes: u64) {
        self.reserved -= bytes;
        if let Ok(metadata) = output.metadata() {
            let e = self.entries.get_mut(&file.name).unwrap();
            let allocated = metadata.blocks().saturating_mul(512);
            self.used = self
                .used
                .saturating_sub(e.allocated)
                .saturating_add(allocated);
            e.allocated = allocated;
        }
    }

    pub fn commit(
        &mut self,
        file: &MediaFile,
        output: &File,
        revision: &Revision,
        span: Span,
        epoch: u64,
    ) -> Result<()> {
        ensure!(
            self.epoch == epoch && self.enabled(),
            "cache writes disabled"
        );
        let e = &self.entries[&file.name];
        let length = output.metadata()?.len();
        let at = now();
        ensure!(
            e.reusable_at(at) && revision.fresh_at(at) && span.end <= length,
            "invalid cache coverage"
        );
        // Coverage is already sorted and non-adjacent. Replace the touching
        // run with one span without sorting or allocating a second range list.
        let ranges = &e.row.ranges;
        let first = ranges.partition_point(|r| r.end < span.start);
        let count = ranges[first..].partition_point(|r| r.start <= span.end);
        let last = first + count;
        let len = ranges.len() - count + 1;
        ensure!(len <= 1024, "too many cached fragments");
        let mut merged = Vec::with_capacity(len);
        merged.extend_from_slice(&ranges[..first]);
        merged.push(if count == 0 {
            span
        } else {
            Span {
                start: span.start.min(ranges[first].start),
                end: span.end.max(ranges[last - 1].end),
            }
        });
        merged.extend_from_slice(&ranges[last..]);
        let mut row = Row {
            identity: e.row.identity.clone(),
            revision: e.row.revision.clone(),
            ranges: merged,
            purge: false,
        };
        // An older freshness bound cannot be lengthened by a different partial response.
        row.revision.expires = match (row.revision.expires, revision.expires) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        row.revision.must_revalidate |= revision.must_revalidate;
        if row.complete() {
            ensure!(
                length == row.revision.total,
                "invalid completed cache length"
            );
            if revision.validator.is_none() {
                self.retire(|name, previous| {
                    name != file.name
                        && previous.identity.key == row.identity.key
                        && !previous.ranges.is_empty()
                })?;
            }
        }
        self.persist(&file.name, &row)
            .context("commit cache coverage")?;
        self.entries.get_mut(&file.name).unwrap().row = row;
        Ok(())
    }

    fn removable(&self, e: &Entry) -> bool {
        Arc::strong_count(&e.file) == 1 && !self.pins.contains(&e.row.identity.item)
    }

    fn remove(&mut self, name: &str) -> Result<()> {
        unlink(self.dir.join(name))?;
        if let Some(e) = self.entries.remove(name) {
            self.used = self.used.saturating_sub(e.allocated);
        }
        self.db.execute("DELETE FROM media WHERE name=?1", [name])?;
        Ok(())
    }

    fn free_override(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(pool) = self.test_pool {
            return Some(pool.saturating_sub(self.used));
        }
        None
    }

    fn budget(&self) -> (u64, u64) {
        let cap = |free| {
            self.quota
                .map_or(0, |(percent, gib)| limit(free, self.used, percent, gib))
        };
        if let Some(free) = self.free_override() {
            return (cap(free), free);
        }
        let Ok((free, _)) = space(&self.fs_dir) else {
            return (0, 0);
        };
        (cap(free), free)
    }

    pub(super) fn allocation_gate(&self) -> Arc<Mutex<()>> {
        self.allocation.clone()
    }

    pub(super) fn export_file(store: &Mutex<Self>, input_bytes: u64) -> Result<(File, u64)> {
        let (dir, block, allocation) = {
            let store = store.lock().unwrap();
            (store.dir.clone(), store.block, store.allocation_gate())
        };
        // Allow space for container framing and its indexes, without reserving
        // an unbounded multiple of the input tracks.
        let margin = (input_bytes / 16).clamp(1 << 20, 64 << 20);
        let bytes = input_bytes
            .checked_add(margin)
            .and_then(|size| size.div_ceil(block).checked_mul(block))
            .and_then(|size| libc::off64_t::try_from(size).ok())
            .context("Temporary media export is too large")?;

        let _allocation = allocation.lock().unwrap();
        let file = tempfile::tempfile_in(dir).context("Could not create temporary media export")?;
        Self::check_export_space(store, &file, bytes as u64)?;
        // SAFETY: file owns the descriptor and bytes fits off64_t. KEEP_SIZE
        // reserves extents without extending the file that FFmpeg will write.
        if unsafe { libc::fallocate64(file.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, 0, bytes) } != 0
        {
            return Err(io::Error::last_os_error())
                .context("Could not reserve temporary media export");
        }
        // Filesystem allocation granularity and metadata can consume more than
        // the rounded estimate; do not keep the file if that crossed the floor.
        Self::check_export_space(store, &file, 0)?;
        Ok((file, bytes as u64))
    }

    fn check_export_space(store: &Mutex<Self>, file: &File, bytes: u64) -> Result<()> {
        // Under the allocation gate, outstanding track writes can finish but
        // no writer can reserve more space. Read their reservations before
        // measuring free space, so completed writes cannot escape both checks.
        let (used, reserved, quota, free_override) = {
            let store = store.lock().unwrap();
            (
                store.used,
                store.reserved,
                store.quota,
                store.free_override(),
            )
        };
        let free = match free_override {
            Some(free) => free,
            None => {
                space(file)
                    .context("Could not measure media export space")?
                    .0
            }
        }
        .saturating_sub(bytes);
        ensure!(
            free >= GIB && reserved <= free - GIB,
            "Not enough working space for temporary media export"
        );
        if let Some((percent, gib)) = quota {
            ensure!(
                used.saturating_add(reserved) <= limit(free, used, percent, gib),
                "Not enough working space to export without evicting cached media"
            );
        }
        Ok(())
    }

    pub fn trim(&mut self, needed: u64) -> bool {
        if self.quota.is_none() {
            return needed == 0;
        }
        let at = now();
        let abandoned = self
            .entries
            .iter()
            .filter(|(_, e)| {
                (!e.row.retainable_at(at) || e.row.ranges.is_empty()) && self.removable(e)
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in abandoned {
            let _ = self.remove(&name);
        }
        let (limit, free) = self.budget();
        if needed > limit {
            return false;
        }
        let extra = needed.saturating_add(self.reserved);
        let shortage = self
            .used
            .saturating_add(extra)
            .saturating_sub(limit)
            .max(extra.saturating_sub(free.saturating_sub(GIB)));
        if shortage == 0 {
            return true;
        }
        let ranks = self.ranks().unwrap_or_default();
        let media = self
            .entries
            .iter()
            .filter(|(_, e)| self.removable(e))
            .map(|(name, e)| {
                let (count, time) = ranks.get(&e.row.identity.item).copied().unwrap_or_default();
                (
                    e.row.replayable_at(at),
                    count,
                    time,
                    Eviction::Media(name.clone()),
                    e.allocated,
                )
            });
        let scenes = self
            .scenes
            .iter()
            .filter(|(id, _)| !self.pins.contains(id.as_ref()))
            .flat_map(|(id, times)| {
                let (count, time) = ranks.get(id.as_ref()).copied().unwrap_or_default();
                times.iter().map(move |(&ms, &allocated)| {
                    (
                        true,
                        count,
                        time,
                        Eviction::Scene(id.clone(), ms),
                        allocated,
                    )
                })
            });
        let photos = self
            .photos
            .iter()
            .filter(|(_, entry)| !entry.pinned)
            .map(|(key, entry)| {
                (
                    true,
                    0,
                    entry.accessed,
                    Eviction::Photo(key.clone()),
                    entry.allocated,
                )
            });
        let mut candidates: Vec<_> = media.chain(scenes).chain(photos).collect();
        let reclaimable = candidates
            .iter()
            .fold(0u64, |sum, c| sum.saturating_add(c.4));
        if needed != 0 && reclaimable < shortage {
            return false;
        }
        candidates.sort_unstable();
        let target = shortage
            .saturating_add((limit / 100).min(8 * 1024 * 1024))
            .min(reclaimable);
        let mut reclaimed = 0u64;
        let mut removed_photos = Vec::new();
        for (_, _, _, entry, allocated) in candidates {
            if reclaimed >= target
                || (reclaimed >= shortage && allocated > target.saturating_sub(reclaimed))
            {
                break;
            }
            let removed = match entry {
                Eviction::Scene(id, ms) => self.remove_scene(&id, ms),
                Eviction::Media(name) => self.remove(&name),
                Eviction::Photo(key) => self.unlink_photo(&key).map(|_| removed_photos.push(key)),
            };
            if removed.is_ok() {
                reclaimed = reclaimed.saturating_add(allocated);
            }
        }
        let _ = self.forget_photos(&removed_photos);
        let (limit, free) = self.budget();
        self.used.saturating_add(extra) <= limit && extra <= free.saturating_sub(GIB)
    }

    fn prune_plays(&mut self) -> Result<()> {
        let today = now() / 86400;
        if today != self.last_prune_day {
            // Retain one old day if necessary to break zero-frequency ties by last play.
            self.db.execute("DELETE FROM plays AS prior WHERE prior.day < ?1
                AND EXISTS (SELECT 1 FROM plays AS newer WHERE newer.item=prior.item AND newer.day>prior.day)",
                [today.saturating_sub(29) as i64],
            )?;
            self.last_prune_day = today;
        }
        Ok(())
    }

    pub fn played(&mut self, id: &str) -> Result<()> {
        self.prune_plays()?;
        let at = now() as i64;
        self.db.execute("INSERT INTO plays VALUES (?1, ?2, 1, ?3) ON CONFLICT(item,day) DO UPDATE SET count=count+1, last=excluded.last",
            params![id, at / 86400, at])?;
        Ok(())
    }

    fn ranks(&self) -> Result<HashMap<String, (u64, u64)>> {
        let mut q = self.db.prepare(
            "SELECT item, sum(CASE WHEN day >= ?1 THEN count ELSE 0 END), max(last)
             FROM plays GROUP BY item",
        )?;
        let ranks = q
            .query_map([((now() / 86400).saturating_sub(29)) as i64], |r| {
                Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ranks)
    }

    pub fn metrics(&self) -> Metrics {
        self.measure(|_, _| ())
    }

    pub fn metrics_and_coverage(
        &self,
        ids: &HashSet<String>,
        mode: Replay,
        priority: impl Fn(Kind, &Value) -> Option<u8>,
    ) -> (Metrics, (CoverageMap, DownloadMap)) {
        if ids.is_empty() || !self.enabled() {
            return (self.metrics(), Default::default());
        }

        #[derive(Default)]
        struct Complete {
            audio: bool,
            video: bool,
            combined: bool,
        }

        let mut candidates = HashMap::<&str, (Option<Complete>, DownloadCandidates<'_>)>::new();
        let metrics = self.measure(|entry, replayable| {
            let row = &entry.row;
            let identity = &row.identity;
            let id = identity.item.as_str();
            if row.ranges.is_empty() || !ids.contains(id) {
                return;
            }
            let compatible = (mode == Replay::Video || identity.kind != Kind::Video)
                && priority(identity.kind, &identity.track).is_some();
            if !compatible && !replayable {
                return;
            }
            let (coverage, download) = candidates.entry(id).or_default();
            if compatible {
                // An audio scene is optional; full coverage only needs complete audio.
                let tracks = coverage.get_or_insert_with(Complete::default);
                if replayable {
                    match identity.kind {
                        Kind::Audio => tracks.audio = true,
                        Kind::Video => tracks.video = true,
                        Kind::Combined => tracks.combined = true,
                    }
                }
            }
            if replayable {
                download.add(entry);
            }
        });
        let mut coverage = CoverageMap::new();
        let mut downloads = DownloadMap::new();
        for (id, (tracks, download)) in candidates {
            if let Some(tracks) = tracks {
                let full =
                    tracks.combined || (tracks.audio && (mode != Replay::Video || tracks.video));
                let state = if full {
                    Coverage::Full
                } else {
                    Coverage::Partial
                };
                coverage.insert(id.to_owned(), state);
            }
            if let Some(selection) = download.select() {
                downloads.insert(id.to_owned(), selection.info());
            }
        }
        (metrics, (coverage, downloads))
    }

    pub fn downloads(&self, ids: Vec<String>, mode: DownloadMode) -> HashMap<String, Download> {
        if ids.is_empty() || !self.enabled() {
            return HashMap::new();
        }
        let mut candidates = ids
            .into_iter()
            .map(|id| (id, DownloadCandidates::default()))
            .collect::<HashMap<_, _>>();
        let at = now();
        for entry in self.entries.values() {
            if let Some(choice) = candidates.get_mut(&entry.row.identity.item)
                && entry.row.replayable_at(at)
            {
                choice.add(entry);
            }
        }
        candidates
            .into_iter()
            .filter_map(|(id, choice)| {
                let download = match mode {
                    DownloadMode::Media => choice.select()?.lease(),
                    DownloadMode::Audio => choice.lease_audio()?,
                };
                Some((id, download))
            })
            .collect()
    }

    fn measure<'a>(&'a self, mut visit: impl FnMut(&'a Entry, bool)) -> Metrics {
        let (limit, free) = self.budget();
        if !self.enabled() {
            return (self.used, limit, free, 0);
        }
        let at = now();
        let mut complete = HashSet::new();
        for entry in self.entries.values() {
            let replayable = entry.row.replayable_at(at);
            if !replayable && !entry.reusable_at(at) {
                continue;
            }
            if replayable && entry.row.identity.kind != Kind::Video {
                complete.insert(entry.row.identity.item.as_str());
            }
            visit(entry, replayable);
        }
        (self.used, limit, free, complete.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_counts_reclaimable_allocations_and_reserves_floor() {
        assert_eq!(limit(40 * GIB, 0, 20, 0), 8 * GIB);
        assert_eq!(limit(34 * GIB, 6 * GIB, 20, 0), 8 * GIB);
        assert_eq!(limit(GIB / 2, 0, 20, 0), 0);
        assert_eq!(limit(2 * GIB, 0, 20, 5), GIB);
        assert_eq!(limit(40 * GIB, 0, 0, 0), 0);
    }

    #[test]
    fn export_preserves_cached_media_and_pending_write_space() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        seed_audio(&mut store, "cached");
        let block = store.block;
        let input = block;
        let needed = (input + (1 << 20)).div_ceil(block) * block;
        let used = store.used;
        let pending = store
            .start(
                &Identity {
                    key: "pending".into(),
                    item: "pending".into(),
                    track: serde_json::json!({"codec":"opus"}),
                    kind: Kind::Audio,
                },
                &Revision {
                    total: block,
                    validator: None,
                    mime: None,
                    expires: None,
                    must_revalidate: false,
                },
                store.epoch,
            )
            .unwrap();
        let output = pending.open().unwrap();
        let (_, reserved) = store.reserve(&pending, store.epoch, 0, block).unwrap();
        store.test_pool = Some(GIB + used + needed);
        let store = Mutex::new(store);

        // Room for the export alone cannot displace an admitted write.
        assert!(Store::export_file(&store, input).is_err());
        {
            let mut store = store.lock().unwrap();
            store.unreserve(&pending, &output, reserved);
            store.test_pool = Some(GIB + used + needed - block);
        }
        assert!(Store::export_file(&store, input).is_err());
        assert!(Store::export_file(&store, u64::MAX).is_err());

        {
            let mut store = store.lock().unwrap();
            assert!(
                store
                    .downloads(vec!["cached".into()], DownloadMode::Media)
                    .contains_key("cached")
            );
            assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
            store.test_pool = Some(GIB + used + needed);
        }
        assert!(Store::export_file(&store, input).is_ok());
    }

    #[test]
    fn concurrent_exports_reserve_distinct_anonymous_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        let input = store.block;
        let store = Mutex::new(store);
        let start = std::sync::Barrier::new(2);
        let export = || {
            start.wait();
            Store::export_file(&store, input).unwrap()
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(&export);
            let second = export();
            (first.join().unwrap(), second)
        });
        for (file, limit) in [&first, &second] {
            let metadata = file.metadata().unwrap();
            assert_eq!(metadata.len(), 0);
            assert_eq!(metadata.nlink(), 0);
            assert!(metadata.blocks() * 512 >= *limit);
        }
        first.0.write_all_at(b"A", 0).unwrap();
        second.0.write_all_at(b"B", 0).unwrap();
        let mut byte = [0];
        first.0.read_exact_at(&mut byte, 0).unwrap();
        assert_eq!(byte, *b"A");
        second.0.read_exact_at(&mut byte, 0).unwrap();
        assert_eq!(byte, *b"B");
        drop((first, second));
        assert_eq!(fs::read_dir(&store.lock().unwrap().dir).unwrap().count(), 0);
    }

    fn seed_audio(store: &mut Store, id: &str) {
        seed_track(store, id, Kind::Audio, "opus", true);
    }

    fn seed_track(store: &mut Store, id: &str, kind: Kind, codec: &str, complete: bool) {
        let block = store.block;
        let end = if complete { block } else { block / 2 };
        let identity = Identity {
            key: format!("{id}-{kind:?}-{codec}"),
            item: id.into(),
            track: serde_json::json!({"codec":codec}),
            kind,
        };
        let revision = Revision {
            total: block,
            validator: (!complete).then(|| "\"seed\"".into()),
            mime: None,
            expires: None,
            must_revalidate: false,
        };
        seed_entry(store, &identity, &revision, end, 1);
    }

    fn seed_entry(store: &mut Store, identity: &Identity, revision: &Revision, end: u64, byte: u8) {
        let epoch = store.epoch;
        let file = store.start(identity, revision, epoch).unwrap();
        let output = file.open().unwrap();
        let (_, reserved) = store.reserve(&file, epoch, 0, end).unwrap();
        output.write_all_at(&vec![byte; end as usize], 0).unwrap();
        output.sync_data().unwrap();
        store
            .commit(&file, &output, revision, Span { start: 0, end }, epoch)
            .unwrap();
        store.unreserve(&file, &output, reserved);
    }

    fn photo_fixture(root: &Path) -> Mutex<Store> {
        let mut store = Store::open(root.to_owned()).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        Mutex::new(store)
    }

    #[test]
    fn photos_share_track_admission_and_preserve_pins_at_the_free_floor() {
        let temp = tempfile::tempdir().unwrap();
        let store = photo_fixture(&temp.path().join("cache"));
        let pinned = "account:album:asset:revision:preview";
        let chunk = "account:album:movie:revision:video:1";
        let added = "account:album:movie:revision:video:2";
        Store::put_photo(&store, pinned.into(), b"offline", true).unwrap();
        Store::put_photo(&store, chunk.into(), b"video chunk", false).unwrap();
        {
            let mut state = store.lock().unwrap();
            seed_audio(&mut state, "playing");
            state.pin("playing");

            // A new track can reclaim the chunk, but not the explicitly pinned photo.
            state.test_pool = Some(GIB + state.metrics().0);
            seed_audio(&mut state, "newtrack");
            state.pin("newtrack");
            state.test_pool = Some(GIB + state.metrics().0);
        }
        assert!(Store::read_photo(&store, chunk).unwrap().is_none());
        assert_eq!(
            Store::read_photo(&store, pinned).unwrap().as_deref(),
            Some(b"offline".as_slice())
        );
        assert!(Store::put_photo(&store, added.into(), b"next chunk", true).is_err());
        {
            let mut state = store.lock().unwrap();
            assert!(
                state
                    .lookup("playing", Replay::Audio, |_, _| Some(0))
                    .is_some()
            );
            // With a reclaimable track, a chunk can in turn reclaim shared space.
            let new_track = state
                .entries
                .values()
                .find(|entry| entry.row.identity.item == "newtrack")
                .unwrap()
                .allocated;
            let chunk_size = state.photos[pinned].allocated;
            state.test_pool = Some(GIB + state.metrics().0 + chunk_size.saturating_sub(new_track));
            state.unpin("newtrack");
        }
        Store::put_photo(&store, added.into(), b"next chunk", true).unwrap();
        let state = store.lock().unwrap();
        assert!(
            state
                .lookup("newtrack", Replay::Audio, |_, _| Some(0))
                .is_none()
        );
        assert!(state.metrics().2 >= GIB);
    }

    #[test]
    fn photo_payloads_and_prefix_pins_survive_restart_and_clear_removes_them() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        let preview = "account:album:asset:revision:preview";
        let metadata = "account:album:metadata";
        let similar = "account:album-new:metadata";
        let other = "another:album:metadata";
        let store = photo_fixture(&root);
        Store::put_photo(&store, preview.into(), b"old preview", false).unwrap();
        Store::put_photo(&store, metadata.into(), b"album one", false).unwrap();
        Store::put_photo(&store, similar.into(), b"album two", false).unwrap();
        Store::put_photo(&store, other.into(), b"other account", true).unwrap();
        store
            .lock()
            .unwrap()
            .pin_photo_prefix("account:album:", true)
            .unwrap();
        // An opportunistic refresh does not drop an existing offline pin.
        Store::put_photo(&store, preview.into(), b"new preview", false).unwrap();
        drop(store);

        let store = photo_fixture(&root);
        {
            let mut state = store.lock().unwrap();
            state.configure(0, 0);
            assert_eq!(
                state.photo_keys(""),
                HashSet::from([preview.to_owned(), metadata.to_owned(), other.to_owned(),])
            );
            assert_eq!(
                state.photo_keys("account:album:"),
                HashSet::from([preview.to_owned(), metadata.to_owned(),])
            );
        }
        assert_eq!(
            Store::read_photo(&store, preview).unwrap().as_deref(),
            Some(b"new preview".as_slice())
        );
        {
            let mut state = store.lock().unwrap();
            state.pin_photo_prefix(metadata, false).unwrap();
            assert!(!state.contains_photo(metadata));
            state.remove_photo_prefix("account:").unwrap();
            assert_eq!(state.photo_keys(""), HashSet::from([other.to_owned()]));
            state.clear().unwrap();
            assert_eq!(state.metrics().0, 0);
            assert_eq!(fs::read_dir(&state.dir).unwrap().count(), 0);
        }
        drop(store);

        let store = photo_fixture(&root);
        assert!(store.lock().unwrap().photo_keys("").is_empty());
        assert!(Store::read_photo(&store, other).unwrap().is_none());
    }

    #[test]
    fn photo_recovery_discards_unpublished_and_truncated_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        let key = "scope:album:movie:revision:video:1";
        let store = photo_fixture(&root);
        Store::put_photo(&store, key.into(), b"chunk", true).unwrap();
        {
            let state = store.lock().unwrap();
            let path = state.dir.join(&state.photos[key].name);
            media_file(&path, false).unwrap().set_len(2).unwrap();
            let orphan = state.dir.join("00000000000000000000000000000000.photo");
            media_file(&orphan, true)
                .unwrap()
                .write_all(b"staged")
                .unwrap();
        }
        drop(store);

        let store = photo_fixture(&root);
        assert!(Store::read_photo(&store, key).unwrap().is_none());
        let state = store.lock().unwrap();
        assert_eq!(state.metrics().0, 0);
        assert_eq!(fs::read_dir(&state.dir).unwrap().count(), 0);
    }

    fn scene_fixture(rgb: [u8; 3]) -> Vec<u8> {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&rgb, 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        jpeg
    }

    #[test]
    fn scenes_reopen_in_time_order_without_media_coverage_and_clear_even_when_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let id = "abc_DEF-123";
        let jpeg = scene_fixture([20, 40, 60]);
        let mut store = Store::open(root.clone()).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        for ms in [u64::MAX, 10_000, 20, 180, 0] {
            store.save_scene(id, ms, &jpeg).unwrap();
        }
        store
            .save_scene(id, 20, &scene_fixture([40, 20, 80]))
            .unwrap();
        drop(store);

        let mut store = Store::open(root.clone()).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        assert_eq!(store.scene_times(id), [0, 20, 180, 10_000, u64::MAX]);
        for ms in store.scene_times(id) {
            assert_eq!(store.scene_jpeg(id, ms).as_deref(), Some(jpeg.as_slice()));
        }
        let ids = HashSet::from([id.to_owned()]);
        let (metrics, (coverage, downloads)) =
            store.metrics_and_coverage(&ids, Replay::AudioScenes, |_, _| Some(0));
        assert!(metrics.0 > 0);
        assert_eq!(metrics.3, 0);
        assert!(coverage.is_empty());
        assert!(downloads.is_empty());
        assert!(
            store
                .lookup(id, Replay::AudioScenes, |_, _| Some(0))
                .is_none()
        );

        store.pin(id);
        store.clear().unwrap();
        assert!(store.scene_times(id).is_empty());
        assert!(store.scene_jpeg(id, 20).is_none());
        assert_eq!(store.metrics().0, 0);
        drop(store);

        let mut store = Store::open(root).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        assert!(store.scene_times(id).is_empty());
    }

    #[test]
    fn scenes_share_the_media_budget_and_evict_in_play_rank_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        let media = "activevideo";
        let unpopular = "firstposter";
        let popular = "otherposter";
        let jpeg = scene_fixture([80, 20, 40]);
        seed_audio(&mut store, media);
        store.pin(media);
        store.played(popular).unwrap();
        store.save_scene(unpopular, 100, &jpeg).unwrap();
        store.save_scene(popular, 100, &jpeg).unwrap();

        // Leave exactly the bytes already in use, including the pinned media.
        let used = store.metrics().0;
        store.test_pool = Some(GIB + used);
        store.save_scene(popular, 200, &jpeg).unwrap();
        assert!(store.scene_times(unpopular).is_empty());
        assert_eq!(store.scene_times(popular), [100, 200]);
        assert_eq!(store.metrics().0, used);
        assert!(store.lookup(media, Replay::Audio, |_, _| Some(0)).is_some());
    }

    #[test]
    fn scenes_reject_bad_inputs_and_discard_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let id = "abcdefghijk";
        let jpeg = scene_fixture([80, 20, 40]);
        let mut store = Store::open(root.clone()).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        assert!(
            store
                .save_scene("https://example.test/secret", 0, &jpeg)
                .is_err()
        );
        assert!(store.save_scene(id, 0, b"not a JPEG").is_err());
        let mut oversized = vec![0; MAX_SCENE_BYTES + 1];
        oversized[..JPEG_START.len()].copy_from_slice(&JPEG_START);
        oversized[MAX_SCENE_BYTES + 1 - JPEG_END.len()..].copy_from_slice(&JPEG_END);
        assert!(store.save_scene(id, 0, &oversized).is_err());

        for ms in 1..=3 {
            store.save_scene(id, ms, &jpeg).unwrap();
        }
        let truncated = scene_path(&store.dir, id, 1);
        File::options()
            .write(true)
            .open(&truncated)
            .unwrap()
            .set_len((jpeg.len() + SCENE_DIGEST_BYTES - 1) as u64)
            .unwrap();
        let corrupt = scene_path(&store.dir, id, 3);
        media_file(&corrupt, false)
            .unwrap()
            .write_all_at(&[jpeg[3] ^ 1], 3)
            .unwrap();
        drop(store);

        let mut store = Store::open(root).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        assert!(store.scene_jpeg(id, 1).is_none());
        assert!(!truncated.exists());
        assert_eq!(store.scene_jpeg(id, 2).as_deref(), Some(jpeg.as_slice()));
        assert!(store.scene_jpeg(id, 3).is_none());
        assert!(!corrupt.exists());
        assert_eq!(store.scene_times(id), [2]);
    }

    #[test]
    fn replay_chooses_language_before_bitrate_or_muxed_video_quality() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        let block = store.block;
        let item = "multilingual";
        let audio = |id| serde_json::json!({"audio_identity":id});
        let video =
            |height, width| serde_json::json!({"codec":"avc1","height":height,"width":width});
        for (key, kind, size, track) in [
            (
                "english",
                Kind::Audio,
                3 * block,
                audio("audio_en_original"),
            ),
            ("spanish", Kind::Audio, 2 * block, audio("audio_es_dub")),
            ("french", Kind::Audio, block, audio("audio_fr_dub")),
            ("separate", Kind::Video, block, video(360, 640)),
            ("muxed", Kind::Combined, block, video(480, 854)),
        ] {
            let identity = Identity {
                key: key.into(),
                item: item.into(),
                track,
                kind,
            };
            let revision = Revision {
                total: size,
                validator: None,
                mime: None,
                expires: None,
                must_revalidate: false,
            };
            seed_entry(&mut store, &identity, &revision, size, 1);
        }
        let preferences = serde_json::json!(["audio_fr_dub", "audio_es_dub"]);
        let rank = |kind, track: &Value| {
            if kind == Kind::Audio {
                Some(
                    track["audio_identity"]
                        .as_str()
                        .and_then(|id| crate::source::audio_priority(&preferences, id))
                        .unwrap_or_default(),
                )
            } else {
                Some(0)
            }
        };

        for mode in [Replay::Audio, Replay::Video] {
            let (video, audio) = store.lookup(item, mode, rank).unwrap();
            assert_eq!(audio.unwrap().identity.key, "french");
            assert_eq!(
                video.as_ref().map(|stream| stream.identity.key.as_str()),
                (mode == Replay::Video).then_some("separate")
            );
        }
        // When audio preferences are absent, video quality again decides.
        let (video, audio) = store.lookup(item, Replay::Video, |_, _| Some(0)).unwrap();
        assert_eq!(video.unwrap().identity.key, "muxed");
        assert!(audio.is_none());
    }

    #[test]
    fn coverage_is_sparse_and_follows_replay_completeness() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        for id in [
            "audio",
            "pair",
            "rejected-video",
            "partial-video",
            "historical",
        ] {
            seed_audio(&mut store, id);
        }
        for (id, kind, codec, complete) in [
            ("pair", Kind::Video, "avc1", true),
            ("pair", Kind::Audio, "mp4a.40.2", false),
            ("combined", Kind::Combined, "avc1", true),
            ("video", Kind::Video, "avc1", true),
            ("partial-audio", Kind::Audio, "opus", false),
            ("partial-video", Kind::Video, "avc1", false),
            ("rejected-video", Kind::Video, "unsupported", true),
            ("rejected-audio", Kind::Audio, "unsupported", true),
        ] {
            seed_track(&mut store, id, kind, codec, complete);
        }

        let _pending = store
            .start(
                &Identity {
                    key: "staging".into(),
                    item: "staging".into(),
                    track: serde_json::json!({"codec":"opus"}),
                    kind: Kind::Audio,
                },
                &Revision {
                    total: store.block,
                    validator: None,
                    mime: None,
                    expires: None,
                    must_revalidate: false,
                },
                store.epoch,
            )
            .unwrap();

        let ids = HashSet::from(
            [
                "audio",
                "pair",
                "combined",
                "video",
                "partial-audio",
                "partial-video",
                "rejected-video",
                "rejected-audio",
                "missing",
                "staging",
            ]
            .map(str::to_owned),
        );
        let priority = |_: Kind, track: &Value| (track["codec"] != "unsupported").then_some(0);
        for (mode, expected) in [
            (
                Replay::Video,
                serde_json::json!({
                    "audio":"partial", "pair":"full", "combined":"full", "video":"partial",
                    "partial-audio":"partial", "partial-video":"partial", "rejected-video":"partial"
                }),
            ),
            (
                Replay::AudioScenes,
                serde_json::json!({
                    "audio":"full", "pair":"full", "combined":"full", "partial-audio":"partial",
                    "partial-video":"full", "rejected-video":"full"
                }),
            ),
        ] {
            let (_, (coverage, downloads)) = store.metrics_and_coverage(&ids, mode, priority);
            let mut download_ids = downloads.keys().map(String::as_str).collect::<Vec<_>>();
            download_ids.sort_unstable();
            assert_eq!(
                download_ids,
                [
                    "audio",
                    "combined",
                    "pair",
                    "partial-video",
                    "rejected-audio",
                    "rejected-video",
                ]
            );
            assert_eq!(
                serde_json::to_value(&downloads["partial-video"]).unwrap(),
                serde_json::json!({
                    "kind":"audio","height":0,"fps":0.0,"bytes":store.block,"codec":"opus"
                })
            );
            assert_eq!(serde_json::to_value(&coverage).unwrap(), expected);
            for id in &ids {
                assert_eq!(
                    coverage.get(id) == Some(&Coverage::Full),
                    store.lookup(id, mode, priority).is_some(),
                    "{id}"
                );
            }
        }
    }

    #[test]
    fn coverage_excludes_disabled_and_cleared_entries_even_while_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        seed_audio(&mut store, "pin");
        store.pin("pin");
        let ids = HashSet::from(["pin".to_owned()]);
        let status = |store: &Store| {
            let (_, status) = store.metrics_and_coverage(&ids, Replay::Audio, |_, _| Some(0));
            status
        };
        assert_eq!(status(&store).0.get("pin"), Some(&Coverage::Full));

        let assert_unavailable = |store: &Store| {
            let (coverage, downloads) = status(store);
            assert!(coverage.is_empty());
            assert!(downloads.is_empty());
            for mode in [DownloadMode::Media, DownloadMode::Audio] {
                assert!(store.downloads(vec!["pin".into()], mode).is_empty());
            }
        };
        store.configure(0, 0);
        // Existing bytes are still held by the pin but cannot be replayed.
        assert!(store.find("pin-Audio-opus").is_some());
        assert_eq!(store.metrics().3, 0);
        assert_unavailable(&store);

        store.configure(0, 1);
        assert_eq!(status(&store).0.get("pin"), Some(&Coverage::Full));
        store.clear().unwrap();
        assert_unavailable(&store);
    }

    #[test]
    fn download_quality_matches_selected_tracks_and_only_leases_those_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let mut store = Store::open(root.clone()).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        let block = store.block;
        let mut seed = |key: &str, kind, track, mime: &str, byte| {
            let identity = Identity {
                key: key.to_owned(),
                item: "clip".into(),
                track,
                kind,
            };
            let revision = Revision {
                total: block,
                validator: None,
                mime: Some(mime.to_owned()),
                expires: None,
                must_revalidate: false,
            };
            seed_entry(&mut store, &identity, &revision, block, byte);
        };
        seed(
            "combined",
            Kind::Combined,
            serde_json::json!({"codec":"avc1.42001e","height":720,"fps":30}),
            "video/mp4",
            1,
        );
        seed(
            "video",
            Kind::Video,
            serde_json::json!({"codec":"avc1.640028","height":1080,"fps":59.94}),
            "Video/MP4; codecs=\"avc1.640028\"",
            2,
        );
        seed(
            "audio",
            Kind::Audio,
            serde_json::json!({"codec":"mp4a.40.2"}),
            "audio/mp4",
            3,
        );
        seed_audio(&mut store, "other");
        drop(store);

        let mut store = Store::open(root).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        let (_, (coverage, quality)) =
            store.metrics_and_coverage(&HashSet::from(["clip".into()]), Replay::Audio, |_, _| None);
        assert!(coverage.is_empty());
        assert_eq!(
            serde_json::to_value(quality).unwrap(),
            serde_json::json!({
                "clip": {"kind":"video","height":1080,"fps":59.94,"bytes":block * 2,"codec":"avc1.640028"}
            })
        );
        let mut downloads = store.downloads(
            vec!["clip".into(), "clip".into(), "missing".into()],
            DownloadMode::Media,
        );
        let Download::Split { video, audio } = downloads.remove("clip").unwrap() else {
            panic!("Expected split download");
        };
        assert!(downloads.is_empty());
        assert_eq!(video.kind, Kind::Video);
        assert_eq!(audio.kind, Kind::Audio);
        assert_eq!(video.ext, "mp4");
        assert_eq!(audio.ext, "m4a");

        store.clear().unwrap();
        assert!(
            store
                .downloads(vec!["clip".into()], DownloadMode::Media)
                .is_empty()
        );
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 2);
        for (track, byte) in [(&video, 2), (&audio, 3)] {
            let mut first = [0];
            track.open().unwrap().read_exact_at(&mut first, 0).unwrap();
            assert_eq!(first, [byte]);
        }
        drop((video, audio));
        store.trim(0);
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 0);
    }

    #[test]
    fn audio_download_prefers_complete_separate_audio_even_when_normal_download_prefers_muxed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        for id in ["both", "partial"] {
            seed_track(&mut store, id, Kind::Combined, "avc1", true);
            seed_track(&mut store, id, Kind::Audio, "opus", id == "both");
        }
        seed_audio(&mut store, "audio");
        for id in ["split", "video"] {
            seed_track(&mut store, id, Kind::Video, "vp9", true);
        }
        seed_audio(&mut store, "split");
        let ids = ["both", "partial", "audio", "split", "video"]
            .map(str::to_owned)
            .to_vec();
        let normal = store.downloads(ids.clone(), DownloadMode::Media);
        assert!(matches!(&normal["both"], Download::Direct(track) if track.kind == Kind::Combined));
        assert!(matches!(&normal["split"], Download::Split { .. }));
        let audio = store.downloads(ids, DownloadMode::Audio);
        for id in ["both", "audio", "split"] {
            assert!(matches!(&audio[id], Download::Direct(track) if track.codec == "opus"));
        }
        assert!(
            matches!(&audio["partial"], Download::ExtractAudio { track, .. } if track.kind == Kind::Combined)
        );
        assert!(!audio.contains_key("video"));
    }

    #[test]
    fn download_requires_a_regular_unchanged_file_and_opens_it_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        seed_audio(&mut store, "clip");
        let Download::Direct(track) = store
            .downloads(vec!["clip".into()], DownloadMode::Media)
            .remove("clip")
            .unwrap()
        else {
            panic!("Expected direct audio download");
        };
        assert!(track.open().unwrap().write_at(&[0], 0).is_err());
        let path = &track.file.path;
        track.file.open().unwrap().set_len(0).unwrap();
        assert!(track.open().is_err());

        let outside = dir.path().join("outside");
        File::create(&outside)
            .unwrap()
            .set_len(track.bytes)
            .unwrap();
        fs::remove_file(path).unwrap();
        std::os::unix::fs::symlink(&outside, path).unwrap();
        assert!(track.open().is_err());
    }

    #[test]
    fn restart_preserves_entries_until_the_saved_quota_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let mut store = Store::open(root.clone()).unwrap();
        store.test_pool = Some(5 * GIB);
        store.configure(0, 3);
        for id in ["first", "second"] {
            seed_audio(&mut store, id);
        }
        drop(store);

        let mut store = Store::open(root).unwrap();
        // Emulate two 1 GiB allocations on a pool where the default cap would be 1 GiB.
        for entry in store.entries.values_mut() {
            entry.allocated = GIB;
        }
        store.used = store.entries.values().map(|entry| entry.allocated).sum();
        store.test_pool = Some(5 * GIB);
        store.trim(0);
        store.configure(0, 3);
        for id in ["first", "second"] {
            assert!(store.lookup(id, Replay::Audio, |_, _| Some(0)).is_some());
        }
        // A genuine quota reduction still evicts immediately, not at the next write.
        store.configure(0, 1);
        assert_eq!(store.metrics().0, GIB);
    }

    #[test]
    fn expired_complete_audio_without_a_validator_remains_playable_and_downloadable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let mut store = Store::open(root.clone()).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        seed_audio(&mut store, "expires");
        let (name, entry) = store.entries.iter_mut().next().unwrap();
        entry.row.revision.expires = Some(0);
        let name = name.clone();
        store.persist(&name, &store.entries[&name].row).unwrap();
        store.trim(0);
        assert!(store.has_replay("expires", Replay::Audio, |_, _| Some(0)));
        drop(store);

        let mut store = Store::open(root).unwrap();
        store.test_pool = Some(2 * GIB);
        store.configure(0, 1);
        let Some((None, Some(audio))) = store.lookup("expires", Replay::Audio, |_, _| Some(0))
        else {
            panic!("Expected complete offline audio");
        };
        assert_eq!(audio.revision.expires, Some(0));
        assert!(audio.revision.validator.is_none());
        let ids = HashSet::from(["expires".to_owned()]);
        let (metrics, (coverage, downloads)) =
            store.metrics_and_coverage(&ids, Replay::Audio, |_, _| Some(0));
        assert_eq!(metrics.3, 1);
        assert_eq!(coverage["expires"], Coverage::Full);
        assert_eq!(downloads["expires"].codec, "opus");
        for mode in [DownloadMode::Media, DownloadMode::Audio] {
            let leases = store.downloads(vec!["expires".to_owned()], mode);
            let Download::Direct(track) = &leases["expires"] else {
                panic!("Expected an offline audio file");
            };
            let mut bytes = Vec::new();
            track.open().unwrap().read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, vec![1; store.block as usize]);
        }
    }

    #[test]
    fn shrinking_budget_prefers_usage_then_recency_and_preserves_pins() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("cache")).unwrap();
        store.test_pool = Some(GIB * 2);
        store.configure(20, 1);
        for id in ["popular", "old-once", "new-once", "pinned"] {
            seed_audio(&mut store, id);
            store.played(id).unwrap();
        }
        store.played("popular").unwrap();
        store
            .entries
            .values_mut()
            .find(|e| e.row.identity.item == "popular")
            .unwrap()
            .row
            .revision
            .expires = Some(0);
        store
            .db
            .execute(
                "UPDATE plays SET last=1 WHERE item IN ('popular','old-once')",
                [],
            )
            .unwrap();
        store.pin("pinned");
        // Use the physical allocation observed on this filesystem, which may exceed f_frsize.
        let allocated = store.used / 4;
        store.test_pool = Some(GIB + allocated * 3);
        store.trim(0);
        assert!(
            store
                .lookup("old-once", Replay::Audio, |_, _| Some(0))
                .is_none()
        );
        for id in ["popular", "new-once", "pinned"] {
            assert!(store.lookup(id, Replay::Audio, |_, _| Some(0)).is_some());
        }
        let oversized = Identity {
            key: "oversized".into(),
            item: "oversized".into(),
            track: Value::Null,
            kind: Kind::Audio,
        };
        let revision = Revision {
            total: allocated * 4,
            validator: None,
            mime: None,
            expires: None,
            must_revalidate: false,
        };
        assert!(store.start(&oversized, &revision, 0).is_err());
        assert!(
            store
                .lookup("popular", Replay::Audio, |_, _| Some(0))
                .is_some()
        );
        store.test_pool = Some(GIB + allocated);
        store.trim(0);
        assert!(
            store
                .lookup("new-once", Replay::Audio, |_, _| Some(0))
                .is_none()
        );
        assert!(
            store
                .lookup("popular", Replay::Audio, |_, _| Some(0))
                .is_none()
        );
        assert!(
            store
                .lookup("pinned", Replay::Audio, |_, _| Some(0))
                .is_some()
        );
    }
}

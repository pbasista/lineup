use std::{
    collections::{BTreeMap, HashSet},
    ffi::CString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use tokio::sync::Mutex;

const MIB: u64 = 1024 * 1024;
const LIMIT: u64 = 384 * MIB;
const RESERVED: u64 = 32 * MIB;
const MAX_ENTRY: u64 = 24 * MIB;
const MAX_FILES: usize = 8192;

pub(super) fn private_dir(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir(), "Invalid photo cache directory");
    if metadata.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn valid(key: &str) -> bool {
    key.len() <= 240
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
}

struct Entry {
    bytes: u64,
    used: SystemTime,
    pinned: bool,
}

struct Disk {
    dir: PathBuf,
    stat_path: CString,
    files: BTreeMap<String, Entry>,
    bytes: u64,
    limit: u64,
}

impl Disk {
    fn open(dir: PathBuf) -> Result<Self> {
        private_dir(&dir)?;
        let stat_path = CString::new(dir.as_os_str().as_bytes())?;
        let mut disk = Self {
            dir,
            stat_path,
            files: BTreeMap::new(),
            bytes: 0,
            limit: LIMIT,
        };
        for item in fs::read_dir(&disk.dir)? {
            let item = item?;
            let name = item.file_name();
            let (prefix, key) = name
                .to_str()
                .and_then(|s| s.split_once('-'))
                .unwrap_or_default();
            let metadata = fs::symlink_metadata(item.path())?;
            if !matches!(prefix, "p" | "c")
                || key.is_empty()
                || !valid(key)
                || !metadata.is_file()
                || metadata.nlink() != 1
                || !(1..=MAX_ENTRY).contains(&metadata.len())
            {
                // Includes interrupted tempfile writes. Never follow links.
                if !metadata.is_dir() {
                    fs::remove_file(item.path())?;
                }
                continue;
            }
            let entry = Entry {
                bytes: metadata.len(),
                used: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                pinned: prefix == "p",
            };
            if let Some(old) = disk.files.get(key) {
                // A stale duplicate is never served; prefer the pinned copy.
                if old.pinned {
                    fs::remove_file(item.path())?;
                    continue;
                }
                disk.remove(key)?;
            }
            if metadata.permissions().mode() & 0o777 != 0o600 {
                fs::set_permissions(item.path(), fs::Permissions::from_mode(0o600))?;
            }
            disk.bytes += entry.bytes;
            disk.files.insert(key.to_owned(), entry);
        }
        disk.make_room(disk.limit, 0, 0, true)?;
        Ok(disk)
    }

    fn path(&self, key: &str, pinned: bool) -> PathBuf {
        let prefix = if pinned { 'p' } else { 'c' };
        self.dir.join(format!("{prefix}-{key}"))
    }

    fn remove(&mut self, key: &str) -> Result<()> {
        let Some(entry) = self.files.get(key) else {
            return Ok(());
        };
        match fs::remove_file(self.path(key, entry.pinned)) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        self.bytes -= entry.bytes;
        self.files.remove(key);
        Ok(())
    }

    fn prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a String> {
        self.files
            .range(prefix.to_owned()..)
            .map(|(key, _)| key)
            .take_while(move |key| key.starts_with(prefix))
    }

    fn filesystem(&self) -> Result<(u64, u64)> {
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // statvfs initializes the output on success.
        ensure!(
            unsafe { libc::statvfs(self.stat_path.as_ptr(), stats.as_mut_ptr()) } == 0,
            "Could not check free photo cache space"
        );
        let stats = unsafe { stats.assume_init() };
        let unit = if stats.f_frsize == 0 {
            stats.f_bsize
        } else {
            stats.f_frsize
        } as u64;
        Ok((
            (stats.f_blocks as u64).saturating_mul(unit),
            (stats.f_bavail as u64).saturating_mul(unit),
        ))
    }

    fn make_room(
        &mut self,
        limit: u64,
        bytes: u64,
        count: usize,
        allow_pinned: bool,
    ) -> Result<()> {
        let over = |disk: &Disk| disk.bytes + bytes > limit || disk.files.len() + count > MAX_FILES;
        if over(self) {
            let evictable = self
                .files
                .iter()
                .filter(|(_, file)| allow_pinned || !file.pinned);
            let mut bytes_freeable = 0;
            let mut count_freeable = 0;
            for (_, file) in evictable.clone() {
                bytes_freeable += file.bytes;
                count_freeable += 1;
            }
            ensure!(
                self.bytes + bytes <= limit + bytes_freeable
                    && self.files.len() + count <= MAX_FILES + count_freeable,
                "Photo cache is full"
            );
            let mut candidates = evictable
                .map(|(key, file)| (file.pinned, file.used, key, file.bytes))
                .collect::<Vec<_>>();
            candidates.sort_unstable();
            let mut bytes_remaining = (self.bytes + bytes).saturating_sub(limit);
            let mut count_remaining = (self.files.len() + count).saturating_sub(MAX_FILES);
            let victims = candidates
                .into_iter()
                .map_while(|(_, _, key, size)| {
                    if bytes_remaining == 0 && count_remaining == 0 {
                        return None;
                    }
                    bytes_remaining = bytes_remaining.saturating_sub(size);
                    count_remaining = count_remaining.saturating_sub(1);
                    Some(key.clone())
                })
                .collect::<Vec<_>>();
            for key in victims {
                self.remove(&key)?;
            }
        }
        ensure!(!over(self), "Photo cache is full");
        Ok(())
    }

    fn read(&mut self, key: &str) -> Result<Option<Bytes>> {
        let Some(entry) = self.files.get(key) else {
            return Ok(None);
        };
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.path(key, entry.pinned))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.remove(key)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() != entry.bytes {
            self.remove(key)?;
            return Ok(None);
        }
        let expected = entry.bytes as usize;
        let mut bytes = Vec::with_capacity(expected);
        file.take(entry.bytes).read_to_end(&mut bytes)?;
        if bytes.len() != expected {
            self.remove(key)?;
            return Ok(None);
        }
        self.files.get_mut(key).unwrap().used = SystemTime::now();
        Ok(Some(bytes.into()))
    }

    fn put(&mut self, key: String, data: Bytes, pinned: bool) -> Result<()> {
        let bytes = data.len() as u64;
        let (_, free) = self.filesystem()?;
        let limit = self.limit.min((self.bytes + free).saturating_sub(RESERVED));
        let old = self
            .files
            .get(&key)
            .filter(|entry| entry.pinned)
            .map_or(0, |entry| entry.bytes);
        let pinned = pinned || old != 0;
        // Never evict another album's offline copies to admit new media.
        ensure!(bytes <= limit, "Photo cache is full");
        if old == 0 {
            self.remove(&key)?;
            self.make_room(limit, bytes, 1, false)?;
        } else {
            // Preserve a previously pinned copy until its replacement is complete.
            ensure!(free >= bytes + RESERVED, "Photo cache is full");
            self.make_room(limit, bytes.saturating_sub(old), 0, false)?;
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(&data)?;
        if pinned {
            file.as_file().sync_data()?;
        }
        file.persist(self.path(&key, pinned))
            .map_err(|error| error.error)?;
        self.bytes = self.bytes - old + bytes;
        self.files.insert(
            key,
            Entry {
                bytes,
                used: SystemTime::now(),
                pinned,
            },
        );
        Ok(())
    }

    fn pin(&mut self, key: &str, pinned: bool) -> Result<()> {
        let old = self.files[key].pinned;
        if old != pinned {
            fs::rename(self.path(key, old), self.path(key, pinned))?;
            self.files.get_mut(key).unwrap().pinned = pinned;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Cache(Arc<Mutex<Disk>>);

impl Cache {
    pub(crate) async fn open(dir: PathBuf) -> Result<Self> {
        let disk = tokio::task::spawn_blocking(move || Disk::open(dir)).await??;
        Ok(Self(Arc::new(Mutex::new(disk))))
    }

    async fn call<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Disk) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // Acquire before scheduling disk work so callers cannot fill the blocking
        // pool with operations waiting on the same cache and revocations stay ordered.
        let mut disk = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || action(&mut disk))
            .await
            .context("Photo cache worker stopped")?
    }

    #[cfg(test)]
    pub(crate) async fn configure(&self, percent: u64, gib: u64) {
        self.call(move |disk| {
            let (total, _) = disk.filesystem()?;
            disk.limit = LIMIT.min((total / 100).saturating_mul(percent));
            if gib > 0 {
                disk.limit = disk.limit.min(gib.saturating_mul(1024 * MIB));
            }
            disk.make_room(disk.limit, 0, 0, true)
        })
        .await
        .unwrap();
    }

    pub(crate) async fn photo_get(&self, key: &str) -> Result<Option<Bytes>> {
        ensure!(!key.is_empty() && valid(key), "Invalid photo cache key");
        let key = key.to_owned();
        self.call(move |disk| disk.read(&key)).await
    }

    pub(crate) async fn photo_contains(&self, key: &str) -> Result<bool> {
        ensure!(!key.is_empty() && valid(key), "Invalid photo cache key");
        let key = key.to_owned();
        self.call(move |disk| Ok(disk.files.contains_key(&key)))
            .await
    }

    pub(crate) async fn photo_put(&self, key: &str, data: Bytes, pinned: bool) -> Result<()> {
        ensure!(!key.is_empty() && valid(key), "Invalid photo cache key");
        ensure!(
            (1..=MAX_ENTRY).contains(&(data.len() as u64)),
            "Invalid photo cache entry size"
        );
        let key = key.to_owned();
        self.call(move |disk| disk.put(key, data, pinned)).await
    }

    pub(crate) async fn photo_remove_prefix(&self, prefix: &str) -> Result<()> {
        ensure!(valid(prefix), "Invalid photo cache prefix");
        let prefix = prefix.to_owned();
        self.call(move |disk| {
            for key in disk.prefix(&prefix).cloned().collect::<Vec<_>>() {
                disk.remove(&key)?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn photo_pin_prefix(&self, prefix: &str, pinned: bool) -> Result<()> {
        ensure!(valid(prefix), "Invalid photo cache prefix");
        let prefix = prefix.to_owned();
        self.call(move |disk| {
            for key in disk.prefix(&prefix).cloned().collect::<Vec<_>>() {
                disk.pin(&key, pinned)?;
            }
            Ok(())
        })
        .await
    }

    pub(crate) async fn photo_keys(&self, prefix: &str) -> Result<HashSet<String>> {
        ensure!(valid(prefix), "Invalid photo cache prefix");
        let prefix = prefix.to_owned();
        self.call(move |disk| Ok(disk.prefix(&prefix).cloned().collect()))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revoked_album_copies_are_gone_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let data = Bytes::from_static(b"offline photo");
        let cache_dir = dir.path().join("cache");
        let cache = Cache::open(cache_dir.clone()).await.unwrap();
        cache
            .photo_put("scope:revoked:preview", data.clone(), true)
            .await
            .unwrap();
        cache
            .photo_put("scope:kept:preview", data.clone(), true)
            .await
            .unwrap();
        cache.photo_remove_prefix("scope:revoked:").await.unwrap();
        drop(cache);
        let cache = Cache::open(cache_dir).await.unwrap();
        assert_eq!(
            cache.photo_get("scope:revoked:preview").await.unwrap(),
            None
        );
        assert_eq!(
            cache.photo_get("scope:kept:preview").await.unwrap(),
            Some(data)
        );
    }
}

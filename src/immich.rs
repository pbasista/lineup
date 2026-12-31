#[path = "immich/api.rs"]
pub(crate) mod api;
#[path = "immich/store.rs"]
pub(crate) mod store;
#[path = "immich/video.rs"]
pub(crate) mod video;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::cache::Cache;
use api::{Client, valid_id};
use store::Store;
use video::Video;

const MEMBERSHIP_TTL: Duration = Duration::from_secs(15);
const RETRY_TTL: Duration = Duration::from_secs(5);
const SYNC_PERIOD: Duration = Duration::from_secs(300);
const MEMO_LIMIT: usize = 3;
const MAX_SHOWS: usize = 128;
const MAX_REFS: usize = 1000;
const MAX_SLIDES: usize = 20_000;
const RESUME_CHECKPOINT: Duration = Duration::from_secs(5);

type Observer = Arc<dyn Fn(bool, u64) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub(super) enum Error {
    Invalid(&'static str),
    Missing,
    Denied,
    Offline,
    Changed,
    Setup,
    Upstream,
    NotCacheable,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid(message) => message,
            Self::Missing => "The album or asset is not available in LineUp",
            Self::Denied => {
                "Immich denied access; check the connection and permissions in settings"
            }
            Self::Offline => "Immich is offline and the requested media is not cached",
            Self::Changed => "Immich settings changed; reload them and try again",
            Self::Setup => "Connect Immich in LineUp settings first",
            Self::Upstream => "Immich did not return the expected data",
            Self::NotCacheable => "Immich does not allow caching this media",
        })
    }
}

impl std::error::Error for Error {}

fn upstream(error: &anyhow::Error) -> Error {
    if api::offline(error) {
        Error::Offline
    } else {
        match api::status(error) {
            Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => Error::Denied,
            Some(StatusCode::NOT_FOUND) => Error::Missing,
            _ => Error::Upstream,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Connection {
    #[default]
    Unknown,
    Online,
    Offline,
    Denied,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Order {
    #[default]
    Oldest,
    Newest,
    Album,
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    url: String,
    key: String,
    scope: String,
    version: String,
    albums: Vec<Value>,
    allowed: BTreeSet<String>,
    offline: BTreeSet<String>,
    shows: Vec<Show>,
    #[serde(default)]
    denied: bool,
    #[serde(default)]
    default_order: Order,
    #[serde(default)]
    orders: BTreeMap<String, Order>,
}

impl Saved {
    fn order(&self, album: &str) -> Order {
        self.orders
            .get(album)
            .copied()
            .unwrap_or(self.default_order)
    }
}

#[derive(Serialize, Deserialize)]
struct Resume {
    scope: String,
    albums: BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    pub(super) album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
}

impl Reference {
    fn valid(&self) -> bool {
        valid_id(&self.album) && self.id.as_deref().is_none_or(valid_id)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Show {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    refs: Vec<Reference>,
    interval: u64,
    shuffle: bool,
    repeat: bool,
    layout: String,
    videos: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    music: Option<String>,
    transition: String,
}

impl Default for Show {
    fn default() -> Self {
        Self {
            id: None,
            name: "Presentation".into(),
            refs: Vec::new(),
            interval: 12,
            shuffle: false,
            repeat: true,
            layout: "pan".into(),
            videos: "skip".into(),
            music: None,
            transition: "cut".into(),
        }
    }
}

impl Show {
    fn validate(&mut self) -> Result<()> {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty()
            || self.name.chars().count() > 120
            || self.name.contains(char::is_control)
        {
            return Err(Error::Invalid("Enter a presentation name of 1–120 characters").into());
        }
        if self.refs.is_empty()
            || self.refs.len() > MAX_REFS
            || self.refs.iter().any(|reference| !reference.valid())
        {
            return Err(Error::Invalid("Select between 1 and 1000 valid photo references").into());
        }
        for reference in &mut self.refs {
            reference.album.make_ascii_lowercase();
            if let Some(id) = &mut reference.id {
                id.make_ascii_lowercase();
            }
        }
        if self.id.as_deref().is_some_and(|id| !valid_id(id)) {
            return Err(Error::Invalid("Invalid presentation ID").into());
        }
        if self.interval != 0 && !(3..=600).contains(&self.interval) {
            return Err(
                Error::Invalid("Use a slide interval of 0 (manual) or 3–600 seconds").into(),
            );
        }
        if !matches!(
            self.layout.as_str(),
            "pan" | "auto" | "fit" | "pair" | "mosaic" | "frame" | "ambient" | "memories" | "music"
        ) || !matches!(self.videos.as_str(), "skip" | "poster" | "play" | "silent")
            || !matches!(self.transition.as_str(), "cut" | "fade")
        {
            return Err(
                Error::Invalid("Invalid presentation layout, video mode, or transition").into(),
            );
        }
        if self.music.as_ref().is_some_and(|key| {
            key.len() > 64
                || key.is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
            return Err(Error::Invalid("Invalid music playlist").into());
        }
        Ok(())
    }
}

#[derive(Clone, Serialize)]
struct Progress {
    state: &'static str,
    done: usize,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum Resolve {
    Check,
    Play,
    Available,
}

struct Inventory {
    assets: Vec<Value>,
    by_id: HashMap<String, usize>,
    sorted: [OnceLock<Vec<usize>>; 2],
    // Metadata-only refreshes share a revocation generation with older readers.
    revoked: Arc<CancellationToken>,
}

pub(crate) struct AssetPermit {
    scope: CancellationToken,
    inventory: Arc<CancellationToken>,
}

impl AssetPermit {
    pub(crate) fn revoked(&self) -> bool {
        self.scope.is_cancelled() || self.inventory.is_cancelled()
    }
}

impl Inventory {
    fn new(assets: Vec<Value>) -> Self {
        let by_id = assets
            .iter()
            .enumerate()
            .filter_map(|(i, asset)| asset["id"].as_str().map(|id| (id.to_owned(), i)))
            .collect();
        Self {
            assets,
            by_id,
            sorted: Default::default(),
            revoked: Arc::default(),
        }
    }

    fn get(&self, id: &str) -> Option<&Value> {
        self.by_id.get(id).map(|&i| &self.assets[i])
    }

    fn ordered(&self, order: Order) -> impl Iterator<Item = &Value> {
        let indices = match order {
            Order::Album => None,
            Order::Oldest | Order::Newest => {
                let newest = order == Order::Newest;
                Some(self.sorted[usize::from(newest)].get_or_init(|| {
                    let dates: Vec<_> = self
                        .assets
                        .iter()
                        .map(|asset| asset["date"].as_str().and_then(api::capture_time))
                        .collect();
                    let id = |i: usize| self.assets[i]["id"].as_str().unwrap_or_default();
                    let mut indices: Vec<_> = (0..self.assets.len()).collect();
                    indices.sort_unstable_by(|&a, &b| {
                        match (dates[a], dates[b]) {
                            (Some(a), Some(b)) if newest => b.cmp(&a),
                            (Some(a), Some(b)) => a.cmp(&b),
                            (Some(_), None) => std::cmp::Ordering::Less,
                            (None, Some(_)) => std::cmp::Ordering::Greater,
                            (None, None) => std::cmp::Ordering::Equal,
                        }
                        .then_with(|| id(a).cmp(id(b)))
                    });
                    indices
                }))
            }
        };
        (0..self.assets.len()).map(move |i| &self.assets[indices.map_or(i, |indices| indices[i])])
    }

    fn check(&self) -> Result<()> {
        if self.revoked.is_cancelled() {
            Err(Error::Changed.into())
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct AlbumKeys {
    images: HashSet<String>,
    videos: HashMap<String, HashSet<String>>,
}

impl AlbumKeys {
    fn new(keys: HashSet<String>) -> Self {
        let mut album = Self::default();
        for key in keys {
            if let Some((prefix, _)) = key.split_once(":video:") {
                let base = &key[..prefix.len() + 1];
                if let Some(keys) = album.videos.get_mut(base) {
                    keys.insert(key);
                } else {
                    album.videos.insert(base.to_owned(), HashSet::from([key]));
                }
            } else {
                album.images.insert(key);
            }
        }
        album
    }

    fn status(&self, prefix: &str, video: bool) -> &'static str {
        if video {
            if let Some(keys) = self.videos.get(prefix) {
                let status = video::status(keys, prefix);
                if status != "none" {
                    return status;
                }
            }
        } else if self.images.contains(&format!("{prefix}preview")) {
            return "full";
        }
        if self.images.contains(&format!("{prefix}thumbnail")) {
            "partial"
        } else {
            "none"
        }
    }
}

struct Memo {
    until: Instant,
    inventory: Arc<Inventory>,
}

type AlbumMemo = Arc<AsyncMutex<Option<Memo>>>;

#[derive(Default)]
struct MemoList(VecDeque<(String, AlbumMemo)>);

impl MemoList {
    fn get(&mut self, album: &str) -> AlbumMemo {
        if let Some(i) = self.0.iter().position(|(id, _)| id == album) {
            let entry = self.0.remove(i).unwrap();
            let cell = entry.1.clone();
            self.0.push_back(entry);
            return cell;
        }
        while self.0.len() >= MEMO_LIMIT {
            let Some(i) = self.0.iter().position(|(_, cell)| {
                Arc::strong_count(cell) == 1
                    && cell.try_lock().is_ok_and(|memo| {
                        memo.as_ref().is_none_or(|memo| {
                            Arc::strong_count(&memo.inventory) == 1
                                && Arc::strong_count(&memo.inventory.revoked) == 1
                        })
                    })
            }) else {
                break;
            };
            self.0.remove(i);
        }
        let cell = AlbumMemo::default();
        self.0.push_back((album.to_owned(), cell.clone()));
        cell
    }
}

#[derive(Clone)]
struct Access {
    epoch: u64,
    scope: Arc<str>,
    revoked: CancellationToken,
    client: Client,
    store: Store,
}

impl Access {
    fn permit(&self, inventory: &Inventory) -> AssetPermit {
        AssetPermit {
            scope: self.revoked.clone(),
            inventory: inventory.revoked.clone(),
        }
    }
}

struct Worker {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    file: Option<PathBuf>,
    store: Option<Store>,
    access: Option<Access>,
    saved: Option<Saved>,
    epoch: u64,
    connection: Connection,
    catalog_checked: Option<Instant>,
    probe_scheduled: bool,
    progress: BTreeMap<String, Progress>,
    resume: BTreeMap<String, String>,
    resume_dirty: Option<Instant>,
    memo: MemoList,
    observer: Option<Observer>,
    worker: Option<Worker>,
}

#[derive(Clone)]
pub(crate) struct Photos {
    inner: Arc<Inner>,
    // Only callers own the lease. A background operation may hold `inner`
    // while awaiting I/O, but must not keep its own shutdown signal alive.
    _owner: Option<Arc<DropGuard>>,
}

struct Inner {
    shutdown: CancellationToken,
    state: Mutex<State>,
    change: AsyncMutex<()>,
    cache_gate: AsyncMutex<()>,
    catalog: AsyncMutex<()>,
    network: Semaphore,
    http: Semaphore,
    video: Video,
    updates: watch::Sender<()>,
}

impl Default for Photos {
    fn default() -> Self {
        Self::with_parallelism(6, 24)
    }
}

impl Photos {
    pub(crate) fn with_parallelism(network: usize, http: usize) -> Self {
        let shutdown = CancellationToken::new();
        Self {
            inner: Arc::new(Inner {
                shutdown: shutdown.clone(),
                state: Mutex::default(),
                change: AsyncMutex::default(),
                cache_gate: AsyncMutex::default(),
                catalog: AsyncMutex::default(),
                network: Semaphore::new(network),
                http: Semaphore::new(http),
                video: Video::default(),
                updates: watch::Sender::new(()),
            }),
            _owner: Some(Arc::new(shutdown.drop_guard())),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

fn new_id() -> String {
    let mut random = rand::random::<[u8; 16]>();
    random[6] = (random[6] & 15) | 64;
    random[8] = (random[8] & 63) | 128;
    let raw = hex(&random);
    format!(
        "{}-{}-{}-{}-{}",
        &raw[..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..]
    )
}

fn origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "/" | "/api" | "/api/")
    {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

fn album_prefix(scope: &str, album: &str) -> String {
    format!("{scope}:{album}:")
}

fn asset_prefix(album: &str, asset: &Value) -> String {
    let mut revision = Sha256::new();
    revision.update(asset["revision"].as_str().unwrap_or_default());
    revision.update([u8::from(asset["edited"].as_bool().unwrap_or(false))]);
    format!(
        "{album}{}:{}:",
        asset["id"].as_str().unwrap_or_default(),
        hex(&revision.finalize()[..16])
    )
}

fn read_saved(data: &Path) -> Result<(PathBuf, Option<Saved>)> {
    let dir = data.join("immich");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(&dir)?;
    ensure!(
        metadata.is_dir(),
        "Immich settings location is not a directory"
    );
    if metadata.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join("settings.json");
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((path, None)),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Immich settings are not a regular file");
    if metadata.permissions().mode() & 0o777 != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let saved: Option<Saved> = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|_| anyhow::anyhow!("Immich settings are invalid"))?;
    if let Some(saved) = &saved {
        ensure!(
            saved.scope.len() == 32
                && saved.scope.bytes().all(|b| b.is_ascii_hexdigit())
                && saved.allowed.iter().all(|id| valid_id(id))
                && saved.offline.is_subset(&saved.allowed),
            "Immich settings are invalid"
        );
    }
    Ok((path, saved))
}

fn read_resume(file: &Path, saved: Option<&Saved>) -> BTreeMap<String, String> {
    let Some(saved) = saved.filter(|saved| !saved.denied) else {
        return BTreeMap::new();
    };
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
        .ok()
        .filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()))
        .and_then(|file| serde_json::from_reader::<_, Resume>(std::io::BufReader::new(file)).ok())
        .filter(|resume| resume.scope == saved.scope)
        .map(|mut resume| {
            resume
                .albums
                .retain(|album, id| saved.allowed.contains(album) && valid_id(id));
            resume.albums
        })
        .unwrap_or_default()
}

async fn write_private<T: Serialize + Send + 'static>(
    file: PathBuf,
    saved: Option<T>,
) -> Result<Option<T>> {
    tokio::task::spawn_blocking(move || {
        let dir = file.parent().unwrap();
        if saved.is_none() {
            match fs::remove_file(&file) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        } else {
            let mut temp = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut temp, &saved)?;
            temp.as_file().sync_all()?;
            temp.persist(&file).map_err(|error| error.error)?;
        }
        File::open(dir)?.sync_all()?;
        Ok(saved)
    })
    .await?
}

fn run_owned<T: Send + 'static>(
    future: impl Future<Output = Result<T>> + Send + 'static,
) -> JoinHandle<Result<T>> {
    tokio::spawn(future)
}

impl Photos {
    fn background(weak: &std::sync::Weak<Inner>) -> Option<Self> {
        Some(Self {
            inner: weak.upgrade()?,
            _owner: None,
        })
    }

    pub(crate) async fn open(&self, data: &Path, cache: Cache) -> Result<()> {
        let _change = self.inner.change.lock().await;
        let data = data.to_owned();
        let (file, saved, resume) = tokio::task::spawn_blocking(move || {
            let (file, saved) = read_saved(&data)?;
            let resume = read_resume(&file.with_file_name("resume.json"), saved.as_ref());
            Ok::<_, anyhow::Error>((file, saved, resume))
        })
        .await??;
        let store = Store::new(cache);
        let access = saved
            .as_ref()
            .map(|saved| -> Result<_> {
                Ok(Access {
                    epoch: 1,
                    scope: saved.scope.as_str().into(),
                    revoked: self.inner.shutdown.child_token(),
                    client: Client::connect(&saved.url, &saved.key)?,
                    store: store.clone(),
                })
            })
            .transpose()
            .context("Could not load the saved Immich connection")?;
        self.reconcile_cache(&store, saved.as_ref()).await?;
        {
            let mut state = self.inner.state.lock().unwrap();
            state.file = Some(file);
            state.store = Some(store);
            state.epoch = u64::from(access.is_some());
            if saved.as_ref().is_some_and(|saved| saved.denied) {
                state.connection = Connection::Denied;
            }
            state.access = access;
            state.saved = saved;
            state.resume = resume;
            state.resume_dirty = None;
        }
        self.start_worker();
        Ok(())
    }

    pub(super) fn bind<T: From<Value> + Send + 'static>(
        &self,
        commands: mpsc::Sender<(T, oneshot::Sender<Result<Value>>)>,
    ) {
        let commands = commands.downgrade();
        let observer = move |changed, epoch| {
            let Some(commands) = commands.upgrade() else {
                return;
            };
            let (respond, _) = oneshot::channel();
            let op = if changed {
                "photos_changed"
            } else {
                "photos_status"
            };
            let command = (json!({"op":op, "epoch":epoch}).into(), respond);
            if let Err(mpsc::error::TrySendError::Full(command)) = commands.try_send(command)
                && changed
            {
                tokio::spawn(async move {
                    let _ = commands.send(command).await;
                });
            }
        };
        self.inner.state.lock().unwrap().observer = Some(Arc::new(observer));
    }

    pub(crate) fn updates(&self) -> watch::Receiver<()> {
        self.inner.updates.subscribe()
    }

    pub(super) fn request(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.inner.http.try_acquire().ok()
    }

    fn notify(&self, changed: bool) {
        self.inner.updates.send_replace(());
        let (observer, epoch) = {
            let state = self.inner.state.lock().unwrap();
            (state.observer.clone(), state.epoch)
        };
        if let Some(observer) = observer {
            observer(changed, epoch);
        }
    }

    pub(crate) fn status(&self) -> Value {
        let state = self.inner.state.lock().unwrap();
        let empty = BTreeSet::new();
        let offline = state
            .saved
            .as_ref()
            .filter(|saved| !saved.denied)
            .map_or(&empty, |saved| &saved.offline);
        let saved = state.saved.as_ref().filter(|saved| !saved.denied);
        json!({"configured":state.saved.is_some(), "epoch":state.epoch,
            "scope":state.saved.as_ref().map(|saved| saved.scope.as_str()).unwrap_or_default(),
            "connection":state.connection, "progress":state.progress, "offline":offline,
            "default_order":state.saved.as_ref().map(|saved| saved.default_order).unwrap_or_default(),
            "orders":saved.map(|saved| &saved.orders).unwrap_or(&BTreeMap::new())})
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.inner.state.lock().unwrap().epoch
    }

    pub(crate) fn scope(&self) -> String {
        self.inner
            .state
            .lock()
            .unwrap()
            .access
            .as_ref()
            .map_or_else(String::new, |access| access.scope.to_string())
    }

    pub(crate) fn permits(&self, scope: &str, album: &str) -> bool {
        self.inner
            .state
            .lock()
            .unwrap()
            .saved
            .as_ref()
            .is_some_and(|saved| {
                saved.scope == scope && !saved.denied && saved.allowed.contains(album)
            })
    }

    fn access(&self) -> Result<Access> {
        let state = self.inner.state.lock().unwrap();
        if state.saved.as_ref().is_some_and(|saved| saved.denied) {
            return Err(Error::Denied.into());
        }
        state.access.clone().ok_or_else(|| Error::Setup.into())
    }

    fn pinned(&self, access: &Access, album: &str) -> Result<bool> {
        let state = self.inner.state.lock().unwrap();
        Self::pinned_in(&state, access, album)
    }

    fn pinned_in(state: &State, access: &Access, album: &str) -> Result<bool> {
        if state.epoch != access.epoch {
            return Err(Error::Changed.into());
        }
        let saved = state.saved.as_ref().ok_or(Error::Setup)?;
        if saved.denied {
            return Err(Error::Denied.into());
        }
        if !valid_id(album) || !saved.allowed.contains(album) {
            return Err(Error::Missing.into());
        }
        Ok(saved.offline.contains(album))
    }

    fn set_connection(&self, access: &Access, connection: Connection) {
        let changed = {
            let mut state = self.inner.state.lock().unwrap();
            if state.epoch != access.epoch {
                return;
            }
            let changed = state.connection != connection;
            state.connection = connection;
            changed
        };
        if changed {
            self.notify(false);
        }
        if connection == Connection::Offline {
            self.schedule_probe();
        }
    }

    fn is_offline(&self, access: &Access) -> bool {
        let state = self.inner.state.lock().unwrap();
        state.epoch == access.epoch && state.connection == Connection::Offline
    }

    // Once transport has failed, local readers need not wait for another full
    // connect timeout. Probe the authenticated album list separately so cached
    // presentation frames still start promptly and access is rechecked on return.
    fn schedule_probe(&self) {
        let mut state = self.inner.state.lock().unwrap();
        if state.probe_scheduled || state.connection != Connection::Offline {
            return;
        }
        state.probe_scheduled = true;
        drop(state);
        let weak = Arc::downgrade(&self.inner);
        let stop = self.inner.shutdown.clone();
        tokio::spawn(async move {
            let probe = async {
                tokio::time::sleep(RETRY_TTL).await;
                let Some(photos) = Self::background(&weak) else {
                    return;
                };
                let offline = {
                    let mut state = photos.inner.state.lock().unwrap();
                    state.probe_scheduled = false;
                    state.connection == Connection::Offline
                };
                if offline {
                    let _ = photos.refresh_catalog().await;
                }
            };
            tokio::select! {
                biased;
                _ = stop.cancelled() => (),
                _ = probe => (),
            }
        });
    }

    fn config_value(&self) -> Value {
        let state = self.inner.state.lock().unwrap();
        match &state.saved {
            Some(saved) => {
                json!({"configured":true,"url":saved.url,"version":saved.version,"albums":saved.albums,
                "allowed":saved.allowed,"scope":saved.scope,"offline":saved.offline,
                "connection":state.connection,"progress":state.progress,"default_order":saved.default_order,
                "orders":if saved.denied { None } else { Some(&saved.orders) }.unwrap_or(&BTreeMap::new())})
            }
            None => {
                json!({"configured":false,"url":"","version":"","albums":[],"allowed":[],"scope":"","offline":[],
                "connection":Connection::Unknown,"progress":{},"default_order":Order::default(),"orders":{}})
            }
        }
    }

    pub(super) async fn config(&self) -> Result<Value> {
        self.browse_catalog().await?;
        Ok(self.config_value())
    }

    pub(super) async fn set_order(&self, album: Option<String>, order: &str) -> Result<Value> {
        let order = match order {
            "oldest" => Some(Order::Oldest),
            "newest" => Some(Order::Newest),
            "album" => Some(Order::Album),
            "default" if album.is_some() => None,
            _ => return Err(Error::Invalid("Invalid photo album order").into()),
        };
        let access = self.access()?;
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            let mut saved = photos.current_saved(&access)?;
            let changed = if let Some(mut album) = album {
                album.make_ascii_lowercase();
                photos.pinned(&access, &album)?;
                match order {
                    Some(order) => saved.orders.insert(album, order) != Some(order),
                    None => saved.orders.remove(&album).is_some(),
                }
            } else {
                let order = order.expect("the default order was validated");
                std::mem::replace(&mut saved.default_order, order) != order
            };
            if changed {
                let saved = photos.persist(saved).await?;
                photos.inner.state.lock().unwrap().saved = Some(saved);
                photos.notify(false);
            }
            Ok(photos.config_value())
        })
        .await?
    }

    fn order(&self, access: &Access, album: &str) -> Result<Order> {
        let state = self.inner.state.lock().unwrap();
        Self::pinned_in(&state, access, album)?;
        Ok(state.saved.as_ref().unwrap().order(album))
    }

    pub(crate) fn resume_id(&self, epoch: u64, album: &str) -> Option<String> {
        let state = self.inner.state.lock().unwrap();
        if state.epoch != epoch {
            return None;
        }
        let saved = state.saved.as_ref()?;
        if saved.denied || !saved.allowed.contains(album) {
            return None;
        }
        state.resume.get(album).cloned()
    }

    pub(crate) fn record_displayed(&self, epoch: u64, asset: &Value) {
        let (Some(album), Some(id)) = (asset["album"].as_str(), asset["id"].as_str()) else {
            return;
        };
        let mut state = self.inner.state.lock().unwrap();
        if state.epoch != epoch
            || !state
                .saved
                .as_ref()
                .is_some_and(|saved| !saved.denied && saved.allowed.contains(album))
        {
            return;
        }
        match state.resume.get_mut(album) {
            Some(last) if last.as_str() == id => return,
            Some(last) => {
                last.clear();
                last.push_str(id);
            }
            None => {
                state.resume.insert(album.to_owned(), id.to_owned());
            }
        }
        state.resume_dirty.get_or_insert_with(Instant::now);
    }

    pub(crate) async fn checkpoint_resume(&self) -> Result<()> {
        if self
            .inner
            .state
            .lock()
            .unwrap()
            .resume_dirty
            .is_some_and(|since| since.elapsed() >= RESUME_CHECKPOINT)
        {
            self.flush_resume().await?;
        }
        Ok(())
    }

    pub(crate) async fn flush_resume(&self) -> Result<()> {
        if self.inner.state.lock().unwrap().resume_dirty.is_none() {
            return Ok(());
        }
        let _change = self.inner.change.lock().await;
        self.persist_resume().await
    }

    // The change lock orders writes with a connection switch or album revocation.
    async fn persist_resume(&self) -> Result<()> {
        let (file, resume) = {
            let mut state = self.inner.state.lock().unwrap();
            if state.resume_dirty.take().is_none() {
                return Ok(());
            }
            let file = state
                .file
                .as_ref()
                .ok_or(Error::Setup)?
                .with_file_name("resume.json");
            let resume = state.saved.as_ref().and_then(|saved| {
                (!state.resume.is_empty()).then(|| Resume {
                    scope: saved.scope.clone(),
                    albums: state.resume.clone(),
                })
            });
            (file, resume)
        };
        if let Err(error) = write_private(file, resume).await {
            self.inner
                .state
                .lock()
                .unwrap()
                .resume_dirty
                .get_or_insert_with(Instant::now);
            return Err(error.context("Could not save photo presentation positions"));
        }
        Ok(())
    }

    async fn browse_catalog(&self) -> Result<()> {
        if self.inner.state.lock().unwrap().connection == Connection::Offline {
            self.schedule_probe();
            Ok(())
        } else {
            self.refresh_catalog().await
        }
    }

    pub(super) async fn configure(
        &self,
        action: &str,
        url: String,
        key: String,
        allowed: BTreeSet<String>,
    ) -> Result<Value> {
        if action == "disconnect" {
            let photos = self.clone();
            return run_owned(async move {
                let _change = photos.inner.change.lock().await;
                if photos.inner.state.lock().unwrap().saved.is_some() {
                    photos.publish(None, None, Connection::Unknown).await?;
                }
                Ok(photos.config_value())
            })
            .await?;
        }
        if !matches!(action, "test" | "save") || allowed.iter().any(|album| !valid_id(album)) {
            return Err(Error::Invalid("Invalid Immich settings").into());
        }
        let url = url.trim();
        let base = origin(url).ok_or(Error::Invalid("Enter the root URL of your Immich server"))?;
        let (epoch, key) = {
            let state = self.inner.state.lock().unwrap();
            let key = if key.trim().is_empty() {
                state
                    .saved
                    .as_ref()
                    .filter(|saved| saved.url == base)
                    .map(|saved| saved.key.clone())
                    .ok_or(Error::Invalid("Enter an API key for this Immich server"))?
            } else {
                key.trim().to_owned()
            };
            (state.epoch, key)
        };
        let client = Client::connect(url, &key)
            .map_err(|_| Error::Invalid("Use a supported Immich URL and API key"))?;
        let (version, albums) = {
            let _slot = self.inner.network.acquire().await?;
            tokio::try_join!(client.version(), client.albums()).map_err(|error| upstream(&error))?
        };
        if action == "test" {
            let state = self.inner.state.lock().unwrap();
            if state.epoch != epoch {
                return Err(Error::Changed.into());
            }
            let same = state
                .saved
                .as_ref()
                .filter(|saved| saved.url == base && saved.key == key);
            return Ok(
                json!({"configured":same.is_some(),"url":base,"albums":albums,"version":version,
                "allowed":same.map(|saved| &saved.allowed).unwrap_or(&allowed),"scope":same.map(|saved| saved.scope.as_str()).unwrap_or_default(),
                "offline":same.map(|saved| &saved.offline).cloned().unwrap_or_default(),"connection":Connection::Online,"progress":{},
                "default_order":same.map(|saved| saved.default_order).unwrap_or_default(),
                "orders":same.filter(|saved| !saved.denied).map(|saved| &saved.orders).unwrap_or(&BTreeMap::new())}),
            );
        }
        let available: HashSet<_> = albums
            .iter()
            .filter_map(|album| album["id"].as_str())
            .collect();
        if !allowed.iter().all(|id| available.contains(id.as_str())) {
            return Err(
                Error::Invalid("Select only albums available on this Immich server").into(),
            );
        }
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            let same = {
                let state = photos.inner.state.lock().unwrap();
                if state.epoch != epoch {
                    return Err(Error::Changed.into());
                }
                state
                    .saved
                    .as_ref()
                    .filter(|saved| saved.url == base && saved.key == key)
                    .cloned()
            };
            let unchanged = same
                .as_ref()
                .is_some_and(|saved| saved.allowed == allowed && !saved.denied);
            let saved = match same {
                Some(mut saved) => {
                    saved.allowed = allowed;
                    Self::prune(&mut saved);
                    saved.denied = false;
                    saved.version = version;
                    saved.albums = albums;
                    saved
                }
                None => Saved {
                    url: base,
                    key,
                    scope: hex(&rand::random::<[u8; 16]>()),
                    version,
                    albums,
                    allowed,
                    offline: BTreeSet::new(),
                    shows: Vec::new(),
                    denied: false,
                    default_order: Order::default(),
                    orders: BTreeMap::new(),
                },
            };
            if unchanged {
                let saved = photos.persist(saved).await?;
                let mut state = photos.inner.state.lock().unwrap();
                state.saved = Some(saved);
                state.catalog_checked = Some(Instant::now());
                state.connection = Connection::Online;
                drop(state);
                photos.notify(false);
            } else {
                photos
                    .publish(Some(saved), Some(client), Connection::Online)
                    .await?;
            }
            Ok(photos.config_value())
        })
        .await?
    }

    async fn persist(&self, saved: Saved) -> Result<Saved> {
        let file = self
            .inner
            .state
            .lock()
            .unwrap()
            .file
            .clone()
            .ok_or(Error::Setup)?;
        Ok(write_private(file, Some(saved)).await?.unwrap())
    }

    // Called with `change` held. Commit settings first, then fence and invalidate
    // old work before acknowledging the change. On startup, reconcile the disk
    // again in case the process stopped between the commit and cache cleanup.
    async fn publish(
        &self,
        saved: Option<Saved>,
        client: Option<Client>,
        connection: Connection,
    ) -> Result<()> {
        let (file, store, old_scope, old_allowed, old_client) = {
            let state = self.inner.state.lock().unwrap();
            let old = state.saved.as_ref();
            (
                state.file.clone().ok_or(Error::Setup)?,
                state.store.clone().ok_or(Error::Setup)?,
                old.map(|saved| saved.scope.clone()),
                old.map(|saved| saved.allowed.clone()).unwrap_or_default(),
                state.access.as_ref().map(|access| access.client.clone()),
            )
        };
        let (saved, persistence_error) = if saved.as_ref().is_some_and(|saved| saved.denied)
            || connection == Connection::Denied
        {
            // An observed denial must take effect even if the settings volume is read-only.
            match write_private(file, saved.clone()).await {
                Ok(saved) => (saved, None),
                Err(error) => (saved, Some(error)),
            }
        } else {
            (write_private(file, saved).await?, None)
        };
        self.stop_worker().await;
        let gate = self.inner.cache_gate.lock().await;
        let (new_scope, new_allowed, denied) = {
            let mut state = self.inner.state.lock().unwrap();
            state.epoch += 1;
            if let Some(access) = &state.access {
                access.revoked.cancel();
            }
            state.access = saved.as_ref().map(|saved| Access {
                epoch: state.epoch,
                scope: saved.scope.as_str().into(),
                revoked: self.inner.shutdown.child_token(),
                client: client
                    .or(old_client)
                    .expect("saved Immich settings have a client"),
                store: store.clone(),
            });
            let new_scope = saved.as_ref().map(|saved| saved.scope.clone());
            let new_allowed = saved
                .as_ref()
                .map(|saved| saved.allowed.clone())
                .unwrap_or_default();
            let denied = saved.as_ref().is_some_and(|saved| saved.denied);
            let count = state.resume.len();
            if denied || new_scope != old_scope {
                state.resume.clear();
            } else {
                state.resume.retain(|album, _| new_allowed.contains(album));
            }
            if state.resume.len() != count {
                state.resume_dirty.get_or_insert_with(Instant::now);
            }
            state.saved = saved;
            state.memo = MemoList::default();
            state.progress.clear();
            state.connection = connection;
            state.catalog_checked = Some(Instant::now());
            (new_scope, new_allowed, denied)
        };
        // Consumers of leased renditions must stop immediately, not after
        // outstanding range writes and obsolete disk entries are drained.
        self.inner.updates.send_replace(());
        self.inner.video.clear().await;
        let cleanup = async {
            if let Some(scope) = &old_scope {
                if denied || new_scope != old_scope {
                    store.remove_prefix(&format!("{scope}:")).await?;
                } else {
                    for album in old_allowed.difference(&new_allowed) {
                        store.remove_prefix(&album_prefix(scope, album)).await?;
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        drop(gate);
        self.start_worker();
        self.notify(true);
        let resume = self.persist_resume().await;
        cleanup?;
        resume?;
        if let Some(error) = persistence_error {
            return Err(error);
        }
        Ok(())
    }

    async fn reconcile_cache(&self, store: &Store, saved: Option<&Saved>) -> Result<()> {
        let Some(saved) = saved.filter(|saved| !saved.denied) else {
            return store.remove_prefix("").await;
        };
        let mut retired = HashSet::new();
        let mut unpin = HashSet::new();
        for key in store.keys("").await? {
            let mut parts = key.split(':');
            let scope = parts.next().unwrap();
            let album = parts.next().unwrap_or_default();
            if scope != saved.scope {
                retired.insert(format!("{scope}:"));
            } else if !saved.allowed.contains(album) {
                retired.insert(album_prefix(scope, album));
            } else if !saved.offline.contains(album) {
                unpin.insert(album_prefix(scope, album));
            }
        }
        for prefix in retired {
            store.remove_prefix(&prefix).await?;
        }
        for prefix in unpin {
            store.pin_prefix(&prefix, false).await?;
        }
        Ok(())
    }

    async fn refresh_catalog(&self) -> Result<()> {
        let _refresh = self.inner.catalog.lock().await;
        let access = {
            let state = self.inner.state.lock().unwrap();
            let ttl = if state.connection == Connection::Online {
                MEMBERSHIP_TTL
            } else {
                RETRY_TTL
            };
            if state
                .catalog_checked
                .is_some_and(|checked| checked.elapsed() < ttl)
            {
                return Ok(());
            }
            let Some(access) = state.access.clone() else {
                return Ok(());
            };
            access
        };
        let result = {
            let _slot = self.inner.network.acquire().await?;
            access.client.albums().await
        };
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            {
                let mut state = photos.inner.state.lock().unwrap();
                if state.epoch != access.epoch {
                    return Ok(());
                }
                state.catalog_checked = Some(Instant::now());
            }
            match result {
                Ok(albums) => {
                    let available: HashSet<_> = albums
                        .iter()
                        .filter_map(|album| album["id"].as_str())
                        .collect();
                    let replacement = {
                        let mut state = photos.inner.state.lock().unwrap();
                        let saved = state.saved.as_mut().ok_or(Error::Setup)?;
                        if saved.denied
                            || saved
                                .allowed
                                .iter()
                                .any(|id| !available.contains(id.as_str()))
                        {
                            let mut replacement = saved.clone();
                            replacement
                                .allowed
                                .retain(|id| available.contains(id.as_str()));
                            replacement.denied = false;
                            replacement.albums = albums;
                            Self::prune(&mut replacement);
                            Some(replacement)
                        } else {
                            saved.albums = albums;
                            None
                        }
                    };
                    if let Some(saved) = replacement {
                        photos
                            .publish(Some(saved), None, Connection::Online)
                            .await?;
                    } else {
                        photos.set_connection(&access, Connection::Online);
                    }
                }
                Err(error) if api::offline(&error) => {
                    photos.set_connection(&access, Connection::Offline)
                }
                Err(error) => {
                    if matches!(
                        api::status(&error),
                        Some(
                            StatusCode::UNAUTHORIZED
                                | StatusCode::FORBIDDEN
                                | StatusCode::BAD_REQUEST
                        )
                    ) {
                        let replacement = photos
                            .inner
                            .state
                            .lock()
                            .unwrap()
                            .saved
                            .as_ref()
                            .filter(|saved| !saved.denied)
                            .cloned();
                        if let Some(mut saved) = replacement {
                            saved.denied = true;
                            saved.albums.clear();
                            photos
                                .publish(Some(saved), None, Connection::Denied)
                                .await?;
                        }
                    } else {
                        photos.inner.state.lock().unwrap().catalog_checked = None;
                        photos.set_connection(&access, Connection::Unknown);
                        return Err(upstream(&error).into());
                    }
                }
            }
            Ok(())
        })
        .await?
    }

    fn prune(saved: &mut Saved) {
        saved.offline.retain(|album| saved.allowed.contains(album));
        saved
            .orders
            .retain(|album, _| saved.allowed.contains(album));
        saved.shows.retain_mut(|show| {
            show.refs
                .retain(|reference| saved.allowed.contains(&reference.album));
            !show.refs.is_empty()
        });
    }

    // A non-offline refusal cannot be masked by a previously cached success.
    async fn revoke(&self, access: &Access, album: Option<&str>) -> Result<()> {
        let photos = self.clone();
        let epoch = access.epoch;
        let album = album.map(str::to_owned);
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            let mut saved = {
                let state = photos.inner.state.lock().unwrap();
                if state.epoch != epoch {
                    return Ok(());
                }
                state.saved.clone().ok_or(Error::Setup)?
            };
            if let Some(album) = album {
                if !saved.allowed.remove(&album) {
                    return Ok(());
                }
                Self::prune(&mut saved);
            } else {
                if saved.denied {
                    return Ok(());
                }
                saved.denied = true;
                saved.albums.clear();
            }
            photos.publish(Some(saved), None, Connection::Denied).await
        })
        .await?
    }

    pub(super) async fn albums(&self) -> Result<Vec<Value>> {
        self.browse_catalog().await?;
        let state = self.inner.state.lock().unwrap();
        Ok(state
            .saved
            .as_ref()
            .filter(|saved| !saved.denied)
            .map(|saved| {
                saved
                    .albums
                    .iter()
                    .filter(|album| {
                        album["id"]
                            .as_str()
                            .is_some_and(|id| saved.allowed.contains(id))
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn inventory(&self, access: &Access, album: &str) -> Result<Arc<Inventory>> {
        let cell = {
            let mut state = self.inner.state.lock().unwrap();
            Self::pinned_in(&state, access, album)?;
            state.memo.get(album)
        };
        let mut memo = cell.lock().await;
        self.pinned(access, album)?;
        if let Some(memo) = memo
            .as_ref()
            .filter(|memo| memo.until > Instant::now() && !memo.inventory.revoked.is_cancelled())
        {
            return Ok(memo.inventory.clone());
        }
        let prefix = album_prefix(&access.scope, album);
        let key = format!("{prefix}inventory");
        if self.is_offline(access) {
            let cached = match memo.as_ref() {
                Some(memo) if !memo.inventory.revoked.is_cancelled() => {
                    Some(memo.inventory.clone())
                }
                _ => Self::cached_inventory(&access.store, &key)
                    .await?
                    .map(Arc::new),
            };
            if let Some(inventory) = cached {
                self.pinned(access, album)?;
                *memo = Some(Memo {
                    until: Instant::now() + RETRY_TTL,
                    inventory: inventory.clone(),
                });
                self.schedule_probe();
                return Ok(inventory);
            }
            self.schedule_probe();
            return Err(Error::Offline.into());
        }
        let result = {
            let _slot = self.inner.network.acquire().await?;
            access.client.assets(album).await
        };
        let (inventory, ttl) = match result {
            Ok(assets) => {
                let inventory = self
                    .remember_inventory(access, album, &prefix, &key, memo.as_ref(), assets)
                    .await?;
                self.set_connection(access, Connection::Online);
                (inventory, MEMBERSHIP_TTL)
            }
            Err(error) if api::offline(&error) => {
                self.set_connection(access, Connection::Offline);
                let inventory = match memo.as_ref() {
                    Some(memo) if !memo.inventory.revoked.is_cancelled() => memo.inventory.clone(),
                    _ => Arc::new(
                        Self::cached_inventory(&access.store, &key)
                            .await?
                            .ok_or(Error::Offline)?,
                    ),
                };
                (inventory, RETRY_TTL)
            }
            Err(error) => {
                match api::status(&error) {
                    Some(StatusCode::UNAUTHORIZED) => self.revoke(access, None).await?,
                    Some(
                        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST,
                    ) => self.revoke(access, Some(album)).await?,
                    _ => (),
                }
                return Err(upstream(&error).into());
            }
        };
        self.pinned(access, album)?;
        *memo = Some(Memo {
            until: Instant::now() + ttl,
            inventory: inventory.clone(),
        });
        Ok(inventory)
    }

    async fn cached_inventory(store: &Store, key: &str) -> Result<Option<Inventory>> {
        Ok(store
            .get(key)
            .await?
            .and_then(|bytes| serde_json::from_slice::<Vec<Value>>(&bytes).ok())
            .map(Inventory::new))
    }

    async fn remember_inventory(
        &self,
        access: &Access,
        album: &str,
        prefix: &str,
        key: &str,
        previous: Option<&Memo>,
        assets: Vec<Value>,
    ) -> Result<Arc<Inventory>> {
        let _gate = self.inner.cache_gate.lock().await;
        let pinned = self.pinned(access, album)?;
        let old = match previous {
            Some(previous) => Some(previous.inventory.clone()),
            None => Self::cached_inventory(&access.store, key)
                .await
                .ok()
                .flatten()
                .map(Arc::new),
        };
        if let Some(old) = &old
            && !old.revoked.is_cancelled()
            && old.assets == assets
            && access.store.contains(key).await.unwrap_or(false)
        {
            return Ok(old.clone());
        }
        let mut inventory = Inventory::new(assets);
        if let Some(old) = old {
            let mut retired_manifest = false;
            for stale in &old.assets {
                let Some(id) = stale["id"].as_str() else {
                    continue;
                };
                if !valid_id(id) {
                    continue;
                }
                match inventory.get(id) {
                    Some(current)
                        if current["revision"] == stale["revision"]
                            && current["edited"] == stale["edited"] =>
                    {
                        ()
                    }
                    _ => {
                        if !retired_manifest {
                            old.revoked.cancel();
                            self.notify(false);
                            access.store.remove_prefix(key).await?;
                            retired_manifest = true;
                        }
                        let stale = asset_prefix(prefix, stale);
                        self.inner.video.clear_prefix(&stale).await;
                        access.store.remove_prefix(&stale).await?;
                    }
                }
            }
            if !old.revoked.is_cancelled() {
                inventory.revoked = old.revoked.clone();
            }
        }
        // Metadata and media cache failures must not break online browsing.
        if let Ok(bytes) = serde_json::to_vec(&inventory.assets) {
            let _ = access.store.put(key, bytes.into(), pinned).await;
        }
        Ok(Arc::new(inventory))
    }

    pub(super) async fn assets(
        &self,
        album: &str,
        offset: usize,
        limit: usize,
        kind: Option<&str>,
    ) -> Result<Value> {
        let access = self.access()?;
        let inventory = self.inventory(&access, album).await?;
        let prefix = album_prefix(&access.scope, album);
        let matches = |asset: &&Value| kind.is_none_or(|kind| asset["type"] == kind);
        let total = if kind.is_some() {
            inventory.assets.iter().filter(matches).count()
        } else {
            inventory.assets.len()
        };
        let mut result = json!({"total":total,"items":[]});
        if offset < total {
            let keys = AlbumKeys::new(access.store.keys(&prefix).await.unwrap_or_default());
            let items = inventory
                .ordered(self.order(&access, album)?)
                .filter(matches)
                .skip(offset)
                .take(limit)
                .map(|asset| {
                    let cache =
                        keys.status(&asset_prefix(&prefix, asset), asset["type"] == "video");
                    let mut asset = asset.clone();
                    asset["cache"] = Value::String(cache.to_owned());
                    asset
                })
                .collect();
            result["items"] = Value::Array(items);
        }
        self.pinned(&access, album)?;
        inventory.check()?;
        Ok(result)
    }

    pub(crate) async fn resolve_available(&self, refs: &[Value]) -> Result<Vec<Value>> {
        let refs = refs
            .iter()
            .filter_map(|reference| serde_json::from_value::<Reference>(reference.clone()).ok())
            .collect::<Vec<_>>();
        let access = self.access()?;
        self.resolve_refs(&access, &refs, Resolve::Available).await
    }

    async fn resolve_refs(
        &self,
        access: &Access,
        refs: &[Reference],
        mode: Resolve,
    ) -> Result<Vec<Value>> {
        let subset = matches!(mode, Resolve::Available);
        if !subset && refs.iter().any(|reference| !reference.valid()) {
            return Err(Error::Invalid("Invalid photo reference").into());
        }
        let mut by_album = HashMap::<_, Vec<_>>::new();
        for (index, reference) in refs.iter().enumerate() {
            let album = reference.album.as_str();
            if subset && (!reference.valid() || !self.permits(&access.scope, album)) {
                continue;
            }
            by_album
                .entry(album)
                .or_default()
                .push((index, reference.id.as_deref()));
        }
        let mut selected = (!matches!(mode, Resolve::Check)).then(|| vec![Vec::new(); refs.len()]);
        let mut count = 0;
        let mixed = by_album.len() > 1;
        for (album, refs) in by_album {
            let inventory = match self.inventory(access, album).await {
                Err(error)
                    if matches!(mode, Resolve::Play)
                        && mixed
                        && matches!(
                            error.downcast_ref::<Error>(),
                            Some(Error::Offline | Error::Missing)
                        ) =>
                {
                    continue;
                }
                result => result?,
            };
            let mut seen = HashSet::new();
            for (index, id) in refs {
                let (single, whole) = if let Some(id) = id {
                    match inventory.get(id) {
                        Some(asset) => (Some(asset), None),
                        None if !matches!(mode, Resolve::Check) => continue,
                        None => return Err(Error::Missing.into()),
                    }
                } else {
                    let order = if matches!(mode, Resolve::Check) {
                        Order::Album
                    } else {
                        self.order(access, album)?
                    };
                    (None, Some(inventory.ordered(order)))
                };
                for asset in single.into_iter().chain(whole.into_iter().flatten()) {
                    // Explicit playback references retain their order and multiplicity.
                    if let Some(asset_id) = asset["id"].as_str()
                        && (seen.insert(asset_id) || (id.is_some() && !subset))
                    {
                        if count == MAX_SLIDES {
                            return Err(Error::Invalid(
                                "This presentation contains too many assets",
                            )
                            .into());
                        }
                        if let Some(selected) = &mut selected {
                            selected[index].push(asset.clone());
                        }
                        count += 1;
                    }
                }
            }
            inventory.check()?;
        }
        if self.epoch() != access.epoch {
            return Err(Error::Changed.into());
        }
        Ok(selected.map_or_else(Vec::new, |selected| {
            let mut assets = Vec::with_capacity(count);
            assets.extend(selected.into_iter().flatten());
            assets
        }))
    }

    /// Verify that a rendition still corresponds to the currently allowed asset.
    /// A playback client can periodically repeat this check while a cached
    /// rendition is on screen without transferring the image or video again.
    pub(crate) async fn asset_permit(&self, epoch: u64, asset: &Value) -> Result<AssetPermit> {
        let access = self.access()?;
        if epoch != access.epoch {
            return Err(Error::Changed.into());
        }
        let album = asset["album"].as_str().ok_or(Error::Missing)?;
        let id = asset["id"].as_str().ok_or(Error::Missing)?;
        let inventory = self.inventory(&access, album).await?;
        let current = inventory.get(id).ok_or(Error::Missing)?;
        if current["revision"] != asset["revision"] || current["edited"] != asset["edited"] {
            return Err(Error::Changed.into());
        }
        self.pinned(&access, album)?;
        inventory.check()?;
        Ok(access.permit(&inventory))
    }

    pub(crate) async fn image(&self, album: &str, id: &str, preview: bool) -> Result<Bytes> {
        self.image_rendition(album, id, preview, |bytes, _, _| bytes)
            .await
    }

    pub(crate) async fn leased_image(
        &self,
        album: &str,
        id: &str,
        preview: bool,
    ) -> Result<(Bytes, AssetPermit)> {
        self.image_rendition(album, id, preview, |bytes, access, inventory| {
            (bytes, access.permit(inventory))
        })
        .await
    }

    async fn image_rendition<T>(
        &self,
        album: &str,
        id: &str,
        preview: bool,
        loaded: impl FnOnce(Bytes, &Access, &Inventory) -> T,
    ) -> Result<T> {
        if !valid_id(id) {
            return Err(Error::Missing.into());
        }
        let access = self.access()?;
        let inventory = self.inventory(&access, album).await?;
        let asset = inventory.get(id).ok_or(Error::Missing)?;
        let prefix = asset_prefix(&album_prefix(&access.scope, album), asset);
        let image = self
            .get_image(&access, &inventory, asset, &prefix, preview, false)
            .await?;
        Ok(loaded(image, &access, &inventory))
    }

    async fn get_image(
        &self,
        access: &Access,
        inventory: &Inventory,
        asset: &Value,
        prefix: &str,
        preview: bool,
        offline_job: bool,
    ) -> Result<Bytes> {
        let album = asset["album"].as_str().ok_or(Error::Missing)?;
        let key = format!("{prefix}{}", if preview { "preview" } else { "thumbnail" });
        if let Ok(Some(bytes)) = access.store.get(&key).await {
            self.pinned(access, album)?;
            inventory.check()?;
            return Ok(bytes);
        }
        let result = {
            if self.is_offline(access) {
                return Err(Error::Offline.into());
            }
            let _slot = self.inner.network.acquire().await?;
            self.pinned(access, album)?;
            inventory.check()?;
            access
                .client
                .image(
                    asset["id"].as_str().ok_or(Error::Missing)?,
                    preview,
                    asset["edited"].as_bool().unwrap_or(false),
                )
                .await
        };
        let (bytes, cacheable) = match result {
            Ok(response) => response,
            Err(error) => {
                if api::offline(&error) {
                    self.set_connection(access, Connection::Offline);
                }
                match api::status(&error) {
                    Some(StatusCode::UNAUTHORIZED) => self.revoke(access, None).await?,
                    Some(StatusCode::FORBIDDEN | StatusCode::GONE) => {
                        let _gate = self.inner.cache_gate.lock().await;
                        self.pinned(access, album)?;
                        inventory.revoked.cancel();
                        self.notify(false);
                        self.inner.video.clear_prefix(prefix).await;
                        access.store.remove_prefix(prefix).await?;
                    }
                    _ => (),
                }
                return Err(upstream(&error).into());
            }
        };
        let _gate = self.inner.cache_gate.lock().await;
        let pinned = self.pinned(access, album)?;
        inventory.check()?;
        if cacheable {
            let result = access.store.put(&key, bytes.clone(), pinned).await;
            if offline_job {
                result?;
            }
        } else {
            let _ = access.store.remove_prefix(&key).await;
            if offline_job {
                return Err(Error::NotCacheable.into());
            }
        }
        Ok(bytes)
    }

    pub(crate) async fn check_video(&self, scope: &str, album: &str, id: &str) -> Result<()> {
        let access = self.access()?;
        if scope != access.scope.as_ref() {
            return Err(Error::Changed.into());
        }
        let inventory = self.inventory(&access, album).await?;
        if !inventory
            .get(id)
            .is_some_and(|asset| asset["type"] == "video")
        {
            return Err(Error::Missing.into());
        }
        self.pinned(&access, album)?;
        inventory.check()
    }

    pub(crate) async fn video(&self, album: &str, id: &str) -> Result<String> {
        if !valid_id(id) {
            return Err(Error::Missing.into());
        }
        let access = self.access()?;
        let inventory = self.inventory(&access, album).await?;
        let asset = inventory
            .get(id)
            .filter(|asset| asset["type"] == "video")
            .ok_or(Error::Missing)?;
        let prefix = asset_prefix(&album_prefix(&access.scope, album), asset);
        let _gate = self.inner.cache_gate.lock().await;
        let pinned = self.pinned(&access, album)?;
        inventory.check()?;
        if self.is_offline(&access)
            && video::status(&access.store.keys(&prefix).await?, &prefix) != "full"
        {
            return Err(Error::Offline.into());
        }
        self.inner
            .video
            .url(access.client, access.store, asset, &prefix, pinned)
            .await
    }

    pub(super) fn shows(&self) -> Vec<Show> {
        self.inner
            .state
            .lock()
            .unwrap()
            .saved
            .as_ref()
            .filter(|saved| !saved.denied)
            .map(|saved| saved.shows.clone())
            .unwrap_or_default()
    }

    pub(super) async fn save_show(&self, mut show: Show) -> Result<Show> {
        show.validate()?;
        let access = self.access()?;
        self.resolve_refs(&access, &show.refs, Resolve::Check)
            .await?;
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            let mut saved = photos.current_saved(&access)?;
            if let Some(existing) = show.id.as_ref().and_then(|id| {
                saved
                    .shows
                    .iter_mut()
                    .find(|saved| saved.id.as_ref() == Some(id))
            }) {
                *existing = show.clone();
            } else {
                if saved.shows.len() >= MAX_SHOWS {
                    return Err(
                        Error::Invalid("Delete a presentation before saving another").into(),
                    );
                }
                show.id = Some(new_id());
                saved.shows.push(show.clone());
            }
            let saved = photos.persist(saved).await?;
            photos.inner.state.lock().unwrap().saved = Some(saved);
            Ok(show)
        })
        .await?
    }

    fn current_saved(&self, access: &Access) -> Result<Saved> {
        let state = self.inner.state.lock().unwrap();
        if state.epoch != access.epoch {
            return Err(Error::Changed.into());
        }
        state.saved.clone().ok_or_else(|| Error::Setup.into())
    }

    pub(super) async fn delete_show(&self, id: String) -> Result<()> {
        if !valid_id(&id) {
            return Err(Error::Invalid("Invalid presentation ID").into());
        }
        let access = self.access()?;
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            let mut saved = photos.current_saved(&access)?;
            let count = saved.shows.len();
            saved.shows.retain(|show| show.id.as_deref() != Some(&id));
            if saved.shows.len() == count {
                return Err(Error::Missing.into());
            }
            let saved = photos.persist(saved).await?;
            photos.inner.state.lock().unwrap().saved = Some(saved);
            Ok(())
        })
        .await?
    }

    pub(super) async fn prepare_show(
        &self,
        mut show: Show,
        start_id: Option<String>,
        restart: bool,
    ) -> Result<Value> {
        show.validate()?;
        let album = match show.refs.as_slice() {
            [reference] if reference.id.is_none() => Some(reference.album.as_str()),
            _ => None,
        };
        let start_id = match start_id {
            Some(id) if album.is_some() && valid_id(&id) => Some(id.to_ascii_lowercase()),
            Some(_) => {
                return Err(Error::Invalid("Select a start photo from one whole album").into());
            }
            None => None,
        };
        let access = self.access()?;
        let assets = self
            .resolve_refs(&access, &show.refs, Resolve::Play)
            .await?;
        if start_id
            .as_deref()
            .is_some_and(|id| !assets.iter().any(|asset| asset["id"].as_str() == Some(id)))
        {
            return Err(Error::Missing.into());
        }
        if assets.is_empty() {
            return Err(Error::Invalid("The presentation has no available assets").into());
        }
        let mut command = json!({
            "op":"photo_start","show":show,"epoch":access.epoch,
            "album":album,"start_id":start_id,"restart":restart,
        });
        command["assets"] = Value::Array(assets);
        Ok(command)
    }

    pub(super) async fn prepare_video(&self, album: &str, id: &str) -> Result<Value> {
        if !valid_id(id) {
            return Err(Error::Missing.into());
        }
        let access = self.access()?;
        let inventory = self.inventory(&access, album).await?;
        let asset = inventory
            .get(id)
            .filter(|asset| asset["type"] == "video")
            .ok_or(Error::Missing)?;
        self.pinned(&access, album)?;
        inventory.check()?;
        Ok(json!({"op":"immich_video","asset":asset,"epoch":access.epoch}))
    }

    pub(super) async fn set_offline(&self, album: String, enabled: bool) -> Result<Value> {
        let access = self.access()?;
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            photos.pinned(&access, &album)?;
            let mut saved = photos.current_saved(&access)?;
            if enabled {
                saved.offline.insert(album.clone());
            } else {
                saved.offline.remove(&album);
            }
            let saved = photos.persist(saved).await?;
            photos.stop_worker().await;
            let gate = photos.inner.cache_gate.lock().await;
            {
                let mut state = photos.inner.state.lock().unwrap();
                state.saved = Some(saved);
                state.progress.remove(&album);
            }
            let prefix = album_prefix(&access.scope, &album);
            if !enabled {
                photos.inner.video.clear_prefix(&prefix).await;
            }
            let pin = access.store.pin_prefix(&prefix, enabled).await;
            drop(gate);
            photos.start_worker();
            photos.notify(false);
            pin?;
            Ok(photos.config_value())
        })
        .await?
    }

    pub(crate) async fn clear_photo_cache(&self) -> Result<()> {
        self.clear_offline().await?;
        let _gate = self.inner.cache_gate.lock().await;
        let store = self
            .inner
            .state
            .lock()
            .unwrap()
            .store
            .clone()
            .ok_or(Error::Setup)?;
        store.remove_prefix("").await
    }

    pub(crate) async fn clear_offline(&self) -> Result<()> {
        let photos = self.clone();
        run_owned(async move {
            let _change = photos.inner.change.lock().await;
            let current = {
                let state = photos.inner.state.lock().unwrap();
                state.access.clone().zip(state.saved.clone())
            };
            let Some((access, mut saved)) = current else {
                return Ok(());
            };
            if saved.offline.is_empty() {
                return Ok(());
            }
            let offline = std::mem::take(&mut saved.offline);
            let saved = photos.persist(saved).await?;
            photos.stop_worker().await;
            let _gate = photos.inner.cache_gate.lock().await;
            {
                let mut state = photos.inner.state.lock().unwrap();
                state.saved = Some(saved);
                state.progress.clear();
                state.memo = MemoList::default();
            }
            for album in offline {
                let prefix = album_prefix(&access.scope, &album);
                photos.inner.video.clear_prefix(&prefix).await;
                access.store.pin_prefix(&prefix, false).await?;
            }
            photos.notify(false);
            Ok(())
        })
        .await?
    }

    async fn stop_worker(&self) {
        let worker = self.inner.state.lock().unwrap().worker.take();
        if let Some(worker) = worker {
            worker.stop.cancel();
            let _ = worker.task.await;
        }
    }

    fn start_worker(&self) {
        let mut state = self.inner.state.lock().unwrap();
        let Some(access) = state.access.clone() else {
            return;
        };
        let Some(saved) = &state.saved else { return };
        if saved.denied || saved.offline.is_empty() {
            return;
        }
        let albums = saved.offline.iter().cloned().collect::<Vec<_>>();
        for album in &albums {
            state.progress.entry(album.clone()).or_insert(Progress {
                state: "queued",
                done: 0,
                total: 0,
                error: None,
            });
        }
        let stop = self.inner.shutdown.child_token();
        let task = tokio::spawn({
            let weak = Arc::downgrade(&self.inner);
            let stop = stop.clone();
            async move {
                loop {
                    for album in &albums {
                        let Some(photos) = Self::background(&weak) else {
                            return;
                        };
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => return,
                            _ = photos.sync_album(&access, album) => (),
                        }
                    }
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(SYNC_PERIOD) => (),
                    }
                }
            }
        });
        state.worker = Some(Worker { stop, task });
    }

    async fn sync_album(&self, access: &Access, album: &str) {
        if let Err(error) = self.pin_album(access, album).await {
            let message = match error.downcast_ref::<Error>() {
                Some(Error::Offline) => "Immich is offline; syncing will retry automatically",
                Some(Error::Denied | Error::Missing) => {
                    "Immich no longer allows access to this album"
                }
                Some(Error::NotCacheable) => {
                    "Some assets are unavailable or Immich did not allow caching them"
                }
                _ => "Could not cache the album; check the connection and available cache space",
            };
            self.set_progress(access, album, |progress| {
                progress.state = "error";
                progress.error = Some(message);
            });
            self.notify(false);
        }
    }

    fn set_progress(&self, access: &Access, album: &str, update: impl FnOnce(&mut Progress)) {
        let mut state = self.inner.state.lock().unwrap();
        if matches!(Self::pinned_in(&state, access, album), Ok(true))
            && let Some(progress) = state.progress.get_mut(album)
        {
            update(progress);
        }
    }

    async fn pin_album(&self, access: &Access, album: &str) -> Result<()> {
        self.set_progress(access, album, |progress| {
            *progress = Progress {
                state: "running",
                done: 0,
                total: 0,
                error: None,
            };
        });
        self.notify(false);
        let inventory = self.inventory(access, album).await?;
        let prefix = album_prefix(&access.scope, album);
        let manifest = format!("{prefix}inventory");
        {
            let _gate = self.inner.cache_gate.lock().await;
            inventory.check()?;
            if !access.store.contains(&manifest).await? {
                access
                    .store
                    .put(
                        &manifest,
                        serde_json::to_vec(&inventory.assets)?.into(),
                        true,
                    )
                    .await?;
            }
        }
        let keys = AlbumKeys::new(access.store.keys(&prefix).await?);
        self.set_progress(access, album, |progress| {
            progress.total = inventory.assets.len()
        });
        self.notify(false);
        let mut last_update = Instant::now();
        let mut done = 0;
        for asset in &inventory.assets {
            inventory.check()?;
            let key = asset_prefix(&prefix, asset);
            let video = asset["type"] == "video";
            let mut complete = true;
            for preview in [false, true] {
                if video && preview {
                    break;
                }
                let image = format!("{key}{}", if preview { "preview" } else { "thumbnail" });
                if !keys.images.contains(&image)
                    && let Err(error) = self
                        .get_image(access, &inventory, asset, &key, preview, true)
                        .await
                {
                    if matches!(
                        error.downcast_ref::<Error>(),
                        Some(Error::Missing | Error::NotCacheable)
                    ) {
                        complete = false;
                    } else {
                        return Err(error);
                    }
                }
            }
            if video && keys.status(&key, true) != "full" {
                let _slot = self.inner.network.acquire().await?;
                let result = tokio::select! {
                    biased;
                    _ = inventory.revoked.cancelled() => return Err(Error::Changed.into()),
                    result = self.inner.video.download(access.client.clone(), access.store.clone(), asset, &key) => result,
                };
                if let Err(error) = result {
                    match error.downcast_ref::<video::Failure>() {
                        Some(video::Failure::Missing | video::Failure::NotCacheable) => {
                            complete = false
                        }
                        Some(video::Failure::Forbidden) => return Err(Error::Denied.into()),
                        _ => return Err(error),
                    }
                }
            }
            if complete {
                done += 1;
            }
            self.set_progress(access, album, |progress| progress.done = done);
            if last_update.elapsed() >= Duration::from_millis(500) {
                self.notify(false);
                last_update = Instant::now();
            }
        }
        inventory.check()?;
        access.store.pin_prefix(&prefix, true).await?;
        if done < inventory.assets.len() {
            return Err(Error::NotCacheable.into());
        }
        self.set_progress(access, album, |progress| progress.state = "ready");
        self.notify(false);
        Ok(())
    }
}

pub(super) fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{Path as AxumPath, State as AxumState},
        response::IntoResponse,
        routing::get,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::{net::TcpListener, sync::Notify};

    const ALBUM: &str = "11111111-1111-4111-8111-111111111111";
    const ASSET: &str = "22222222-2222-4222-8222-222222222222";
    const SECOND: &str = "33333333-3333-4333-8333-333333333333";
    const UNDATED: &str = "44444444-4444-4444-8444-444444444444";
    const OTHER_ALBUM: &str = "55555555-5555-4555-8555-555555555555";
    const KEY: &str = "photo-test-key";

    #[derive(Default)]
    struct Mock {
        fail_assets: AtomicBool,
        inventory_stage: AtomicUsize,
        no_store: AtomicBool,
        pause_image: AtomicBool,
        image_started: Notify,
        image_resume: Notify,
    }

    async fn setup() -> (
        tempfile::TempDir,
        Cache,
        Photos,
        String,
        Arc<Mock>,
        JoinHandle<()>,
    ) {
        let mock = Arc::new(Mock::default());
        let router = Router::new()
            .route("/api/server/version", get(|| async { Json(json!({"major":2,"minor":7,"patch":0})) }))
            .route("/api/albums", get(|AxumState(mock): AxumState<Arc<Mock>>| async move {
                let mut albums = vec![json!({"id":ALBUM,"albumName":"Selected","assetCount":1,"albumThumbnailAssetId":ASSET})];
                if mock.inventory_stage.load(Ordering::Relaxed) == 3 {
                    albums.push(json!({"id":OTHER_ALBUM,"albumName":"Another album","assetCount":1,"albumThumbnailAssetId":ASSET}));
                }
                Json(albums)
            }))
            .route("/api/albums/{id}", get(|AxumPath(id): AxumPath<String>, AxumState(mock): AxumState<Arc<Mock>>| async move {
                if mock.fail_assets.load(Ordering::Relaxed) {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let stage = mock.inventory_stage.load(Ordering::Relaxed);
                if id == OTHER_ALBUM {
                    return Json(json!({"id":OTHER_ALBUM,"assets":[
                        {"id":ASSET,"type":"IMAGE","fileCreatedAt":"2025-01-03T00:00:00Z"},
                    ]})).into_response();
                }
                if stage == 3 {
                    return Json(json!({"id":ALBUM,"assets":[
                        {"id":ASSET,"type":"IMAGE","fileCreatedAt":"2025-01-03T00:00:00+02:00"},
                        {"id":UNDATED,"type":"IMAGE"},
                        {"id":SECOND,"type":"IMAGE","fileCreatedAt":"2025-01-02T21:59:59Z"},
                    ]})).into_response();
                }
                Json(json!({"id":ALBUM,"assets":[{
                    "id":ASSET, "type":"IMAGE",
                    "originalFileName": if stage == 0 { "Photo.jpg" } else { "Renamed.jpg" },
                    "updatedAt": if stage < 2 { "2026-01-01" } else { "2026-01-02" }
                }]})).into_response()
            }))
            .route("/api/assets/{id}/thumbnail", get(|AxumState(mock): AxumState<Arc<Mock>>| async move {
                if mock.pause_image.load(Ordering::Relaxed) {
                    mock.image_started.notify_one();
                    mock.image_resume.notified().await;
                }
                let directive = if mock.no_store.load(Ordering::Relaxed) { "private, no-store" } else { "private" };
                ([("cache-control", directive)], Bytes::from_static(b"\xff\xd8\xfftest")).into_response()
            }))
            .with_state(mock.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache")).await.unwrap();
        cache.configure(20, 0).await;
        let photos = Photos::default();
        photos.open(dir.path(), cache.clone()).await.unwrap();
        (dir, cache, photos, url, mock, server)
    }

    fn show_refs(ids: &[Option<&str>]) -> Show {
        Show {
            refs: ids
                .iter()
                .map(|id| Reference {
                    album: ALBUM.to_owned(),
                    id: id.map(str::to_owned),
                })
                .collect(),
            ..Show::default()
        }
    }

    fn ids(items: &Value) -> Vec<&str> {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn album_date_order_normalizes_offsets_and_sorts_equal_instants_consistently() {
        let inventory = Inventory::new(vec![
            json!({"id":"missing"}),
            json!({"id":"later","date":"2024-02-29T14:00:00.001Z"}),
            json!({"id":"same-b","date":"2024-02-29T16:00:00+02:00"}),
            json!({"id":"earlier","date":"2024-02-29"}),
            json!({"id":"same-a","date":"2024-02-29T14:00:00Z"}),
        ]);
        let order = |sort| {
            inventory
                .ordered(sort)
                .map(|asset| asset["id"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            order(Order::Oldest),
            ["earlier", "same-a", "same-b", "later", "missing"]
        );
        assert_eq!(
            order(Order::Newest),
            ["later", "same-a", "same-b", "earlier", "missing"]
        );
        assert_eq!(
            order(Order::Album),
            ["missing", "later", "same-b", "earlier", "same-a"]
        );
    }

    #[tokio::test]
    async fn album_order_applies_before_paging_and_leaves_manual_show_order_untouched() {
        let (_dir, _cache, photos, url, mock, server) = setup().await;
        mock.inventory_stage.store(3, Ordering::Relaxed);
        photos
            .configure(
                "save",
                url,
                KEY.into(),
                BTreeSet::from([ALBUM.to_owned(), OTHER_ALBUM.to_owned()]),
            )
            .await
            .unwrap();
        let oldest = photos.assets(ALBUM, 0, 1, Some("image")).await.unwrap();
        assert_eq!(ids(&oldest["items"]), [SECOND]);
        assert_eq!(oldest["total"], 3);

        photos.set_order(None, "newest").await.unwrap();
        let config = photos
            .set_order(Some(ALBUM.to_owned()), "album")
            .await
            .unwrap();
        assert_eq!(config["default_order"], "newest");
        assert_eq!(config["orders"][ALBUM], "album");
        let page = photos.assets(ALBUM, 1, 2, None).await.unwrap();
        assert_eq!(ids(&page["items"]), [UNDATED, SECOND]);
        let album = photos
            .prepare_show(show_refs(&[None]), Some(SECOND.to_owned()), false)
            .await
            .unwrap();
        assert_eq!(ids(&album["assets"]), [ASSET, UNDATED, SECOND]);
        assert_eq!(album["start_id"], SECOND);
        assert_eq!(album["show"]["layout"], "pan");

        let config = photos
            .set_order(Some(ALBUM.to_owned()), "default")
            .await
            .unwrap();
        assert!(config["orders"].get(ALBUM).is_none());
        let newest = photos
            .prepare_show(show_refs(&[None]), None, false)
            .await
            .unwrap();
        assert_eq!(ids(&newest["assets"]), [ASSET, SECOND, UNDATED]);
        let manual = photos
            .prepare_show(
                show_refs(&[Some(SECOND), Some(ASSET), Some(SECOND)]),
                None,
                false,
            )
            .await
            .unwrap();
        assert_eq!(ids(&manual["assets"]), [SECOND, ASSET, SECOND]);
        assert!(
            manual["album"].is_null(),
            "manual presentations must not seek automatically"
        );

        let mut mixed = show_refs(&[Some(SECOND), Some(UNDATED)]);
        mixed.refs.insert(
            1,
            Reference {
                album: OTHER_ALBUM.to_owned(),
                id: None,
            },
        );
        let mixed = photos.prepare_show(mixed, None, false).await.unwrap();
        assert_eq!(ids(&mixed["assets"]), [SECOND, ASSET, UNDATED]);
        assert_eq!(mixed["assets"][1]["album"], OTHER_ALBUM);
        assert!(
            mixed["album"].is_null(),
            "a mixed presentation must not seek automatically"
        );

        let error = photos
            .prepare_show(show_refs(&[None]), Some(ALBUM.to_owned()), false)
            .await
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Missing)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn album_resume_survives_offline_reopen_but_not_unsharing_or_replacing_connection() {
        let (dir, cache, photos, url, mock, server) = setup().await;
        let allowed = BTreeSet::from([ALBUM.to_owned()]);
        photos
            .configure("save", url.clone(), KEY.into(), allowed.clone())
            .await
            .unwrap();
        photos.assets(ALBUM, 0, 1, None).await.unwrap();
        let epoch = photos.epoch();
        let settings = dir.path().join("immich/settings.json");
        let before = fs::read(&settings).unwrap();
        let asset = json!({"album":ALBUM,"id":ASSET});
        photos.record_displayed(epoch, &asset);
        photos.flush_resume().await.unwrap();
        assert_eq!(fs::read(&settings).unwrap(), before);
        drop(photos);

        mock.fail_assets.store(true, Ordering::Relaxed);
        let restored = Photos::default();
        restored.open(dir.path(), cache).await.unwrap();
        assert_eq!(
            restored.resume_id(restored.epoch(), ALBUM).as_deref(),
            Some(ASSET)
        );
        let album = restored
            .prepare_show(show_refs(&[None]), None, false)
            .await
            .unwrap();
        assert_eq!(ids(&album["assets"]), [ASSET]);
        assert_eq!(restored.status()["connection"], "offline");
        restored
            .set_order(Some(ALBUM.to_owned()), "newest")
            .await
            .unwrap();

        restored
            .configure("save", url.clone(), KEY.into(), BTreeSet::new())
            .await
            .unwrap();
        let config = restored
            .configure("save", url.clone(), KEY.into(), allowed.clone())
            .await
            .unwrap();
        assert!(config["orders"].get(ALBUM).is_none());
        restored.record_displayed(epoch, &asset);
        assert_eq!(restored.resume_id(restored.epoch(), ALBUM), None);
        restored.record_displayed(restored.epoch(), &asset);
        restored.flush_resume().await.unwrap();
        restored
            .configure("save", url, "replacement-key".into(), allowed)
            .await
            .unwrap();
        assert_eq!(restored.resume_id(restored.epoch(), ALBUM), None);
        server.abort();
    }

    #[tokio::test]
    async fn private_settings_and_no_store_survive_offline_restart() {
        let (dir, cache, photos, url, mock, server) = setup().await;
        let allowed = BTreeSet::from([ALBUM.to_owned()]);
        let tested = photos
            .configure("test", url.clone(), KEY.into(), allowed.clone())
            .await
            .unwrap();
        assert_eq!(tested["albums"][0]["id"], ALBUM);
        assert!(!tested.to_string().contains(KEY));
        let settings = dir.path().join("immich/settings.json");
        assert!(!settings.exists());

        let saved = photos
            .configure("save", url, KEY.into(), allowed)
            .await
            .unwrap();
        assert!(!saved.to_string().contains(KEY));
        assert_eq!(
            fs::metadata(&settings).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(settings.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let thumbnail = photos.image(ALBUM, ASSET, false).await.unwrap();
        mock.no_store.store(true, Ordering::Relaxed);
        assert_eq!(photos.image(ALBUM, ASSET, true).await.unwrap(), thumbnail);

        drop(photos);
        mock.fail_assets.store(true, Ordering::Relaxed);
        let restored = Photos::default();
        restored.open(dir.path(), cache).await.unwrap();
        assert_eq!(restored.scope(), saved["scope"].as_str().unwrap());
        assert_eq!(
            restored.image(ALBUM, ASSET, false).await.unwrap(),
            thumbnail
        );
        let error = restored.image(ALBUM, ASSET, true).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Offline)
        ));

        restored
            .configure("disconnect", String::new(), String::new(), BTreeSet::new())
            .await
            .unwrap();
        assert!(!settings.exists());
        server.abort();
    }

    #[tokio::test]
    async fn dropping_photos_stops_an_active_offline_sync() {
        let (_dir, _cache, photos, url, mock, server) = setup().await;
        photos
            .configure("save", url, KEY.into(), BTreeSet::from([ALBUM.to_owned()]))
            .await
            .unwrap();
        mock.pause_image.store(true, Ordering::Relaxed);
        photos.set_offline(ALBUM.to_owned(), true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), mock.image_started.notified())
            .await
            .unwrap();

        let worker = photos.inner.state.lock().unwrap().worker.take().unwrap();
        drop(photos);
        tokio::time::timeout(Duration::from_secs(2), worker.task)
            .await
            .expect("an upstream request kept the offline worker alive")
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn metadata_refresh_does_not_detach_pending_images_from_revocation() {
        let (_dir, _cache, photos, url, mock, server) = setup().await;
        photos
            .configure("save", url, KEY.into(), BTreeSet::from([ALBUM.to_owned()]))
            .await
            .unwrap();
        let assets = photos.assets(ALBUM, 0, 1, None).await.unwrap();
        let staged = photos
            .asset_permit(photos.epoch(), &assets["items"][0])
            .await
            .unwrap();
        mock.pause_image.store(true, Ordering::Relaxed);
        let pending = tokio::spawn({
            let photos = photos.clone();
            async move { photos.image(ALBUM, ASSET, true).await }
        });
        tokio::time::timeout(Duration::from_secs(5), mock.image_started.notified())
            .await
            .unwrap();

        // First change only metadata, then replace the rendition while the
        // original image request is still in flight.
        for stage in [1, 2] {
            mock.inventory_stage.store(stage, Ordering::Relaxed);
            let cell = photos.inner.state.lock().unwrap().memo.get(ALBUM);
            cell.lock().await.as_mut().unwrap().until = Instant::now();
            let assets = photos.assets(ALBUM, 0, 1, None).await.unwrap();
            assert_eq!(assets["items"][0]["title"], "Renamed.jpg");
            assert_eq!(staged.revoked(), stage == 2);
        }

        mock.image_resume.notify_one();
        let error = pending.await.unwrap().unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Changed)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn in_flight_image_cannot_outlive_album_revocation() {
        let (_dir, cache, photos, url, mock, server) = setup().await;
        let scope = photos
            .configure(
                "save",
                url.clone(),
                KEY.into(),
                BTreeSet::from([ALBUM.to_owned()]),
            )
            .await
            .unwrap()["scope"]
            .as_str()
            .unwrap()
            .to_owned();
        let assets = photos.assets(ALBUM, 0, 1, None).await.unwrap();
        let staged = photos
            .asset_permit(photos.epoch(), &assets["items"][0])
            .await
            .unwrap();
        mock.pause_image.store(true, Ordering::Relaxed);
        let pending = tokio::spawn({
            let photos = photos.clone();
            async move { photos.image(ALBUM, ASSET, true).await }
        });
        tokio::time::timeout(Duration::from_secs(5), mock.image_started.notified())
            .await
            .unwrap();
        photos
            .configure("save", url, String::new(), BTreeSet::new())
            .await
            .unwrap();
        assert!(!photos.permits(&scope, ALBUM));
        assert!(staged.revoked());
        mock.image_resume.notify_one();
        let error = pending.await.unwrap().unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::Changed)
        ));
        assert!(
            Store::new(cache)
                .keys(&album_prefix(&scope, ALBUM))
                .await
                .unwrap()
                .is_empty()
        );
        server.abort();
    }
}

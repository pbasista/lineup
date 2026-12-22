use std::{
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout},
    sync::{Semaphore, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::task::AbortOnDropHandle;

use super::{
    Extractor, MAX_STDERR, MAX_VIDEO_OUTPUT, Mode, Profile, canonical_tool, decode, network,
    prepare, video_id, video_status,
};

const IDLE_TTL: Duration = Duration::from_secs(600);
const MEMORY_SAMPLE_INTERVAL: Duration = Duration::from_secs(4);
const MEMORY_RELEASE: u64 = 64 * 1024 * 1024;
// Freeing the worker itself should not immediately make it eligible to restart.
const MEMORY_RESUME: u64 = 128 * 1024 * 1024;
const STARTUP_LIMIT: Duration = Duration::from_secs(20);
const READY: &[u8; 16] = b"LINEUP WORKER 1\n";
const WATCH_PREFIX: &str = "https://www.youtube.com/watch?v=";
const COMMIT_FAST: u8 = 0xa5;
const COMMIT_RECOVERY: u8 = 0xa6;
static WORKERS: Semaphore = Semaphore::const_new(1);

#[derive(PartialEq, Eq)]
struct Identity {
    tool: PathBuf,
    stamps: (FileStamp, FileStamp),
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    changed: (i64, i64),
    modified: (i64, i64),
    len: u64,
}

impl From<std::fs::Metadata> for FileStamp {
    fn from(meta: std::fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            modified: (meta.mtime(), meta.mtime_nsec()),
            len: meta.len(),
        }
    }
}

impl Identity {
    fn stamps(tool: &Path) -> io::Result<Option<(FileStamp, FileStamp)>> {
        // Custom/unmanaged executables retain the normal CLI path. The updater
        // publishes new versions in distinct canonical directories.
        let manifest = match std::fs::metadata(tool.with_file_name("bundle.json")) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some((std::fs::metadata(tool)?.into(), manifest.into())))
    }

    async fn check(tool: &Path) -> Result<Option<Self>> {
        let tool = tool.to_owned();
        let stamps = tokio::task::spawn_blocking(move || {
            Ok::<_, io::Error>(Self::stamps(&tool)?.map(|stamps| Self { tool, stamps }))
        })
        .await??;
        Ok(stamps)
    }
}

fn memory_field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(char::is_whitespace)?;
        if key != name {
            return None;
        }
        value.split_whitespace().next()?.parse().ok()
    })
}

fn cgroup_headroom(root: &Path, group: &Path) -> Option<u64> {
    let number = |directory: &Path, file| {
        std::fs::read_to_string(directory.join(file))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    group
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .filter_map(|dir| {
            let limit = [number(dir, "memory.max"), number(dir, "memory.high")]
                .into_iter()
                .flatten()
                .min()?;
            let used = number(dir, "memory.current")?;
            if limit.saturating_sub(used) >= MEMORY_RESUME {
                return Some(limit - used);
            }
            // Inactive page cache is reclaimable, including cache from media
            // reads. Counting all of it as pressure would eject healthy workers.
            let inactive_file = std::fs::read_to_string(dir.join("memory.stat"))
                .ok()
                .and_then(|stat| memory_field(&stat, "inactive_file"))
                .unwrap_or(0);
            Some(limit.saturating_sub(used.saturating_sub(inactive_file)))
        })
        .min()
}

fn available_memory() -> Option<u64> {
    const ROOT: &str = "/sys/fs/cgroup";
    static GROUP: LazyLock<PathBuf> = LazyLock::new(|| {
        let root = Path::new(ROOT);
        std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|contents| {
                let name = contents
                    .lines()
                    .find_map(|line| line.strip_prefix("0::/"))?;
                let group = Path::new(name);
                group
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
                    .then(|| root.join(group))
            })
            .unwrap_or_else(|| root.to_owned())
    });
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|meminfo| memory_field(&meminfo, "MemAvailable:"))
        .and_then(|kib| kib.checked_mul(1024));
    if host.is_some_and(|available| available < MEMORY_RELEASE) {
        return host;
    }
    // Even on a healthy host, this service or a parent slice can be constrained.
    host.into_iter()
        .chain(cgroup_headroom(Path::new(ROOT), &GROUP))
        .min()
}

struct Worker {
    input: ChildStdin,
    output: ChildStdout,
    proxy: network::WorkerProxy,
    stop: oneshot::Sender<()>,
    reaped: JoinHandle<()>,
    request: u32,
}

impl Worker {
    async fn spawn(tool: &Path) -> Result<Option<Self>> {
        // discard() signals the reaper without blocking the controller. A bundle
        // swap can request the replacement before the old child has exited.
        let Ok(permit) = timeout(Duration::from_secs(1), WORKERS.acquire()).await else {
            return Ok(None);
        };
        let permit = permit?;
        let (work, listener, mut command) = prepare(tool, Mode::Video(Profile::Fast), true).await?;
        let proxy = network::WorkerProxy::new(listener);
        // --no-plugin-dirs followed by this explicit, private root keeps all
        // ambient plugins disabled; reuse the managed yt-dlp Python runtime.
        let plugins = work.path().join("plugins");
        let package = plugins.join("lineup/yt_dlp_plugins/extractor");
        std::fs::create_dir_all(&package)
            .context("Create the private extractor adapter directory")?;
        std::fs::write(
            package.join("lineup.py"),
            include_bytes!("../extract_prime.py"),
        )
        .context("Write the private extractor adapter")?;
        command
            .arg("--plugin-dirs")
            .arg(plugins)
            .args(["--", "lineup:input"])
            .stdin(Stdio::piped())
            // The adapter frames bounded per-request diagnostics on stdout.
            // Nothing writes into an unread raw stderr pipe, even before ready.
            .stderr(Stdio::null());
        if crate::startup::enabled() {
            command.env("LINEUP_PROFILE", "1");
        }
        let mut process = Extractor(
            command
                .spawn()
                .context("Start the YouTube extractor worker")?,
        );
        let input = process.0.stdin.take().expect("piped worker stdin");
        let output = process.0.stdout.take().expect("piped worker stdout");
        let (stop, stopped) = oneshot::channel();
        let reaped = tokio::spawn(async move {
            // Keep the scratch directory and the unique worker permit until the
            // process is reaped, including when a request or the last Primer is dropped.
            let (_work, _permit) = (work, permit);
            tokio::select! {
                biased;
                _ = stopped => {
                    process.kill_group();
                    let _ = process.0.wait().await;
                }
                _ = process.0.wait() => {}
            }
        });
        Ok(Some(Self {
            input,
            output,
            proxy,
            stop,
            reaped,
            request: 0,
        }))
    }

    async fn ready(&mut self) -> io::Result<bool> {
        let proxy_url = self.proxy.url();
        self.proxy
            .request(async {
                // Supply the credential over the private pipe, never in argv
                // or an environment visible through /proc.
                let mut marker = [0; READY.len()];
                self.input.write_u16(proxy_url.len() as u16).await.is_ok()
                    && self.input.write_all(proxy_url.as_bytes()).await.is_ok()
                    && self.output.read_exact(&mut marker).await.is_ok()
                    && &marker == READY
            })
            .await
    }

    fn live(&self) -> bool {
        !self.reaped.is_finished()
    }

    async fn retire(self) {
        let Self {
            input,
            output,
            proxy,
            stop,
            reaped,
            ..
        } = self;
        // Don't keep pipes or authenticated tunnels alive while waiting for the
        // reaper. It owns the scratch directory and the unique worker permit.
        drop((stop, input, output, proxy));
        let _ = reaped.await;
    }

    async fn exchange(
        &mut self,
        url: &str,
        id: &str,
        profile: Profile,
        committed: &mut bool,
    ) -> Result<Response> {
        let commit = match profile {
            Profile::Fast => COMMIT_FAST,
            Profile::Recovery => COMMIT_RECOVERY,
            Profile::Full => unreachable!("JS-capable extraction requires a separate process"),
        };
        self.request += 1;
        let sequence = self.request;
        self.proxy
            .request(async {
                let mut request = [0; 8];
                request[..4].copy_from_slice(&sequence.to_be_bytes());
                request[4..].copy_from_slice(&(url.len() as u32).to_be_bytes());
                self.input.write_all(&request).await?;
                self.input.write_all(url.as_bytes()).await?;
                // The child cannot start extraction until it has this final byte.
                // A successful write commits even if the child dies before replying.
                self.input.write_u8(commit).await?;
                *committed = true;
                Response::read(&mut self.output, sequence, id).await
            })
            .await
            .context("YouTube egress guard failed")?
    }
}

#[derive(Clone, Copy, Default)]
struct PythonTimes {
    requests: u32,
    urlopen_ns: u64,
    elapsed_ns: u64,
    cpu_ns: u64,
}

struct Response {
    info: Option<Value>,
    stderr: Vec<u8>,
    times: PythonTimes,
}

impl Response {
    async fn read(output: &mut ChildStdout, sequence: u32, id: &str) -> Result<Self> {
        // seq:u32, status:u8, json_len:u32, stderr_len:u32, calls:u32,
        // urlopen_ns:u64, python_ns:u64, cpu_ns:u64. All integers use big endian.
        let mut header = [0; 41];
        output
            .read_exact(&mut header)
            .await
            .context("The YouTube extractor worker stopped before returning a result")?;
        let word = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().unwrap());
        let wide = |at: usize| u64::from_be_bytes(header[at..at + 8].try_into().unwrap());
        let status = header[4];
        let json_len = word(5) as usize;
        let stderr_len = word(9) as usize;
        ensure!(
            word(0) == sequence
                && status <= 2
                && (status == 0) == (json_len != 0)
                && (status != 2 || stderr_len == 0),
            "Invalid YouTube extractor worker frame"
        );
        ensure!(
            status != 2 && json_len <= MAX_VIDEO_OUTPUT && stderr_len <= MAX_STDERR,
            "YouTube extraction exceeded its output limit"
        );
        let info = if json_len == 0 {
            None
        } else {
            let mut json = vec![0; json_len];
            output.read_exact(&mut json).await?;
            let info: Value = decode(&json)?;
            ensure!(
                info.is_object()
                    && info["formats"]
                        .as_array()
                        .is_some_and(|formats| formats.iter().all(Value::is_object)),
                "Invalid YouTube video metadata"
            );
            ensure!(
                info["id"].as_str() == Some(id),
                "YouTube did not return the requested video"
            );
            Some(info)
        };
        let mut stderr = vec![0; stderr_len];
        output.read_exact(&mut stderr).await?;
        Ok(Self {
            info,
            stderr,
            times: PythonTimes {
                requests: word(13),
                urlopen_ns: wide(17),
                elapsed_ns: wide(25),
                cpu_ns: wide(33),
            },
        })
    }

    fn into_video(self, profile: Profile) -> Result<(Value, Vec<u8>)> {
        video_status(&self.stderr, profile, self.info.is_some(), true)?;
        Ok((self.info.expect("validated success"), self.stderr))
    }
}

struct Idle {
    worker: Worker,
    identity: Arc<Identity>,
    expires: Instant,
    _expiry: AbortOnDropHandle<()>,
}

impl Idle {
    fn live(&self) -> bool {
        self.expires > Instant::now() && self.worker.live()
    }
}

#[derive(Default)]
struct Slot {
    idle: Option<Idle>,
    incompatible: Option<Identity>,
    generation: u64,
    memory_sample: Option<Instant>,
    pressured: bool,
}

impl Slot {
    fn memory_sample_due(&self) -> bool {
        self.memory_sample
            .is_none_or(|sample| sample.elapsed() >= MEMORY_SAMPLE_INTERVAL)
    }
}

#[derive(Clone, Default)]
pub(in crate::source) struct Primer(Arc<Mutex<Slot>>);

impl Primer {
    pub(in crate::source) fn discard(&self) {
        let mut slot = self.0.lock().unwrap();
        slot.generation = slot.generation.wrapping_add(1);
        slot.idle.take();
    }

    pub(in crate::source) fn is_ready(&self) -> bool {
        let mut slot = self.0.lock().unwrap();
        if slot.idle.as_ref().is_some_and(Idle::live) {
            true
        } else {
            slot.idle.take();
            false
        }
    }

    pub(in crate::source) fn pressured(&self) -> bool {
        self.0.lock().unwrap().pressured
    }

    // Runs on the existing blocking maintenance task. There is no polling
    // when the worker is absent and it is not waiting for memory to recover.
    pub(in crate::source) fn maintain(&self, tool: Option<&Path>) -> bool {
        let identity = {
            let slot = self.0.lock().unwrap();
            let idle = slot.idle.as_ref().filter(|idle| idle.live());
            if idle.is_none() && !slot.pressured {
                return false;
            }
            idle.filter(|idle| Some(idle.identity.tool.as_path()) == tool)
                .map(|idle| idle.identity.clone())
        };
        self.check_memory();
        let Some(identity) = identity else {
            return false;
        };
        if self.pressured()
            || Identity::stamps(&identity.tool).ok().flatten().as_ref() == Some(&identity.stamps)
        {
            return false;
        }
        let mut slot = self.0.lock().unwrap();
        if slot
            .idle
            .as_ref()
            .is_some_and(|idle| Arc::ptr_eq(&idle.identity, &identity))
        {
            slot.idle.take();
            true
        } else {
            false
        }
    }

    fn check_memory(&self) {
        {
            let mut slot = self.0.lock().unwrap();
            if !slot.memory_sample_due() {
                return;
            }
            slot.memory_sample = Some(Instant::now());
        }
        self.observe_memory(available_memory());
    }

    fn observe_memory(&self, available: Option<u64>) {
        let mut slot = self.0.lock().unwrap();
        slot.memory_sample = Some(Instant::now());
        if let Some(available) = available {
            let threshold = if slot.pressured {
                MEMORY_RESUME
            } else {
                MEMORY_RELEASE
            };
            slot.pressured = available < threshold;
            if slot.pressured {
                // Leave checked-out requests alone; park() will dispose of
                // their worker after a complete response.
                slot.idle.take();
            }
        }
    }

    pub(super) async fn start(&self, tool: &Path) -> Result<()> {
        let tool = canonical_tool(tool).await?;
        if let Some((worker, identity, generation)) = self.checkout(&tool, true).await? {
            self.park(worker, identity, generation);
        }
        Ok(())
    }

    pub(super) async fn video(
        &self,
        tool: &Path,
        url: &str,
        profile: Profile,
        mut trace: Option<&mut FastTrace>,
    ) -> Option<Result<(Value, Vec<u8>)>> {
        let suffix = url.strip_prefix(WATCH_PREFIX)?;
        let id = suffix.split_once("&t=").map_or(suffix, |(id, _)| id);
        if !video_id(id) || url.len() > crate::source::MAX_URL {
            return None;
        }
        let (mut worker, identity, generation) = self.checkout(tool, false).await.ok()??;
        if let Some(trace) = trace.as_mut() {
            trace.worker = if worker.request == 0 {
                "first"
            } else {
                "reused"
            };
        }
        let mut committed = false;
        match worker.exchange(url, id, profile, &mut committed).await {
            Ok(response) => {
                if let Some(trace) = trace {
                    trace.times = response.times;
                }
                self.park(worker, identity, generation);
                Some(response.into_video(profile))
            }
            Err(error) if committed => Some(Err(error)),
            Err(_) => {
                if let Some(trace) = trace {
                    trace.worker = "direct";
                }
                None
            }
        }
    }

    // Only the holder of PLAYBACK may start or check out a worker. Cancellation
    // drops the checked-out worker instead of returning an incomplete stream.
    async fn checkout(
        &self,
        tool: &Path,
        warming: bool,
    ) -> Result<Option<(Worker, Arc<Identity>, u64)>> {
        let generation = self.0.lock().unwrap().generation;
        let identity = Identity::check(tool).await;
        let known = identity.as_ref().ok().and_then(Option::as_ref);
        let idle = {
            let mut slot = self.0.lock().unwrap();
            if slot.generation != generation {
                return Ok(None);
            }
            if slot
                .idle
                .as_ref()
                .is_some_and(|idle| known == Some(idle.identity.as_ref()) && idle.live())
            {
                return Ok(if warming {
                    None
                } else {
                    let idle = slot.idle.take().unwrap();
                    Some((idle.worker, idle.identity, generation))
                });
            }
            slot.idle.take()
        };
        if let Some(idle) = idle {
            idle.worker.retire().await;
        }
        let Some(identity) = identity? else {
            return Ok(None);
        };
        if self.0.lock().unwrap().memory_sample_due() {
            let primer = self.clone();
            tokio::task::spawn_blocking(move || primer.check_memory()).await?;
        }
        {
            let mut slot = self.0.lock().unwrap();
            if slot.generation != generation
                || slot.pressured
                || slot.incompatible.as_ref() == Some(&identity)
            {
                return Ok(None);
            }
            slot.incompatible = None;
        }
        let mut trace = crate::startup::enabled().then(StartTrace::new);
        let Some(mut worker) = Worker::spawn(tool).await.map_err(|error| {
            if let Some(trace) = trace.as_mut() {
                trace.outcome = "spawn_error";
            }
            error
        })?
        else {
            if let Some(trace) = trace.as_mut() {
                trace.outcome = "busy";
            }
            return Ok(None);
        };
        if let Some(trace) = trace.as_mut() {
            trace.spawned = Some(Instant::now());
        }
        let ready = timeout(STARTUP_LIMIT, worker.ready()).await;
        match ready {
            Ok(Ok(true)) => {
                if let Some(trace) = trace.as_mut() {
                    trace.outcome = "ready";
                }
                // Do not hand over a URL if the bundle changed during startup.
                if Identity::check(tool).await?.as_ref() != Some(&identity)
                    || self.0.lock().unwrap().generation != generation
                {
                    return Ok(None);
                }
                Ok(Some((worker, Arc::new(identity), generation)))
            }
            Ok(Ok(false)) => {
                if let Some(trace) = trace.as_mut() {
                    trace.outcome = "incompatible";
                }
                let mut slot = self.0.lock().unwrap();
                if slot.generation == generation {
                    slot.incompatible = Some(identity);
                }
                Ok(None)
            }
            Ok(Err(err)) => {
                if let Some(trace) = trace.as_mut() {
                    trace.outcome = "guard_error";
                }
                Err(err).context("YouTube egress guard failed")
            }
            Err(err) => {
                if let Some(trace) = trace.as_mut() {
                    trace.outcome = "timeout";
                }
                Err(err).context("YouTube extractor worker startup timed out")
            }
        }
    }

    fn park(&self, worker: Worker, identity: Arc<Identity>, generation: u64) {
        let mut slot = self.0.lock().unwrap();
        if generation != slot.generation
            || slot.pressured
            || !worker.live()
            || worker.request == u32::MAX
        {
            return;
        }
        let expires = Instant::now() + IDLE_TTL;
        let primer = Arc::downgrade(&self.0);
        let expiry = tokio::spawn(async move {
            sleep_until(expires).await;
            if let Some(primer) = primer.upgrade() {
                let mut slot = primer.lock().unwrap();
                if slot
                    .idle
                    .as_ref()
                    .is_some_and(|idle| idle.expires <= Instant::now())
                {
                    slot.idle.take();
                }
            }
        });
        slot.idle = Some(Idle {
            worker,
            identity,
            expires,
            _expiry: AbortOnDropHandle::new(expiry),
        });
    }
}

pub(super) struct FastTrace {
    started: Instant,
    worker: &'static str,
    outcome: &'static str,
    times: PythonTimes,
}

impl FastTrace {
    pub(super) fn new() -> Option<Self> {
        crate::startup::enabled().then(|| Self {
            started: Instant::now(),
            worker: "direct",
            outcome: "cancelled",
            times: PythonTimes::default(),
        })
    }

    pub(super) fn finish(&mut self, success: bool) {
        self.outcome = if success { "ok" } else { "error" };
    }
}

impl Drop for FastTrace {
    fn drop(&mut self) {
        let _ = writeln!(
            io::stderr().lock(),
            "lineup_profile fast_extract worker={} outcome={} elapsed_ms={} urlopen_requests={} urlopen_ms={} python_ms={} python_cpu_ms={}",
            self.worker,
            self.outcome,
            self.started.elapsed().as_millis(),
            self.times.requests,
            self.times.urlopen_ns / 1_000_000,
            self.times.elapsed_ns / 1_000_000,
            self.times.cpu_ns / 1_000_000,
        );
    }
}

struct StartTrace {
    started: Instant,
    spawned: Option<Instant>,
    outcome: &'static str,
}

impl StartTrace {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            spawned: None,
            outcome: "cancelled",
        }
    }
}

impl Drop for StartTrace {
    fn drop(&mut self) {
        let finished = Instant::now();
        let spawned = self.spawned.unwrap_or(finished);
        let _ = writeln!(
            io::stderr().lock(),
            "lineup_profile worker_start outcome={} spawn_ms={} ready_ms={}",
            self.outcome,
            (spawned - self.started).as_millis(),
            (finished - spawned).as_millis(),
        );
    }
}

#[cfg(test)]
mod tests;

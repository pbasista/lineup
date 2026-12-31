mod cache;
mod worker;

use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap},
    fmt, io,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, Once,
        atomic::{
            AtomicBool,
            Ordering::{Acquire, Release},
        },
    },
    thread,
    time::{Duration, Instant},
};

use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JClass, JObject, JObjectArray, JString, JValue},
    sys::{jlong, jstring},
};
use serde_json::{Value, json};

use crate::{
    youtube::{playlist_id, video_id},
    youtube_policy,
};
use cache::{Cache, Mode, Policy, Selection};
use worker::{Runtime, Scope, Wake, Worker};

const MAX_ENTRIES: usize = 384;
const PREVIEW_FRESH_MS: i64 = 5 * 60_000;
const PREVIEW_RETRY_MS: i64 = 30_000;
const PREVIEW_QUEUE_MS: i64 = 6_000;
const SPONSOR_POLLS: u8 = 20;
const SPONSOR_DELAY: Duration = Duration::from_millis(250);
const STARTUP_LIMIT: Duration = Duration::from_secs(40);
// One overall metadata budget across the Rust policy's internal worker exchanges.
const REQUEST_LIMIT: Duration = Duration::from_secs(38);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Current,
    Playlist,
    Next,
    Intent,
    Sponsor,
    Preview,
    Warm,
}

type Task<S> = Box<dyn FnOnce(&Service, &mut S) + Send>;

struct Job<S> {
    ready: Instant,
    priority: Priority,
    serial: u64,
    task: Task<S>,
}

// A delayed sponsor poll must not occupy the extractor or delay ready jobs.
struct OrderedJob<S, K>(K, Job<S>);

impl<S, K: Ord> PartialEq for OrderedJob<S, K> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<S, K: Ord> Eq for OrderedJob<S, K> {}
impl<S, K: Ord> PartialOrd for OrderedJob<S, K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<S, K: Ord> Ord for OrderedJob<S, K> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

type Ready<S> = OrderedJob<S, Reverse<(Priority, u64)>>;
type Delayed<S> = OrderedJob<S, Reverse<(Instant, u64)>>;

struct Jobs<S> {
    closed: bool,
    serial: u64,
    ready: BinaryHeap<Ready<S>>,
    delayed: BinaryHeap<Delayed<S>>,
}

struct Queue<S> {
    jobs: Mutex<Jobs<S>>,
    wake: Condvar,
}

impl<S> Default for Queue<S> {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(Jobs {
                closed: false,
                serial: 0,
                ready: BinaryHeap::new(),
                delayed: BinaryHeap::new(),
            }),
            wake: Condvar::new(),
        }
    }
}

impl<S> Queue<S> {
    fn push(&self, priority: Priority, task: impl FnOnce(&Service, &mut S) + Send + 'static) {
        self.schedule(priority, Duration::ZERO, task);
    }

    fn schedule(
        &self,
        priority: Priority,
        delay: Duration,
        task: impl FnOnce(&Service, &mut S) + Send + 'static,
    ) {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.closed {
            return;
        }
        let serial = jobs.serial;
        jobs.serial += 1;
        let ready = Instant::now() + delay;
        let job = Job {
            ready,
            priority,
            serial,
            task: Box::new(task),
        };
        if delay.is_zero() {
            jobs.ready
                .push(OrderedJob(Reverse((priority, serial)), job));
        } else {
            jobs.delayed.push(OrderedJob(Reverse((ready, serial)), job));
        }
        self.wake.notify_one();
    }

    fn take(&self) -> Option<Task<S>> {
        let mut jobs = self.jobs.lock().unwrap();
        while !jobs.closed {
            let now = Instant::now();
            while jobs.delayed.peek().is_some_and(|job| job.1.ready <= now) {
                let job = jobs.delayed.pop().unwrap().1;
                jobs.ready
                    .push(OrderedJob(Reverse((job.priority, job.serial)), job));
            }
            if let Some(job) = jobs.ready.pop() {
                return Some(job.1.task);
            }
            jobs = if let Some(next) = jobs.delayed.peek() {
                let wait = next.1.ready.saturating_duration_since(now);
                self.wake.wait_timeout(jobs, wait).unwrap().0
            } else {
                self.wake.wait(jobs).unwrap()
            };
        }
        None
    }

    fn close(&self) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.closed = true;
        jobs.ready.clear();
        jobs.delayed.clear();
        self.wake.notify_one();
    }
}

/// FIFO for rejections and retry deadlines; touch-on-read for preview metadata.
struct Bounded<V> {
    entries: HashMap<String, (u64, V)>,
    serial: u64,
}

impl<V> Default for Bounded<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            serial: 0,
        }
    }
}

impl<V> Bounded<V> {
    fn get(&self, key: &str) -> Option<&V> {
        Some(&self.entries.get(key)?.1)
    }

    fn touch(&mut self, key: &str) -> Option<&V> {
        let (serial, value) = self.entries.get_mut(key)?;
        self.serial += 1;
        *serial = self.serial;
        Some(value)
    }

    fn insert(&mut self, key: String, value: V, access_order: bool) {
        self.serial += 1;
        match self.entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (serial, old) = entry.get_mut();
                if access_order {
                    *serial = self.serial;
                }
                *old = value;
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((self.serial, value));
            }
        }
        if self.entries.len() > MAX_ENTRIES {
            let key = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.0)
                .unwrap()
                .0
                .clone();
            self.entries.remove(&key);
        }
    }

    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }
}

#[derive(Default)]
struct Cancel(AtomicBool);

impl Cancel {
    fn cancelled(&self) -> bool {
        self.0.load(Acquire)
    }
    fn stop(&self) {
        self.0.store(true, Release);
    }
}

struct Callback {
    id: jlong,
    cancel: Arc<Cancel>,
}

enum Delivery {
    Callback(Callback),
    Intent(Arc<Intent>),
}

impl Delivery {
    fn cancel(&self) -> &Cancel {
        match self {
            Self::Callback(callback) => &callback.cancel,
            Self::Intent(intent) => &intent.cancel,
        }
    }
}

#[derive(Default)]
struct Intent {
    cancel: Cancel,
    // A joined intent must still deliver even if a different speculative preload
    // becomes the most recent one while the original exchange is finishing.
    waiter: Mutex<Option<Callback>>,
}

struct Preload {
    id: String,
    mode: Mode,
    probe_hdr: bool,
    policy: Policy,
    pending: Arc<Intent>,
}

impl Preload {
    fn matches(&self, spec: &Resolve) -> bool {
        self.id == spec.id
            && self.mode == spec.mode
            && self.probe_hdr == spec.probe_hdr
            && self.policy == spec.policy
    }

    fn joined(&self) -> bool {
        self.pending
            .waiter
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|waiter| !waiter.cancel.cancelled())
    }
}

struct Resolve {
    id: String,
    mode: Mode,
    probe_hdr: bool,
    refresh: bool,
    rejected: Option<Vec<Value>>,
    policy: Policy,
    purpose: &'static str,
    submitted: i64,
    priority: Priority,
}

struct Platform {
    vm: JavaVM,
    object: GlobalRef,
}

impl Platform {
    fn call<T>(
        &self,
        action: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> jni::errors::Result<T>,
    ) -> Option<T> {
        let mut env = self.vm.attach_current_thread_as_daemon().ok()?;
        let result = env.with_local_frame(16, |env| action(env, self.object.as_obj()));
        // JNI can report platform exceptions (e.g. failure to install optional assets).
        if result.is_err() && env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        result.ok()
    }

    fn background(&self) {
        self.call(|env, object| {
            env.call_method(object, "background", "()V", &[])?;
            Ok(())
        });
    }

    fn offline(&self) -> bool {
        self.call(|env, object| env.call_method(object, "offline", "()Z", &[])?.z())
            .unwrap_or(false)
    }

    fn caps(&self) -> Option<Value> {
        let caps: String = self.call(|env, object| {
            let text = JString::from(
                env.call_method(object, "capabilities", "()Ljava/lang/String;", &[])?
                    .l()?,
            );
            let text = env.get_string(&text)?;
            Ok(text.into())
        })?;
        serde_json::from_str(&caps).ok()
    }

    fn runtime(&self) -> Option<Runtime> {
        self.call(|env, object| {
            let paths = JObjectArray::from(
                env.call_method(object, "runtime", "()[Ljava/lang/String;", &[])?
                    .l()?,
            );
            let mut path = |index| -> jni::errors::Result<PathBuf> {
                let value = JString::from(env.get_object_array_element(&paths, index)?);
                let text: String = env.get_string(&value)?.into();
                Ok(text.into())
            };
            let runtime = Runtime {
                root: path(0)?,
                python: path(1)?,
                quickjs: path(2)?,
            };
            static CLEAN: Once = Once::new();
            CLEAN.call_once(|| worker::clean_scratch(&runtime.root));
            Ok(runtime)
        })
    }

    fn complete(&self, id: jlong, result: &Value) {
        self.call(|env, object| {
            let text = env.new_string(result.to_string())?;
            env.call_method(
                object,
                "completed",
                "(JLjava/lang/String;)V",
                &[JValue::Long(id), JValue::Object(&text)],
            )?;
            Ok(())
        });
    }
}

struct Service {
    platform: Platform,
    closed: AtomicBool,
    wake: Wake,
    work: Queue<Work>,
    cache: Queue<Cache>,
    caps: Mutex<Option<Arc<Value>>>,
    callbacks: Mutex<HashMap<jlong, Arc<Cancel>>>,
    previews: Mutex<Bounded<(i64, Value)>>,
    preload: Mutex<Option<Preload>>,
    warming: Mutex<Option<Arc<Cancel>>>,
    worker_ready: AtomicBool,
}

impl Service {
    fn open(platform: Platform, directory: PathBuf) -> io::Result<Arc<Self>> {
        let service = Arc::new(Self {
            platform,
            closed: AtomicBool::new(false),
            wake: Wake::new()?,
            work: Queue::default(),
            cache: Queue::default(),
            caps: Mutex::new(None),
            callbacks: Mutex::default(),
            previews: Mutex::default(),
            preload: Mutex::default(),
            warming: Mutex::default(),
            worker_ready: AtomicBool::new(false),
        });
        let cache = Arc::clone(&service);
        thread::Builder::new()
            .name("LineUp-resolver-cache".into())
            .spawn(move || {
                cache.platform.background();
                let mut state = Cache::new(directory);
                while let Some(task) = cache.cache.take() {
                    task(&cache, &mut state);
                }
            })?;
        let work = Arc::clone(&service);
        if let Err(error) = thread::Builder::new()
            .name("LineUp-resolver".into())
            .spawn(move || {
                work.platform.background();
                worker::block_sigpipe();
                let mut state = Work::default();
                while let Some(task) = work.work.take() {
                    task(&work, &mut state);
                }
                state.stop(&work);
            })
        {
            service.close();
            return Err(error);
        }
        Ok(service)
    }

    fn close(&self) {
        self.closed.store(true, Release);
        self.cache.close();
        self.work.close();
        self.wake.notify();
        self.callbacks.lock().unwrap().clear();
    }

    fn cancelled(&self, cancel: Option<&Cancel>) -> bool {
        self.closed.load(Acquire) || cancel.is_some_and(Cancel::cancelled)
    }

    fn register(&self, id: jlong) -> Callback {
        let cancel = Arc::new(Cancel::default());
        self.callbacks
            .lock()
            .unwrap()
            .insert(id, Arc::clone(&cancel));
        Callback { id, cancel }
    }

    fn cancel(&self, id: jlong) {
        if let Some(cancel) = self.callbacks.lock().unwrap().remove(&id) {
            self.stop(&cancel);
        }
    }

    fn stop(&self, cancel: &Cancel) {
        cancel.stop();
        self.wake.notify();
    }

    fn complete(&self, callback: Callback, result: Value) {
        self.callbacks.lock().unwrap().remove(&callback.id);
        if !self.cancelled(Some(&callback.cancel)) {
            self.platform.complete(callback.id, &result);
        }
    }

    fn deliver(&self, delivery: Delivery, result: Value) {
        match delivery {
            Delivery::Callback(callback) => self.complete(callback, result),
            Delivery::Intent(token) => {
                {
                    let mut preload = self.preload.lock().unwrap();
                    if preload
                        .as_ref()
                        .is_some_and(|intent| Arc::ptr_eq(&intent.pending, &token))
                    {
                        *preload = None;
                    }
                }
                let callback = token.waiter.lock().unwrap().take();
                if let Some(callback) = callback {
                    self.complete(callback, result);
                }
            }
        }
    }

    fn caps(&self) -> Option<Arc<Value>> {
        let mut cached = self.caps.lock().unwrap();
        if cached.is_none() {
            *cached = self.platform.caps().map(Arc::new);
        }
        cached.clone()
    }

    fn warm(&self) {
        let mut warming = self.warming.lock().unwrap();
        if self.worker_ready.load(Acquire) || warming.is_some() {
            return;
        }
        let token = Arc::new(Cancel::default());
        *warming = Some(Arc::clone(&token));
        self.work.push(Priority::Warm, move |service, work| {
            if !service.cancelled(Some(&token)) {
                match work.ready(service, Some(&token), true) {
                    Ok(_) => {
                        service.caps();
                    }
                    Err(_) if !service.cancelled(Some(&token)) => {
                        warn(format_args!("Could not prewarm the packaged extractor"))
                    }
                    Err(_) => (),
                }
            }
            let mut warming = service.warming.lock().unwrap();
            if warming
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &token))
            {
                *warming = None;
            }
        });
    }

    fn suspend_warm(&self) {
        if let Some(token) = self.warming.lock().unwrap().take() {
            self.stop(&token);
        }
    }

    fn submit(&self, id: jlong, command: Value) {
        match str_at(&command, "op") {
            "warm" => self.warm(),
            "suspend" => self.suspend_warm(),
            "resolve" => self.resolve(command, Some(self.register(id))),
            "preload" => self.resolve(command, None),
            "reject" if video_id(str_at(&command, "id")) => {
                self.cache.push(Priority::Current, move |_, cache| {
                    let status = i64_at(&command, "status");
                    let mut command = command;
                    let Value::String(url) = command["url"].take() else {
                        return;
                    };
                    cache.reject(str_at(&command, "id"), url, status);
                })
            }
            "playlist" => self.playlist(command, self.register(id)),
            "tracks" => self.tracks(command, self.register(id)),
            "preview" => self.preview(command, self.register(id)),
            "sponsor" => self.sponsor(command, self.register(id), SPONSOR_POLLS, Duration::ZERO),
            _ => (),
        }
    }

    fn resolve(&self, mut command: Value, mut callback: Option<Callback>) {
        let intent = callback.is_none();
        let next = bool_at(&command, "next");
        let mode = match str_at(&command, "mode") {
            "audio" => Some(Mode::Audio),
            "video" if bool_at(&command, "sdr") => Some(Mode::Sdr),
            "video" => Some(Mode::Video),
            _ => None,
        };
        let probe_hdr = bool_at(&command, "probeHdr");
        let mut item = command["item"].take();
        let id = str_at(&item, "id");
        let mut preload = self.preload.lock().unwrap();
        let Some(mode) = mode.filter(|_| video_id(id)) else {
            if !next {
                self.cancel_intent(&mut preload);
            }
            drop(preload);
            if let Some(callback) = callback {
                self.complete(callback, invalid("Invalid YouTube video request."));
            }
            return;
        };
        let (priority, purpose) = if intent {
            (Priority::Intent, "intent")
        } else if next {
            (Priority::Next, "next")
        } else {
            (Priority::Current, "current")
        };
        let spec = Resolve {
            id: id.to_owned(),
            mode,
            probe_hdr,
            refresh: bool_at(&item, "refresh"),
            policy: Policy::new(&item, mode),
            priority,
            purpose,
            submitted: elapsed_ms(),
            rejected: item
                .as_object_mut()
                .and_then(|item| match item.remove("rejected") {
                    Some(Value::Array(values)) => Some(values),
                    _ => None,
                }),
        };
        if let Some(preload) = preload.as_ref().filter(|preload| preload.matches(&spec)) {
            if intent {
                return;
            }
            if !spec.refresh && !preload.joined() {
                *preload.pending.waiter.lock().unwrap() = callback.take();
                return;
            }
        }
        if !next {
            self.cancel_intent(&mut preload);
        }
        let delivery = if let Some(callback) = callback {
            Delivery::Callback(callback)
        } else {
            let pending = Arc::new(Intent::default());
            *preload = Some(Preload {
                id: spec.id.clone(),
                mode: spec.mode,
                probe_hdr,
                policy: spec.policy.clone(),
                pending: Arc::clone(&pending),
            });
            Delivery::Intent(pending)
        };
        drop(preload);
        self.cache.push(priority, move |service, cache| {
            service.resolve_disk(cache, spec, delivery)
        });
    }

    fn cancel_intent(&self, intent: &mut Option<Preload>) {
        if intent.as_ref().is_some_and(|intent| !intent.joined()) {
            self.stop(&intent.take().unwrap().pending.cancel);
        }
    }

    fn resolve_disk(&self, cache: &Cache, mut spec: Resolve, delivery: Delivery) {
        if self.cancelled(Some(delivery.cancel())) {
            return;
        }
        let start = elapsed_ms();
        let disk = cache.read(&spec.id, spec.mode);
        let saved = cache::for_policy(disk.as_ref(), &spec.policy);
        if self.platform.offline() {
            info(format_args!(
                "request={} source=offline queue_ms={}",
                spec.purpose,
                start - spec.submitted
            ));
            let message = if spec.mode == Mode::Sdr {
                "The TV is offline and this item is not completely cached in SDR."
            } else {
                "The TV is offline."
            };
            self.finish(
                cache,
                &spec,
                disk,
                failure("offline", message),
                false,
                delivery,
            );
            return;
        }
        let probe_hdr = spec.probe_hdr
            && saved.is_some_and(cache::is_sdr)
            && self
                .caps()
                .is_some_and(|caps| bool_at(&caps, "hdr10") || bool_at(&caps, "hlg"));
        if !spec.refresh
            && !probe_hdr
            && saved.is_some_and(|saved| {
                spec.mode.matches(saved)
                    && cache::fresh_quality(saved, &spec)
                    && cache.rejected_status(saved) == 0
            })
        {
            info(format_args!(
                "request={} source=cache queue_ms={} lookup_ms={}",
                spec.purpose,
                start - spec.submitted,
                elapsed_ms() - start
            ));
            self.selected(
                spec.purpose,
                "cache",
                cache::take_for_policy(disk.unwrap(), &spec.policy),
                delivery,
            );
            return;
        }
        let supplied = if spec.refresh {
            spec.rejected.take()
        } else {
            None
        };
        let denied = cache.denied(supplied, saved);
        // Rechecking a degraded preload must also bypass the worker's recent
        // inventories. Unlike renewal of a rejected URL, this still permits
        // retaining an unexpired, better stream if the new check fares worse.
        let retry_degraded = spec.mode != Mode::Audio && saved.is_some_and(cache::degraded_quality);
        let observed_video = cache.observed_video(disk.as_ref(), &spec);
        self.work.push(spec.priority, move |service, work| {
            if service.cancelled(Some(delivery.cancel())) { return; }
            let renew = spec.refresh || denied.is_some();
            let result = if let Some(caps) = service.caps() {
                let mut request = json!({ "op": "resolve", "id": spec.id, "mode": spec.mode.wire(),
                    "refresh": renew || retry_degraded, "caps": *caps, "prefer_sdr": spec.mode == Mode::Sdr });
                spec.policy.apply(&mut request);
                if let Some(video) = observed_video { request["observedVideo"] = video; }
                let quality = format!("{}-{}{}", spec.id, spec.mode.cache(), spec.policy.key);
                if spec.probe_hdr {
                    request["probeHdr"] = json!(true);
                } else if !retry_degraded && (!spec.refresh || denied.is_some()) && work.cooling_down(&quality) {
                    request["skipFull"] = json!(true);
                }
                if let Some(denied) = denied { request["rejected"] = Value::Array(denied); }
                work.request(service, &request, spec.purpose, spec.submitted, Some(delivery.cancel()), Some(quality))
            } else { Some(stopped()) };
            if service.cancelled(Some(delivery.cancel())) { return; }
            if let Some(result) = result {
                // A playback rejection or another resolve may have updated the entry while
                // this exchange was in flight. All read/modify/write operations use cacheIo.
                service.cache.push(Priority::Current, move |service, cache| {
                    if !service.cancelled(Some(delivery.cancel())) {
                        service.finish(cache, &spec, cache.read(&spec.id, spec.mode), result, !renew, delivery);
                    }
                });
            }
        });
    }

    fn finish(
        &self,
        cache: &Cache,
        spec: &Resolve,
        disk: Option<Value>,
        result: Value,
        can_retain: bool,
        delivery: Delivery,
    ) {
        let Selection { result, source } = cache.finish(spec, disk, result, can_retain);
        if source == "worker"
            && let Some(details) = cache::preview_details(&result)
        {
            self.memo(spec.id.clone(), details);
        }
        if matches!(source, "worker" | "retained") {
            self.selected(spec.purpose, source, result, delivery);
        } else {
            self.deliver(delivery, result);
        }
    }

    fn selected(&self, purpose: &str, source: &str, mut result: Value, delivery: Delivery) {
        let video = !str_at(&result, "video").is_empty();
        let audio = !str_at(&result, "audio").is_empty();
        let layout = if video {
            if audio { "split" } else { "muxed" }
        } else {
            "audio"
        };
        let downgrade = token(str_at(&result, "qualityDowngrade"));
        if video {
            let notice = token(str_at(&result, "qualityNotice"));
            let range = match str_at(&result, "hdrType") {
                hdr @ ("hdr10" | "hlg") => hdr,
                _ if bool_at(&result, "hdr") => "hdr",
                _ => "sdr",
            };
            info(format_args!(
                "request={purpose} selected={source} layout={layout} video={}x{}@{:?} codec={} range={range} quality={downgrade} quality_notice={notice}",
                cache::width(&result),
                i64_at(&result, "height"),
                f64_at(&result, "fps")
                    .filter(|fps| fps.is_finite())
                    .unwrap_or(0.0),
                token(str_at(&result, "videoCodec"))
            ));
        } else {
            info(format_args!(
                "request={purpose} selected={source} layout={layout} quality={downgrade}"
            ));
        }
        cache::visible(&mut result);
        self.deliver(delivery, result);
    }

    fn playlist(&self, command: Value, callback: Callback) {
        if !playlist_id(str_at(&command, "id")) {
            self.complete(callback, invalid("Invalid YouTube playlist ID."));
            return;
        }
        let submitted = elapsed_ms();
        self.work.push(Priority::Playlist, move |service, work| {
            if let Some(result) = work.request(service, &command, "playlist", submitted, Some(&callback.cancel), None) {
                let result = youtube_policy::playlist(result);
                if let Some(items) = result["items"].as_array() {
                    service.memo(format!("list:{}", str_at(&command, "id")), json!({
                        "title": str_at(&result, "title"), "author": str_at(&result, "owner"), "count": items.len(),
                    }));
                }
                service.complete(callback, result);
            }
        });
    }

    fn tracks(&self, mut command: Value, callback: Callback) {
        let id = str_at(&command, "id");
        if !video_id(id) {
            self.complete(callback, invalid("Invalid YouTube video ID."));
            return;
        }
        let key = format!("tracks:{id}");
        let submitted = elapsed_ms();
        self.work.push(Priority::Next, move |service, work| {
            if service.cancelled(Some(&callback.cancel)) {
                return;
            }
            if let Some(result) = service.preview_hit(&key) {
                service.complete(callback, result);
                return;
            }
            if service.platform.offline() {
                service.complete(callback, failure("offline", "The TV is offline."));
                return;
            }
            let Some(caps) = service.caps() else {
                service.complete(callback, stopped());
                return;
            };
            command["caps"] = (*caps).clone();
            let Some(result) = work.request(
                service,
                &command,
                "tracks",
                submitted,
                Some(&callback.cancel),
                None,
            ) else {
                return;
            };
            if result.get("error").is_some() {
                service.complete(callback, result);
            } else {
                service
                    .cache
                    .push(Priority::Current, move |service, cache| {
                        if service.cancelled(Some(&callback.cancel)) {
                            return;
                        }
                        let catalog = cache.catalog(str_at(&command, "id"), &result);
                        service.memo(key, catalog.clone());
                        service.complete(callback, catalog);
                    });
            }
        });
    }

    fn preview(&self, command: Value, callback: Callback) {
        let id = str_at(&command, "id");
        let playlist = bool_at(&command, "playlist");
        if !(if playlist {
            playlist_id(id)
        } else {
            video_id(id)
        }) {
            self.complete(callback, invalid("Invalid YouTube preview request."));
            return;
        }
        let key = if playlist {
            format!("list:{id}")
        } else {
            id.to_owned()
        };
        if let Some(result) = self.preview_hit(&key) {
            self.complete(callback, result);
            return;
        }
        let submitted = elapsed_ms();
        self.cache.push(Priority::Preview, move |service, cache| {
            if !playlist && let Some(result) = cache.preview(str_at(&command, "id")) {
                service.memo(key, result.clone());
                service.complete(callback, result);
                return;
            }
            service.work.push(Priority::Preview, move |service, work| {
                if let Some(result) = service.preview_hit(&key) {
                    service.complete(callback, result);
                    return;
                }
                if service.platform.offline() || elapsed_ms() - submitted >= PREVIEW_QUEUE_MS {
                    service.complete(
                        callback,
                        invalid("YouTube preview metadata is unavailable."),
                    );
                    return;
                }
                if let Some(result) =
                    work.request(service, &command, "preview", submitted, None, None)
                {
                    let result = service.preview_hit(&key).unwrap_or_else(|| {
                        service.memo(key, result.clone());
                        result
                    });
                    service.complete(callback, result);
                }
            });
        });
    }

    fn memo(&self, key: String, value: Value) {
        let ttl = if value.get("error").is_some() {
            PREVIEW_RETRY_MS
        } else {
            PREVIEW_FRESH_MS
        };
        self.previews
            .lock()
            .unwrap()
            .insert(key, (elapsed_ms() + ttl, value), true);
    }

    fn preview_hit(&self, key: &str) -> Option<Value> {
        let mut previews = self.previews.lock().unwrap();
        let (expiry, value) = previews.touch(key)?;
        if elapsed_ms() < *expiry {
            return Some(value.clone());
        }
        previews.remove(key);
        None
    }

    fn sponsor(&self, command: Value, callback: Callback, remaining: u8, delay: Duration) {
        let submitted = elapsed_ms();
        self.work
            .schedule(Priority::Sponsor, delay, move |service, work| {
                if service.cancelled(Some(&callback.cancel)) {
                    return;
                }
                let result = if service.platform.offline() {
                    None
                } else {
                    work.request(
                        service,
                        &command,
                        "sponsor",
                        submitted + delay.as_millis() as i64,
                        None,
                        None,
                    )
                };
                if let Some(segments) = result
                    .as_ref()
                    .and_then(|result| result["segments"].as_array())
                    && let Some(duration) = f64_at(&command, "duration")
                {
                    let id = str_at(&command, "id");
                    if video_id(id) {
                        let id = id.to_owned();
                        let segments = segments.clone();
                        service.cache.push(Priority::Sponsor, move |_, cache| {
                            cache.segments(&id, duration, &segments)
                        });
                    }
                }
                if remaining > 1
                    && result
                        .as_ref()
                        .is_some_and(|result| bool_at(result, "segmentsPending"))
                {
                    service.sponsor(command, callback, remaining - 1, SPONSOR_DELAY);
                } else {
                    service.complete(callback, result.unwrap_or_else(|| json!({})));
                }
            });
    }
}

#[derive(Default)]
struct Work {
    worker: Option<Worker>,
    runtime: Option<Runtime>,
    retries: Bounded<i64>,
    policy: youtube_policy::Resolver,
}

impl Work {
    fn stop(&mut self, service: &Service) {
        service.worker_ready.store(false, Release);
        if let Some(worker) = self.worker.take() {
            worker.retire();
        }
    }

    fn ready(
        &mut self,
        service: &Service,
        token: Option<&Cancel>,
        warm: bool,
    ) -> io::Result<&mut Worker> {
        if service.cancelled(token) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self.worker.as_mut().is_some_and(Worker::alive) {
            return Ok(self.worker.as_mut().unwrap());
        }
        self.stop(service);
        let start = elapsed_ms();
        if self.runtime.is_none() {
            self.runtime = service.platform.runtime();
        }
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| io::Error::other("runtime unavailable"))?;
        if service.cancelled(token) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let prepared = elapsed_ms();
        let mut worker = Worker::launch(runtime)?;
        let launched = elapsed_ms();
        let scope = Scope {
            deadline: Instant::now() + STARTUP_LIMIT,
            wake: &service.wake,
            cancelled: &|| service.cancelled(token),
        };
        if let Err(error) = worker.ready(&scope) {
            worker.retire();
            return Err(error);
        }
        self.worker = Some(worker);
        service.worker_ready.store(true, Release);
        let phase = if warm { "warm" } else { "demand" };
        info(format_args!(
            "startup={phase} runtime_ms={} launch_ms={} python_ms={}",
            prepared - start,
            launched - prepared,
            elapsed_ms() - launched
        ));
        Ok(self.worker.as_mut().unwrap())
    }

    fn request(
        &mut self,
        service: &Service,
        request: &Value,
        purpose: &str,
        submitted: i64,
        token: Option<&Cancel>,
        quality: Option<String>,
    ) -> Option<Value> {
        if service.cancelled(token) {
            return None;
        }
        let start = elapsed_ms();
        let queue_ms = start - submitted;
        if let Err(error) = self.ready(service, token, false) {
            return if service.cancelled(token) {
                None
            } else {
                Some(exchange_failure(
                    purpose, queue_ms, start, "startup", &error,
                ))
            };
        }
        let exchange_start = elapsed_ms();
        let scope = Scope {
            deadline: Instant::now() + REQUEST_LIMIT,
            wake: &service.wake,
            cancelled: &|| service.cancelled(token),
        };
        let worker = self.worker.as_mut().unwrap();
        let mut wire_error = None;
        let mut exchange = |command: &Value| {
            if wire_error.is_some() {
                return Err("worker exchange failed".to_owned());
            }
            worker.exchange(command, &scope).map_err(|error| {
                wire_error = Some(error);
                "worker exchange failed".to_owned()
            })
        };
        let response = match str_at(request, "op") {
            "resolve" | "tracks" => self.policy.resolve(request, &mut exchange),
            _ => exchange(request),
        };
        if let Some(error) = wire_error {
            self.stop(service);
            return if service.cancelled(token) {
                None
            } else {
                Some(exchange_failure(
                    purpose, queue_ms, start, "exchange", &error,
                ))
            };
        }
        if service.cancelled(token) {
            return None;
        }
        if let Err(error) = scope.check() {
            if service.cancelled(token) {
                return None;
            }
            self.stop(service);
            return Some(exchange_failure(
                purpose, queue_ms, start, "exchange", &error,
            ));
        }
        let Ok(mut result) = response else {
            return Some(stopped());
        };
        let timing = result
            .as_object_mut()
            .and_then(|result| result.remove("_timing"));
        if let Some(key) = quality {
            self.note_full(key, &result, timing.as_ref());
        }
        if purpose != "sponsor" || !bool_at(&result, "segmentsPending") {
            info(format_args!(
                "request={purpose} source=worker queue_ms={queue_ms} ready_ms={} exchange_ms={} ok={}{}",
                exchange_start - start,
                elapsed_ms() - exchange_start,
                result.get("error").is_none(),
                PhaseTimings(timing.as_ref())
            ));
        }
        Some(result)
    }

    fn cooling_down(&mut self, key: &str) -> bool {
        if self
            .retries
            .get(key)
            .is_some_and(|&retry| elapsed_ms() < retry)
        {
            return true;
        }
        self.retries.remove(key);
        false
    }

    fn note_full(&mut self, key: String, result: &Value, timing: Option<&Value>) {
        let checked = timing.is_some_and(|timing| timing.get("full").is_some());
        if timing.is_some_and(|timing| timing["fullOutcome"] == "inventory-limited")
            && result["qualityDowngrade"] == "inventory-limited"
            && !cache::degraded_quality(result)
        {
            // Only a completed inventory without evidence of better video
            // justifies skipping full extraction for this item and policy.
            self.retries
                .insert(key, elapsed_ms() + cache::INVENTORY_FRESH_MS, false);
        } else if checked
            || !str_at(result, "qualityNotice").is_empty()
            || (result.get("error").is_none() && str_at(result, "qualityDowngrade").is_empty())
        {
            self.retries.remove(&key);
        }
    }
}

fn elapsed_ms() -> i64 {
    // Android elapsedRealtime includes sleep. Use the same clock for TTLs and
    // admission; the scheduled worker deadlines and delayed polls use uptime.
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) };
    time.tv_sec as i64 * 1000 + time.tv_nsec as i64 / 1_000_000
}

fn str_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}
fn bool_at(value: &Value, key: &str) -> bool {
    value[key]
        .as_bool()
        .unwrap_or_else(|| str_at(value, key).eq_ignore_ascii_case("true"))
}
fn f64_at(value: &Value, key: &str) -> Option<f64> {
    value[key]
        .as_f64()
        .or_else(|| str_at(value, key).parse().ok())
}
fn integer(value: &Value, key: &str) -> Option<i64> {
    value[key]
        .as_i64()
        .or_else(|| f64_at(value, key).map(|n| n as i64))
}
fn i64_at(value: &Value, key: &str) -> i64 {
    integer(value, key).unwrap_or(0)
}
fn invalid(message: &str) -> Value {
    json!({ "error": message })
}
fn failure(kind: &str, message: impl serde::Serialize) -> Value {
    json!({ "errorKind": kind, "error": message })
}
fn stopped() -> Value {
    invalid("The packaged YouTube resolver stopped unexpectedly.")
}

fn exchange_failure(
    purpose: &str,
    queue_ms: i64,
    start: i64,
    phase: &str,
    error: &io::Error,
) -> Value {
    let timeout = error.kind() == io::ErrorKind::TimedOut;
    warn(format_args!(
        "request={purpose} source=worker queue_ms={queue_ms} phase={phase} timeout={timeout} failed_ms={}",
        elapsed_ms() - start
    ));
    if timeout {
        failure("timeout", "The YouTube metadata request timed out.")
    } else {
        stopped()
    }
}

fn info(message: fmt::Arguments<'_>) {
    log(4, message);
}
fn warn(message: fmt::Arguments<'_>) {
    log(5, message);
}

#[cfg(target_os = "android")]
fn log(priority: i32, message: fmt::Arguments<'_>) {
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(
            priority: i32,
            tag: *const libc::c_char,
            text: *const libc::c_char,
        ) -> i32;
    }
    if let Ok(message) = std::ffi::CString::new(message.to_string()) {
        unsafe {
            __android_log_write(priority, c"LineUpResolver".as_ptr(), message.as_ptr());
        }
    }
}

#[cfg(not(target_os = "android"))]
fn log(_: i32, _: fmt::Arguments<'_>) {}

struct PhaseTimings<'a>(Option<&'a Value>);
impl fmt::Display for PhaseTimings<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(timing) = self.0 else {
            return Ok(());
        };
        let ms = |key: &str| timing[key].as_i64().unwrap_or(-1);
        macro_rules! phase {
            ($name:literal) => {
                write!(out, " {phase}_ms={} {phase}_extract_ms={} {phase}_head_ms={} head_{phase}={}/{} {phase}_outcome={}",
                    ms($name), ms(concat!($name, "ExtractMs")), ms(concat!($name, "HeadMs")),
                    i64_at(timing, concat!($name, "VideoHead")), i64_at(timing, concat!($name, "AudioHead")),
                    token(str_at(timing, concat!($name, "Outcome"))), phase = $name)?;
                // The first candidate can return 403 even when a later track succeeded.
                if i64_at(timing, concat!($name, "VideoHeadCount")) > 1
                    || i64_at(timing, concat!($name, "AudioHeadCount")) > 1
                {
                    write!(out, " head_{}_last={}/{}", $name,
                        i64_at(timing, concat!($name, "VideoHeadLast")),
                        i64_at(timing, concat!($name, "AudioHeadLast")))?;
                }
                if let Some(status @ 100..=599) = timing[concat!($name, "ExtractStatus")].as_i64() {
                    write!(out, " {}_extract_status={status}", $name)?;
                }
                let warning = token(str_at(timing, concat!($name, "ExtractWarning")));
                if warning != "-" {
                    write!(out, " {}_extract_warning={warning}", $name)?;
                }
            };
        }
        phase!("fast");
        phase!("fresh");
        phase!("full");
        phase!("recovery");
        if let Some(redirects) = timing["maxRedirects"].as_u64().filter(|n| *n > 0) {
            write!(out, " max_redirects={redirects}")?;
        }
        write!(
            out,
            " playlist_ms={} preview_ms={} fast_availability={} full_solver_runs={} profile={} audio_profile={} fallback={} worker_ms={}",
            ms("playlist"),
            ms("preview"),
            token(str_at(timing, "fastAvailability")),
            ms("fullSolverRuns"),
            token(str_at(timing, "selectedProfile")),
            token(str_at(timing, "selectedAudioProfile")),
            token(str_at(timing, "fallback")),
            ms("total")
        )
    }
}

fn token(value: &str) -> &str {
    match value {
        "avc"
        | "vp9"
        | "hevc"
        | "av1"
        | "fast"
        | "fresh"
        | "full"
        | "recovery"
        | "ok"
        | "selected"
        | "quality"
        | "public"
        | "unlisted"
        | "unknown"
        | "refresh"
        | "no-streams"
        | "sdr-unavailable"
        | "partial-result"
        | "reduced-formats"
        | "access"
        | "verification"
        | "restricted"
        | "rate"
        | "http-rejected"
        | "temporary"
        | "client-sign-in"
        | "format-drm"
        | "drm-only"
        | "age-gated"
        | "solver"
        | "stream-rejected"
        | "unavailable"
        | "timeout"
        | "network"
        | "metadata"
        | "rejected"
        | "offline"
        | "cooldown"
        | "audio-track-unavailable"
        | "inventory-limited"
        | "limited"
        | "full-timeout"
        | "full-solver"
        | "full-network"
        | "full-unavailable"
        | "runtime-unavailable" => value,
        _ => "-",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weaker_inventory_with_quality_evidence_does_not_set_a_full_extraction_cooldown() {
        let mut work = Work::default();
        let timing = json!({"full":10,"fullOutcome":"inventory-limited"});
        let mut result = json!({"qualityDowngrade":"inventory-limited"});
        work.note_full("video".into(), &result, Some(&timing));
        assert!(work.cooling_down("video"));

        result["qualityNotice"] = "limited".into();
        work.note_full("video".into(), &result, Some(&timing));
        assert!(!work.cooling_down("video"));
    }

    #[test]
    fn timing_separates_extraction_denial_from_media_failure_without_logging_worker_text() {
        let timing = json!({
            "fastOutcome":"rate", "fastExtractStatus":429, "fastExtractWarning":"client-sign-in",
            "fullOutcome":"selected", "fullVideoHead":403, "fullVideoHeadLast":200, "fullVideoHeadCount":2,
            "fullExtractWarning":"https://example.test/secret", "freshExtractStatus":123456,
            "maxRedirects":3,
        });
        let log = PhaseTimings(Some(&timing)).to_string();
        assert!(log.contains(
            "fast_outcome=rate fast_extract_status=429 fast_extract_warning=client-sign-in"
        ));
        assert!(log.contains("head_full=403/0 full_outcome=selected head_full_last=200/0"));
        assert!(log.contains(" max_redirects=3 "));
        assert!(!log.contains("secret") && !log.contains("123456"));
    }
}

fn failure_code(kind: &str) -> &'static str {
    match kind {
        "access" | "rejected" => "stream_access",
        "network" => "stream_network",
        "timeout" => "resolver_timeout",
        "unavailable" | "sdr-unavailable" => "source_unavailable",
        "offline" => "offline",
        "audio-track-unavailable" => "audio_track_unavailable",
        _ => "resolve_failed",
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Resolver_nativeOpen(
    mut env: JNIEnv,
    object: JObject,
    directory: JString,
) -> jlong {
    let Ok(directory) = env.get_string(&directory) else {
        return 0;
    };
    let directory: String = directory.into();
    let Ok(vm) = env.get_java_vm() else {
        return 0;
    };
    let Ok(object) = env.new_global_ref(object) else {
        return 0;
    };
    let Ok(service) = Service::open(Platform { vm, object }, directory.into()) else {
        return 0;
    };
    Arc::into_raw(service) as jlong
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Resolver_nativeSubmit(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    id: jlong,
    command: JString,
) {
    // The Java adapter invokes submit/cancel/close only from the service's UI thread.
    let service = unsafe { &*(handle as *const Service) };
    if let Ok(command) = env.get_string(&command) {
        let text: std::borrow::Cow<'_, str> = (&command).into();
        if let Ok(command) = serde_json::from_str(&text) {
            service.submit(id, command);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Resolver_nativeCancel(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    id: jlong,
) {
    unsafe { &*(handle as *const Service) }.cancel(id);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Resolver_nativeClose(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) {
    unsafe { Arc::from_raw(handle as *const Service) }.close();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Resolver_nativeFailureCode(
    mut env: JNIEnv,
    _: JClass,
    kind: JString,
) -> jstring {
    let code = match env.get_string(&kind) {
        Ok(kind) => {
            let text: std::borrow::Cow<'_, str> = (&kind).into();
            failure_code(&text)
        }
        Err(_) => failure_code(""),
    };
    env.new_string(code)
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

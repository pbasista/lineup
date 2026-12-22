use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use reqwest::{Client, StatusCode, header};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{ApiError, HttpResult, Snapshots, check_key};
use crate::{
    snapshot::Snapshot,
    source::{PublicDns, video_id},
};

const HOST: &str = "returnyoutubedislikeapi.com";
const MAX_BODY: usize = 4096;
const CACHE_LIMIT: usize = 128;
const IN_FLIGHT_LIMIT: usize = 4;
// Return YouTube Dislike's client quotas apply to outbound requests, not cache hits.
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);
const PER_MINUTE: usize = 100;
const PER_DAY: usize = 10_000;

static CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .dns_resolver(Arc::new(PublicDns(HOST)))
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(3))
        .user_agent(concat!("LineUp/", env!("CARGO_PKG_VERSION")))
        .build()
});
static CACHE: Mutex<Cache> = Mutex::new(Cache::new());

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counts {
    likes: Option<u64>,
    dislikes: u64,
}

impl Counts {
    fn response(self) -> Value {
        match self.likes {
            Some(likes) => json!({"ok": true, "likes": likes, "dislikes": self.dislikes}),
            None => json!({"ok": true, "dislikes": self.dislikes}),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    NoData,
    Unreachable,
    Unavailable,
    RateLimited(Duration),
    Busy,
}

type Outcome = Result<Counts, Failure>;
type Pending = watch::Receiver<Option<Outcome>>;

impl Failure {
    fn api(self) -> ApiError {
        let (code, message) = match self {
            Self::NoData => (
                StatusCode::NOT_FOUND,
                "No dislike estimate is available for this video",
            ),
            Self::Unreachable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not reach Return YouTube Dislike. Check LineUp’s internet connection and try again.",
            ),
            Self::Unavailable => (
                StatusCode::BAD_GATEWAY,
                "Return YouTube Dislike could not provide ratings. Try again later.",
            ),
            Self::RateLimited(_) => (
                StatusCode::TOO_MANY_REQUESTS,
                "Ratings lookups are temporarily rate-limited. Try again later.",
            ),
            Self::Busy => (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many ratings lookups are already running. Try again shortly.",
            ),
        };
        ApiError::new(code, message)
    }
}

struct Cached {
    id: Arc<str>,
    expires: Instant,
    outcome: Outcome,
}

struct Cache {
    entries: VecDeque<Cached>,
    pending: BTreeMap<Arc<str>, Pending>,
    started: VecDeque<Instant>,
    blocked_until: Option<Instant>,
}

enum Lookup {
    Ready(Outcome),
    Wait(Pending),
    Start {
        id: Arc<str>,
        pending: Pending,
        publish: watch::Sender<Option<Outcome>>,
    },
}

impl Cache {
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            pending: BTreeMap::new(),
            started: VecDeque::new(),
            blocked_until: None,
        }
    }

    fn take_quota(&mut self, now: Instant) -> Result<(), Failure> {
        while self
            .started
            .front()
            .is_some_and(|at| now.duration_since(*at) >= DAY)
        {
            self.started.pop_front();
        }
        if self.started.len() == PER_DAY {
            return Err(Failure::RateLimited(
                DAY - now.duration_since(self.started[0]),
            ));
        }
        if self.started.len() >= PER_MINUTE {
            let elapsed = now.duration_since(self.started[self.started.len() - PER_MINUTE]);
            if elapsed < MINUTE {
                return Err(Failure::RateLimited(MINUTE - elapsed));
            }
        }
        self.started.push_back(now);
        Ok(())
    }

    fn lookup(&mut self, id: &str, now: Instant) -> Result<Lookup, Failure> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|cached| cached.id.as_ref() == id)
        {
            let cached = &self.entries[index];
            if cached.expires > now {
                return Ok(Lookup::Ready(cached.outcome));
            }
            self.entries.remove(index);
        }
        if let Some(pending) = self.pending.get(id) {
            return Ok(Lookup::Wait(pending.clone()));
        }
        if let Some(until) = self.blocked_until
            && until > now
        {
            return Err(Failure::RateLimited(until - now));
        }
        if self.pending.len() >= IN_FLIGHT_LIMIT {
            return Err(Failure::Busy);
        }
        self.take_quota(now)?;
        let id = Arc::<str>::from(id);
        let (publish, pending) = watch::channel(None);
        self.pending.insert(id.clone(), pending.clone());
        Ok(Lookup::Start {
            id,
            pending,
            publish,
        })
    }

    fn finish(&mut self, id: Arc<str>, now: Instant, outcome: Outcome) {
        self.pending.remove(id.as_ref());
        let ttl = match outcome {
            Ok(_) => Duration::from_secs(600),
            Err(Failure::NoData) => MINUTE,
            Err(Failure::RateLimited(delay)) => {
                self.blocked_until = self.blocked_until.max(Some(now + delay));
                return;
            }
            Err(_) => Duration::from_secs(15),
        };
        self.entries.retain(|cached| cached.expires > now);
        if self.entries.len() == CACHE_LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back(Cached {
            id,
            expires: now + ttl,
            outcome,
        });
    }
}

fn current_id<'a>(snapshot: &'a Snapshot, key: &str) -> HttpResult<&'a str> {
    check_key(key)?;
    if snapshot["current"].as_str() != Some(key) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "Choose the current queue entry for ratings",
        ));
    }
    snapshot
        .queue()
        .as_array()
        .and_then(|queue| queue.iter().find(|item| item["key"].as_str() == Some(key)))
        .filter(|item| crate::library::youtube(item))
        .and_then(|item| item["id"].as_str())
        .filter(|id| video_id(id))
        .ok_or_else(|| ApiError::bad("Ratings are only available for the current YouTube video"))
}

pub(super) async fn lookup(snapshots: &Snapshots, key: &str) -> HttpResult<Value> {
    let lookup = {
        let snapshot = snapshots.borrow().clone();
        let id = current_id(&snapshot, key)?;
        CACHE
            .lock()
            .unwrap()
            .lookup(id, Instant::now())
            .map_err(Failure::api)?
    };
    let mut pending = match lookup {
        Lookup::Ready(outcome) => return outcome.map(Counts::response).map_err(Failure::api),
        Lookup::Wait(pending) => pending,
        Lookup::Start {
            id,
            pending,
            publish,
        } => {
            // A disconnected controller must not cancel a shared fetch or spend quota again.
            tokio::spawn(async move {
                let outcome = fetch(&id).await;
                CACHE.lock().unwrap().finish(id, Instant::now(), outcome);
                publish.send_replace(Some(outcome));
            });
            pending
        }
    };
    let outcome = pending
        .wait_for(Option::is_some)
        .await
        .map_err(|_| Failure::Unavailable.api())?;
    (*outcome)
        .unwrap()
        .map(Counts::response)
        .map_err(Failure::api)
}

#[derive(Deserialize)]
struct Votes<'a> {
    id: &'a str,
    dislikes: u64,
    #[serde(default, deserialize_with = "supplied_count")]
    likes: Option<u64>,
    #[serde(default)]
    deleted: bool,
}

fn supplied_count<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(value).map(Some)
}

fn decode(id: &str, body: &[u8]) -> Outcome {
    if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Failure::Unavailable);
    }
    let votes: Votes<'_> = serde_json::from_slice(body).map_err(|_| Failure::Unavailable)?;
    if votes.id != id {
        return Err(Failure::Unavailable);
    }
    if votes.deleted {
        return Err(Failure::NoData);
    }
    Ok(Counts {
        likes: votes.likes,
        dislikes: votes.dislikes,
    })
}

async fn fetch(id: &str) -> Outcome {
    let mut response = CLIENT
        .as_ref()
        .map_err(|_| Failure::Unavailable)?
        .get("https://returnyoutubedislikeapi.com/votes")
        .query(&[("videoId", id)])
        .send()
        .await
        .map_err(|_| Failure::Unreachable)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND | StatusCode::GONE => return Err(Failure::NoData),
        StatusCode::TOO_MANY_REQUESTS => {
            let seconds = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|header| header.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap_or(MINUTE.as_secs())
                .clamp(MINUTE.as_secs(), DAY.as_secs());
            return Err(Failure::RateLimited(Duration::from_secs(seconds)));
        }
        _ => return Err(Failure::Unavailable),
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY as u64)
    {
        return Err(Failure::Unavailable);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Unreachable)? {
        if chunk.len() > MAX_BODY - body.len() {
            return Err(Failure::Unavailable);
        }
        body.extend_from_slice(&chunk);
    }
    decode(id, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "kxOuG8jMIgI";
    const OTHER_ID: &str = "dQw4w9WgXcQ";

    #[test]
    fn only_a_current_remote_queue_entry_can_supply_the_outbound_id() {
        let mut snapshot = json!({
            "current": "playing",
            "queue": [{"key":"playing", "id":ID}, {"key":"queued", "id":OTHER_ID}],
            "playlists": [{"items":[{"key":"saved", "id":OTHER_ID}]}]
        });
        let current = Snapshot::from_json(snapshot.clone());
        assert_eq!(current_id(&current, "playing").ok(), Some(ID));
        for key in ["queued", "saved", ID, "invalid/id"] {
            assert!(current_id(&current, key).is_err());
        }
        snapshot["queue"][0]["local"] = json!(true);
        assert!(current_id(&Snapshot::from_json(snapshot.clone()), "playing").is_err());
        snapshot["queue"][0] = json!({"key":"playing", "id":"bad&videoId=other"});
        assert!(current_id(&Snapshot::from_json(snapshot.clone()), "playing").is_err());
        snapshot["current"] = json!("saved");
        assert!(current_id(&Snapshot::from_json(snapshot), "saved").is_err());
    }

    #[test]
    fn provider_counts_are_exact_or_unavailable() {
        let real_shape = br#"{"id":"kxOuG8jMIgI","dateCreated":"2021-12-20T12:25:54.418014Z","likes":27326,"dislikes":498153,"rating":1.212014408444885,"viewCount":3149885,"deleted":false}"#;
        assert_eq!(
            decode(ID, real_shape).map(Counts::response),
            Ok(json!({"ok":true,"likes":27326,"dislikes":498153}))
        );
        assert_eq!(
            decode(ID, br#"{"id":"kxOuG8jMIgI","dislikes":0}"#).map(Counts::response),
            Ok(json!({"ok":true,"dislikes":0}))
        );
        assert_eq!(
            decode(ID, br#"{"id":"kxOuG8jMIgI","dislikes":0,"deleted":true}"#),
            Err(Failure::NoData)
        );
        for invalid in [
            r#"{"id":"dQw4w9WgXcQ","dislikes":1}"#,
            r#"{"dislikes":1}"#,
            r#"{"id":"kxOuG8jMIgI","likes":2}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":null}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":-1}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":"1"}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":1.0}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":1,"dislikes":2}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":1,"likes":-1}"#,
            r#"{"id":"kxOuG8jMIgI","dislikes":1,"likes":null}"#,
            r#"["kxOuG8jMIgI",1,2,false]"#,
        ] {
            assert_eq!(
                decode(ID, invalid.as_bytes()),
                Err(Failure::Unavailable),
                "{invalid}"
            );
        }
    }

    #[test]
    fn concurrent_callers_share_the_result_and_only_fresh_results_are_reused() {
        let mut cache = Cache::new();
        let now = Instant::now();
        let Ok(Lookup::Start {
            id,
            pending,
            publish,
        }) = cache.lookup(ID, now)
        else {
            panic!("first lookup must start")
        };
        let Ok(Lookup::Wait(second)) = cache.lookup(ID, now) else {
            panic!("second lookup must join the first")
        };
        drop(pending);
        let outcome = Ok(Counts {
            likes: None,
            dislikes: 8,
        });
        cache.finish(id, now, outcome);
        publish.send_replace(Some(outcome));
        assert_eq!(*second.borrow(), Some(outcome));
        assert!(matches!(cache.lookup(ID, now), Ok(Lookup::Ready(hit)) if hit == outcome));
        assert!(matches!(
            cache.lookup(ID, now + Duration::from_secs(601)),
            Ok(Lookup::Start { .. })
        ));
    }

    #[test]
    fn provider_backoff_does_not_hide_cached_estimates_or_start_other_lookups() {
        let mut cache = Cache::new();
        let now = Instant::now();
        let outcome = Ok(Counts {
            likes: Some(12),
            dislikes: 8,
        });
        cache.finish(Arc::from(ID), now, outcome);
        cache.finish(Arc::from(OTHER_ID), now, Err(Failure::RateLimited(MINUTE)));
        assert!(matches!(cache.lookup(ID, now), Ok(Lookup::Ready(hit)) if hit == outcome));
        assert!(matches!(
            cache.lookup(OTHER_ID, now),
            Err(Failure::RateLimited(_))
        ));
        assert!(matches!(
            cache.lookup("abcdefghijk", now),
            Err(Failure::RateLimited(_))
        ));
        assert!(matches!(
            cache.lookup(OTHER_ID, now + MINUTE),
            Ok(Lookup::Start { .. })
        ));
    }

    #[test]
    fn quotas_are_rolling_and_reopen_when_the_oldest_request_expires() {
        let now = Instant::now();
        let mut minute = Cache::new();
        for _ in 0..PER_MINUTE {
            assert!(minute.take_quota(now).is_ok());
        }
        assert_eq!(
            minute.take_quota(now + MINUTE - Duration::from_secs(1)),
            Err(Failure::RateLimited(Duration::from_secs(1)))
        );
        assert!(minute.take_quota(now + MINUTE).is_ok());

        let mut day = Cache::new();
        for i in 0..PER_DAY as u64 {
            assert!(day.take_quota(now + Duration::from_secs(i * 8)).is_ok());
        }
        assert_eq!(
            day.take_quota(now + DAY - Duration::from_secs(1)),
            Err(Failure::RateLimited(Duration::from_secs(1)))
        );
        assert!(day.take_quota(now + DAY).is_ok());
    }
}

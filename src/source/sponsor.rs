use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::{network::PublicDns, video_id};

const MAX_BODY: usize = 512 * 1024;
const MAX_SEGMENTS: usize = 1024;
const TIMING_TOLERANCE: f64 = 1.0;
const CATEGORIES: &[&str] = &[
    "sponsor",
    "intro",
    "outro",
    "selfpromo",
    "interaction",
    "filler",
    "preview",
    "music_offtopic",
    "hook",
];
static CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(PublicDns("sponsor.ajay.app")))
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .user_agent(concat!("LineUp/", env!("CARGO_PKG_VERSION")))
        .build()
});
static SLOTS: Semaphore = Semaphore::const_new(2);

pub(crate) struct SponsorSegment {
    start: f64,
    end: f64,
    video_duration: f64,
    pub category: &'static str,
}

impl SponsorSegment {
    #[cfg(test)]
    pub(crate) fn new(start: f64, end: f64, category: &'static str) -> Self {
        Self {
            start,
            end,
            category,
            video_duration: 0.,
        }
    }

    pub fn bounds(&self, duration: f64) -> Option<(f64, f64)> {
        (self.start < duration
            && self.end <= duration + TIMING_TOLERANCE
            && (self.video_duration == 0.
                || (self.video_duration - duration).abs() <= TIMING_TOLERANCE))
            .then(|| (self.start, self.end.min(duration)))
    }
}

pub(super) async fn segments(id: &str) -> Result<Vec<SponsorSegment>> {
    ensure!(video_id(id), "Invalid YouTube video ID");
    let _slot = SLOTS.try_acquire().context("SponsorBlock is busy")?;
    let client = CLIENT.as_ref().context("Set up SponsorBlock client")?;
    let prefix = hash_prefix(id);
    let categories_json = serde_json::to_string(CATEGORIES)?;
    let mut response = client
        .get(format!(
            "https://sponsor.ajay.app/api/skipSegments/{prefix}"
        ))
        .query(&[
            ("categories", categories_json.as_str()),
            ("actionType", "skip"),
            ("service", "YouTube"),
        ])
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("SponsorBlock is unreachable"))?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    ensure!(
        response.status() == StatusCode::OK,
        "SponsorBlock did not return segments"
    );
    ensure!(
        !response
            .content_length()
            .is_some_and(|len| len > MAX_BODY as u64),
        "SponsorBlock response was too large"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("Could not read SponsorBlock response"))?
    {
        ensure!(
            body.len() + chunk.len() <= MAX_BODY,
            "SponsorBlock response was too large"
        );
        body.extend_from_slice(&chunk);
    }
    let rows = serde_json::from_slice::<Vec<Value>>(&body)
        .map_err(|_| anyhow::anyhow!("Invalid SponsorBlock response"))?;
    Ok(parse_segments(&rows, id))
}

fn hash_prefix(id: &str) -> String {
    let hash = Sha256::digest(id.as_bytes());
    format!("{:02x}{:02x}{:x}", hash[0], hash[1], hash[2] >> 4)
}

fn parse_segments(rows: &[Value], id: &str) -> Vec<SponsorSegment> {
    let mut segments: Vec<_> = rows
        .iter()
        .filter(|row| row["videoID"].as_str() == Some(id))
        .filter_map(|row| row["segments"].as_array())
        .flatten()
        .take(MAX_SEGMENTS)
        .filter_map(|segment| {
            if segment["actionType"] != "skip" {
                return None;
            }
            let category = segment["category"].as_str()?;
            let category = CATEGORIES.iter().copied().find(|&c| c == category)?;
            let video_duration = match &segment["videoDuration"] {
                Value::Null => 0.,
                v => v.as_f64()?,
            };
            let [start, end] = segment["segment"].as_array()?.as_slice() else {
                return None;
            };
            let (start, end) = (start.as_f64()?, end.as_f64()?);
            (start >= 0. && start < end && video_duration >= 0.).then_some(SponsorSegment {
                start,
                end,
                video_duration,
                category,
            })
        })
        .collect();
    segments.sort_unstable_by(|a, b| {
        a.start
            .total_cmp(&b.start)
            .then_with(|| b.end.total_cmp(&a.end))
            .then_with(|| a.category.cmp(b.category))
    });
    segments
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn prefix_uses_only_five_hex_characters() {
        assert_eq!(hash_prefix("abcdefghijk"), "ca2f2");
    }

    #[test]
    fn keeps_overlapping_skip_categories_for_the_exact_video() {
        let s = |start, end, category, action, duration| {
            json!({"segment":[start,end],"category":category,
            "actionType":action,"videoDuration":duration})
        };
        let rows = [
            json!({"videoID":"lmnopqrstuv", "segments":[s(0.0,100.0,"intro","skip",100)]}),
            json!({"videoID":"abcdefghijk", "segments":[s(4.0,14.0,"sponsor","skip",100),
                s(0.0,5.0,"intro","skip",0), s(0.0,2.0,"hook","skip",100),
                s(90.0,100.5,"outro","skip",100), s(20.0,30.0,"sponsor","skip",85),
                s(30.0,40.0,"filler","skip",100), s(35.0,45.0,"music_offtopic","skip",100),
                s(40.0,50.0,"sponsor","mute",100), s(-1.0,1.0,"sponsor","skip",100),
                s(60.0,59.0,"sponsor","skip",100), s(82.0,102.0,"sponsor","skip",100),
                s(4.0,14.0,"chapter","skip",100), s(30.0,40.0,"filler","skip",-1)]}),
        ];
        let visible: Vec<_> = parse_segments(&rows, "abcdefghijk")
            .iter()
            .filter_map(|s| Some((s.bounds(100.)?, s.category)))
            .collect();
        assert_eq!(
            visible,
            [
                ((0., 5.), "intro"),
                ((0., 2.), "hook"),
                ((4., 14.), "sponsor"),
                ((30., 40.), "filler"),
                ((35., 45.), "music_offtopic"),
                ((90., 100.), "outro"),
            ]
        );
    }

    #[test]
    fn revalidates_original_bounds_against_the_current_duration() {
        let rows = [json!({"videoID":"abcdefghijk", "segments":[{
            "segment":[90.,100.5],"category":"outro","actionType":"skip","videoDuration":100.
        }]})];
        let parsed = parse_segments(&rows, "abcdefghijk");
        assert_eq!(parsed[0].bounds(100.), Some((90., 100.)));
        assert_eq!(parsed[0].bounds(100.75), Some((90., 100.5)));
        assert_eq!(parsed[0].bounds(99.), None);
        assert_eq!(parsed[0].bounds(102.), None);
    }
}

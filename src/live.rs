//! Direct camera and broadcast sources. Only saved library entries contain the
//! endpoint; never send it (or a derived password hash) to a controller.
mod discovery;
mod htsp;
mod jpeg;
mod onvif;
mod relay;
mod setup;
pub(crate) mod still;
mod stream;

use std::{
    path::{Component, Path},
    sync::LazyLock,
};

use anyhow::Result;
use serde_json::Value;

use crate::library;
pub(crate) use relay::Relay;
pub(crate) use setup::{discover_cameras, load_snapshot_links, saved_cameras};
pub(crate) use stream::{
    DEFAULT_STILL_SECONDS, item, parse, profiles, still_seconds, title, validate_still_seconds,
};

pub(crate) async fn inspect_camera(
    host: &str,
    user: &str,
    password: &str,
    max_height: u64,
) -> Result<Value> {
    setup::inspect_camera(host, user, password, max_height, max_pixels()).await
}

pub(crate) async fn open(item: &Value) -> Result<(String, Option<Relay>)> {
    let (url, ip) = stream::connect(library::text(item, "stream_url")).await?;
    if url.scheme() == "rtsp" {
        return Ok((url.into(), None));
    }
    let (endpoint, relay, _) = relay::start(url, ip, false).await?;
    Ok((endpoint, Some(relay)))
}

pub(crate) async fn start_public_hls(
    root: url::Url,
    client: reqwest::Client,
    headers: reqwest::header::HeaderMap,
    allowed: fn(&url::Url) -> bool,
) -> Result<(String, Relay)> {
    anyhow::ensure!(allowed(&root), "Invalid stream address");
    let (endpoint, relay, _) =
        relay::start_relay(root, client, headers, false, Some(allowed)).await?;
    Ok((endpoint, relay))
}

// A 4K HEVC reference frame alone can require 24 MiB. A full reference set,
// worker frames and display surfaces can exhaust a small appliance before
// runtime frame-drop monitoring gets its first sample.
pub(crate) fn max_pixels() -> u64 {
    static LIMIT: LazyLock<u64> = LazyLock::new(|| {
        let ram = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
            s.lines()
                .find(|line| line.starts_with("MemTotal:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        });
        let group = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|s| {
                let path = s.lines().find_map(|line| line.strip_prefix("0::/"))?;
                cgroup_limit(Path::new("/sys/fs/cgroup"), Path::new(path))
            });
        pixel_limit(ram, group)
    });
    *LIMIT
}

fn cgroup_limit(root: &Path, group: &Path) -> Option<u64> {
    if !group
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    // cgroup v2 applies memory.max hierarchically. A child configured as
    // "max" is still subject to the lowest numeric limit above it.
    root.join(group)
        .ancestors()
        .take_while(|path| path.starts_with(root))
        .filter_map(|path| {
            std::fs::read_to_string(path.join("memory.max"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        })
        .min()
}

fn pixel_limit(ram: Option<u64>, group: Option<u64>) -> u64 {
    if ram.is_some_and(|v| v <= 1024 * 1024 * 1024) || group.is_some_and(|v| v <= 512 * 1024 * 1024)
    {
        2048 * 1088
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn still_intervals_require_whole_seconds_within_inclusive_bounds() {
        for n in [5, 15, 300] {
            assert!(validate_still_seconds(n).is_ok());
            assert_eq!(still_seconds(&json!({"still_seconds":n})), n);
        }
        for n in [0, 4, 301, u64::MAX] {
            assert!(validate_still_seconds(n).is_err());
            assert_eq!(still_seconds(&json!({"still_seconds":n})), 15);
        }
        for invalid in [Value::Null, json!(-5), json!(10.5), json!("10")] {
            assert_eq!(still_seconds(&json!({"still_seconds":invalid})), 15);
        }
        assert_eq!(still_seconds(&json!({})), 15);
    }

    #[test]
    fn separate_direct_links_from_youtube_and_unsafe_sources() {
        for link in [
            "https://youtu.be/abcd1234ABC",
            "https://bad.youtube.com/private",
            "file:///etc/hosts",
            "lavfi://testsrc",
        ] {
            assert!(parse(link).unwrap().is_none());
        }
        for link in [
            "http://127.1/x",
            "https://[::ffff:127.0.0.1]/x",
            "rtsp://localhost:554/a",
            "rtsp://0x7f000001/a",
            "http://169.254.169.254/",
            "http://0.0.0.0/feed",
            "https://youtube.com@camera.lan/",
            "htsp://camera.lan/channel/0",
            "rtsp://host/\nfoo",
            "https://host:0/feed",
        ] {
            assert!(parse(link).is_err(), "{link}");
        }
        for link in [
            "http://192.168.11.5:8080/v?x=1",
            "https://feed.example/cam.m3u8",
            "rtsp://[fdab::1]:554/live/main",
            "htsp://tv.lan:9982/channel/123",
        ] {
            assert!(parse(link).unwrap().is_some(), "{link}");
        }
    }

    #[test]
    fn inherited_cgroup_memory_limit_caps_decoding() {
        let root = tempfile::tempdir().unwrap();
        let group = Path::new("service.slice/lineup");
        std::fs::create_dir_all(root.path().join(group)).unwrap();
        std::fs::write(root.path().join(group).join("memory.max"), "max\n").unwrap();
        std::fs::write(root.path().join("service.slice/memory.max"), "536870912\n").unwrap();
        let limit = cgroup_limit(root.path(), group);
        assert_eq!(limit, Some(512 * 1024 * 1024));
        assert_eq!(
            pixel_limit(Some(4 * 1024 * 1024 * 1024), limit),
            2048 * 1088
        );
    }

    #[test]
    fn bound_4k_before_low_memory_decode_without_excluding_hd() {
        let mib = 1024 * 1024;
        for cap in [
            pixel_limit(Some(880 * mib), None),
            pixel_limit(Some(4096 * mib), Some(440 * mib)),
        ] {
            assert!((1920 * 1088..3840 * 2160).contains(&cap));
        }
        assert_eq!(pixel_limit(Some(4096 * mib), None), 0);
    }
}

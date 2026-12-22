//! Direct camera and broadcast sources. Only saved library entries contain the
//! endpoint; never send it (or a derived password hash) to a controller.
mod discovery;
mod htsp;
mod onvif;
mod relay;
mod setup;
pub(crate) mod still;

use std::{
    net::IpAddr,
    path::{Component, Path},
    sync::LazyLock,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::time::timeout;
use url::{Host, Url};

use crate::library::{key, text};
pub(crate) use relay::Relay;
pub(crate) use setup::{discover_cameras, inspect_camera, load_snapshot_links, saved_cameras};

pub(crate) const DEFAULT_STILL_SECONDS: u64 = 15;
const MIN_STILL_SECONDS: u64 = 5;
const MAX_STILL_SECONDS: u64 = 300;

pub(crate) fn still_seconds(item: &Value) -> u64 {
    item["still_seconds"]
        .as_u64()
        .filter(|n| (MIN_STILL_SECONDS..=MAX_STILL_SECONDS).contains(n))
        .unwrap_or(DEFAULT_STILL_SECONDS)
}

pub(crate) fn validate_still_seconds(n: u64) -> Result<()> {
    ensure!(
        (MIN_STILL_SECONDS..=MAX_STILL_SECONDS).contains(&n),
        "Still refresh interval must be between {MIN_STILL_SECONDS} and {MAX_STILL_SECONDS} seconds"
    );
    Ok(())
}

fn youtube(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    ["youtube.com", "youtu.be", "youtube-nocookie.com"]
        .iter()
        .any(|base| host == *base || host.strip_suffix(base).is_some_and(|s| s.ends_with('.')))
}

const ADDRESS_ERROR: &str =
    "Use a camera or network stream address, not a local service or reserved address";

fn permitted(ip: IpAddr) -> bool {
    crate::network::allowed_ip(ip, true)
}

/// Separate from the YouTube-only parser: a link in an imported file, a
/// remote-control plugin URI or an extractor redirect must not open a camera.
pub(crate) fn parse(input: &str) -> Result<Option<Url>> {
    let input = input.trim();
    let Some((scheme, rest)) = input.split_once("://") else {
        return Ok(None);
    };
    if !["http", "https", "rtsp", "htsp"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        return Ok(None);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    ensure!(
        !authority.is_empty()
            && input.len() <= 4096
            && !input.contains(['\\', ' '])
            && !input.chars().any(char::is_control),
        "Invalid stream address"
    );
    let url = Url::parse(input).map_err(|_| anyhow::anyhow!("Invalid stream address"))?;
    let host = url
        .host_str()
        .context("A stream needs a hostname or IP address")?;
    if youtube(host) {
        return Ok(None);
    }
    ensure!(
        url.port() != Some(0)
            && url.fragment().is_none()
            && !youtube(&url.username().to_ascii_lowercase())
            && !host.contains('%')
            && authority.matches('@').count() <= 1,
        "Invalid stream address; omit fragments and encode special characters in credentials"
    );
    // RTSP and HTSP use non-special URL schemes: parse their opaque hosts as
    // network hosts too, including shortened/hex IPv4 and mapped IPv6 forms.
    match Host::parse(host).map_err(|_| anyhow::anyhow!("Invalid stream hostname"))? {
        Host::Ipv4(ip) => ensure!(permitted(ip.into()), ADDRESS_ERROR),
        Host::Ipv6(ip) => ensure!(permitted(ip.into()), ADDRESS_ERROR),
        Host::Domain(host) => {
            let name = host.trim_end_matches('.');
            ensure!(
                !name.is_empty() && name != "localhost" && !name.ends_with(".localhost"),
                ADDRESS_ERROR
            );
        }
    }
    if url.scheme() == "htsp" {
        ensure!(
            !authority.contains('@') && url.query().is_none(),
            "Use an HTSP channel link without credentials or query parameters"
        );
        htsp::channel(&url)?;
    }
    Ok(Some(url))
}

pub(crate) fn title(url: &Url, name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(
        name.chars().count() <= 120 && !name.chars().any(char::is_control) && !name.contains("://"),
        "Use a stream name of up to 120 characters, not a URL"
    );
    let mut title = name.to_owned();
    if title.is_empty() {
        title.push_str(&url[url::Position::BeforeHost..url::Position::AfterPort]);
        if url.scheme() == "htsp" {
            title.push_str(&format!(" · Channel {}", htsp::channel(url)?));
        }
    }
    Ok(title)
}

pub(crate) fn item(url: Url, name: &str) -> Result<Value> {
    let title = title(&url, name)?;
    Ok(
        json!({"provider":"live","id":format!("live-{}",key()),"key":key(),"title":title,
        "channel":url.scheme().to_ascii_uppercase(),"duration":0,"start":0,"status":"queued",
        "stream_url":url.as_str()}),
    )
}

async fn resolve(url: &Url) -> Result<IpAddr> {
    let host = url.host_str().unwrap().trim_matches(['[', ']']);
    let ip = match host.parse::<IpAddr>() {
        Ok(ip) => ip,
        Err(_) => {
            let mut addrs = timeout(Duration::from_secs(4), tokio::net::lookup_host((host, 0)))
                .await
                .context("Stream host lookup timed out")?
                .map_err(|_| anyhow::anyhow!("Stream host not found"))?;
            let ip = addrs.next().context("Stream host has no addresses")?.ip();
            ensure!(addrs.all(|s| permitted(s.ip())), ADDRESS_ERROR);
            ip
        }
    };
    ensure!(permitted(ip), ADDRESS_ERROR);
    Ok(ip)
}

async fn camera(address: &str) -> Result<Url> {
    let mut rtsp = parse(address)?
        .filter(|url| url.scheme() == "rtsp")
        .context("Choose a local RTSP camera to find ONVIF profiles")?;
    let ip = resolve(&rtsp).await?;
    ensure!(
        crate::network::allowed_ip(ip, false),
        "ONVIF requires a local network camera"
    );
    rtsp.set_ip_host(ip)
        .map_err(|_| anyhow::anyhow!("Invalid camera address"))?;
    Ok(rtsp)
}

// Only the explicit, private stream editor receives these addresses. Keep the
// user's hostname and credentials; a camera controls only the path and query.
pub(crate) async fn profiles(address: &str) -> Result<Vec<Value>> {
    let rtsp = camera(address).await?;
    let original = Url::parse(address)?;
    let profiles = timeout(Duration::from_secs(8), onvif::profiles(&rtsp))
        .await
        .context("Camera did not respond to ONVIF in time")?;
    let result: Vec<_> = profiles
        .into_iter()
        .filter_map(|p| {
            let endpoint = format!(
                "{}{}",
                &original[..url::Position::BeforePath],
                &p.stream[url::Position::BeforePath..]
            );
            let url = parse(&endpoint).ok()??;
            Some(json!({"width":p.width,"height":p.height,"fps":p.fps,"url":url.as_str()}))
        })
        .collect();
    ensure!(
        !result.is_empty(),
        "No ONVIF media profiles found. Check camera support and viewer permissions."
    );
    Ok(result)
}

pub(crate) async fn open(item: &Value) -> Result<(String, Option<Relay>)> {
    let mut url = parse(text(item, "stream_url"))?.context("Invalid saved stream address")?;
    let ip = resolve(&url).await?;
    // Pin the checked address for this play, not forever. The HTTP relay keeps
    // the original authority for TLS certificates and virtual hosts.
    if matches!(url.scheme(), "rtsp" | "htsp") {
        url.set_ip_host(ip)
            .map_err(|_| anyhow::anyhow!("Invalid camera address"))?;
        if url.scheme() == "rtsp" {
            return Ok((url.into(), None));
        }
        url = Url::parse(&htsp::resolve(&url).await?).context("Invalid HTSP stream address")?;
    }
    let (endpoint, relay) = relay::start(url, ip).await?;
    Ok((endpoint, Some(relay)))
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

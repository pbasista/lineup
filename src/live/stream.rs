//! Direct camera and broadcast sources. Only an explicit stream editor gets
//! the endpoint; never send it (or a derived password hash) in public state.
use std::{net::IpAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::time::timeout;
use url::{Host, Url};

use super::{htsp, library::key, onvif};
use crate::network;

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
    network::allowed_ip(ip, true)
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
    let host = url.host_str().unwrap();
    // Use the canonical spelling already validated by parse(), not the opaque
    // spelling that RTSP/HTSP URLs can otherwise pass on to the OS resolver.
    let ip = match Host::parse(host).map_err(|_| anyhow::anyhow!("Invalid stream hostname"))? {
        Host::Ipv4(ip) => ip.into(),
        Host::Ipv6(ip) => ip.into(),
        Host::Domain(host) => {
            let mut addrs = timeout(
                Duration::from_secs(4),
                tokio::net::lookup_host((host.as_str(), 0)),
            )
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

pub(super) async fn camera(address: &str) -> Result<Url> {
    let mut rtsp = parse(address)?
        .filter(|url| url.scheme() == "rtsp")
        .context("Choose a local RTSP camera to find ONVIF profiles")?;
    let ip = resolve(&rtsp).await?;
    ensure!(
        network::allowed_ip(ip, false),
        "ONVIF requires a local network camera"
    );
    pin(&mut rtsp, ip)?;
    Ok(rtsp)
}

fn pin(url: &mut Url, ip: IpAddr) -> Result<()> {
    url.set_ip_host(ip)
        .map_err(|_| anyhow::anyhow!("Invalid camera address"))
}

// Only the explicit, private stream editor receives these addresses. Keep the
// user's hostname and credentials; a camera controls only the path and query.
pub(crate) async fn profiles(address: &str) -> Result<Vec<Value>> {
    let rtsp = camera(address).await?;
    let original = Url::parse(address.trim()).context("Invalid camera address")?;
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

pub(super) async fn connect(address: &str) -> Result<(Url, IpAddr)> {
    let mut url = parse(address)?.context("Invalid saved stream address")?;
    let ip = resolve(&url).await?;
    // Pin the checked address for this play, not forever. The HTTP relay keeps
    // the original authority for TLS certificates and virtual hosts.
    if matches!(url.scheme(), "rtsp" | "htsp") {
        pin(&mut url, ip)?;
        if url.scheme() == "htsp" {
            url = Url::parse(&htsp::resolve(&url).await?).context("Invalid HTSP stream address")?;
        }
    }
    Ok((url, ip))
}

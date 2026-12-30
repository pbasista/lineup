//! Camera setup is request-scoped. Only an explicit Add saves a stream.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::OnceLock,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use url::Url;

use super::{
    discovery,
    library::{Library, live, text},
    onvif,
    stream,
};

// A vendor's authenticated snapshot link may be a bearer credential. Match
// the complete ONVIF URI (including the channel), never just the host. This
// map is private to the player, not part of its library, API or exports.
static SNAPSHOTS: OnceLock<BTreeMap<String, Url>> = OnceLock::new();

fn snapshot_links(data: &str) -> Option<BTreeMap<String, Url>> {
    let links: BTreeMap<String, String> = serde_json::from_str(data).ok()?;
    links
        .into_iter()
        .map(|(from, to)| {
            let advertised = Url::parse(&from).ok()?;
            let private = Url::parse(&to).ok()?;
            if advertised.scheme() != "http"
                || advertised.origin() != private.origin()
                || advertised.path() != private.path()
                || private.fragment().is_some()
                || !private.username().is_empty()
                || private.password().is_some()
                || !advertised
                    .query_pairs()
                    .all(|pair| private.query_pairs().any(|q| q == pair))
            {
                return None;
            }
            Some((advertised.into(), private))
        })
        .collect()
}

pub(crate) fn load_snapshot_links(data: &Path) {
    let path = data.join("camera-snapshots.json");
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        other => other.ok(),
    };
    let links = file.and_then(|file| {
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() > 256 * 1024 {
            return None;
        }
        snapshot_links(&std::io::read_to_string(file).ok()?)
    });
    if let Some(links) = links {
        let _ = SNAPSHOTS.set(links);
    } else {
        eprintln!(
            "Ignoring camera-snapshots.json: check endpoint URLs, file ownership and mode 0600"
        );
    }
}

pub(super) fn snapshot_link(url: &Url) -> &Url {
    SNAPSHOTS
        .get()
        .and_then(|links| links.get(url.as_str()))
        .unwrap_or(url)
}

pub(crate) fn saved_cameras(lib: &Library) -> Value {
    // Do not resolve names or contact another network simply because an
    // untrusted playlist has been imported. Never copy credentials or paths.
    let hosts: BTreeSet<Ipv4Addr> = lib
        .all_items()
        .filter(|item| live(item))
        .filter_map(|item| {
            let url = Url::parse(text(item, "stream_url")).ok()?;
            if url.scheme() != "rtsp" {
                return None;
            }
            url.host_str()?.parse().ok()
        })
        .filter(Ipv4Addr::is_private)
        .collect();
    json!(hosts)
}

fn combine(known: Value, found: Vec<discovery::Camera>) -> Value {
    let mut cameras = BTreeMap::new();
    for c in found {
        cameras.insert(
            c.host,
            json!({"host":c.host,"name":c.name,"model":c.model,
            "manufacturer":c.manufacturer,"saved":false,"discovered":true}),
        );
    }
    if let Some(hosts) = known.as_array() {
        for host in hosts
            .iter()
            .filter_map(|v| v.as_str()?.parse::<Ipv4Addr>().ok())
        {
            cameras.entry(host).or_insert_with(|| {
                json!({"host":host,"name":"","model":"",
                "manufacturer":"","discovered":false})
            })["saved"] = json!(true);
        }
    }
    json!({"ok":true,"cameras":cameras.into_values().collect::<Vec<_>>()})
}

pub(crate) async fn discover_cameras(known: Value) -> Value {
    match discovery::discover().await {
        Ok(cameras) => combine(known, cameras),
        Err(_) => {
            let mut result = combine(known, vec![]);
            result["warning"] =
                json!("Multicast unavailable. Select a saved camera or enter a local IP address.");
            result
        }
    }
}

fn camera_url(host: &str, user: &str, password: &str) -> Result<Url> {
    let ip = host
        .parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_private)
        .context("Enter a private IPv4 camera address")?;
    ensure!(
        user.len() <= 256
            && password.len() <= 1024
            && (!user.is_empty() || password.is_empty())
            && !user.chars().chain(password.chars()).any(char::is_control),
        "Check camera username and password"
    );
    let mut url = Url::parse(&format!("rtsp://{ip}/"))?;
    if !user.is_empty() {
        let encoded = |s: &str| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string();
        url.set_username(&encoded(user))
            .map_err(|_| anyhow::anyhow!("Invalid username"))?;
        if !password.is_empty() {
            url.set_password(Some(&encoded(password)))
                .map_err(|_| anyhow::anyhow!("Invalid password"))?;
        }
    }
    Ok(url)
}

fn recommended(profiles: &[onvif::Profile], max_height: u64, limit: u64) -> Option<usize> {
    profiles
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            let pixels = u64::from(p.width) * u64::from(p.height);
            (limit == 0 || pixels <= limit)
                && (max_height == 0 || u64::from(p.height) <= max_height)
        })
        .max_by_key(|(_, p)| u64::from(p.width) * u64::from(p.height))
        .map(|(index, _)| index)
}

pub(crate) async fn inspect_camera(
    host: &str,
    user: &str,
    password: &str,
    max_height: u64,
    max_pixels: u64,
) -> Result<Value> {
    let rtsp = camera_url(host, user, password)?;
    let camera = tokio::time::timeout(Duration::from_secs(12), onvif::inspect(&rtsp))
        .await
        .context("ONVIF camera timed out")?
        .filter(|camera| !camera.profiles.is_empty())
        .context("No ONVIF profiles. Check the address and viewer permissions.")?;
    let best = recommended(&camera.profiles, max_height, max_pixels);
    let profiles = camera.profiles.into_iter().enumerate().map(|(i,p)| {
        // Never take user info from an advertised URI. Only return the
        // credentials just supplied by this client, and only for this IP.
        let mut url = p.stream;
        ensure!(url.scheme() == "rtsp" && url.host_str() == rtsp.host_str(), "Invalid camera profile address");
        url.set_username(rtsp.username()).map_err(|_|anyhow::anyhow!("Invalid profile username"))?;
        url.set_password(rtsp.password()).map_err(|_|anyhow::anyhow!("Invalid profile password"))?;
        stream::parse(url.as_str())?.context("Invalid profile address")?;
        Ok(json!({"width":p.width,"height":p.height,"fps":p.fps,"url":url.as_str(),"recommended":Some(i)==best}))
    }).collect::<Result<Vec<_>>>()?;
    let mut result = json!({"ok":true,"name":camera.name,"manufacturer":camera.manufacturer,"model":camera.model,"profiles":profiles});
    if let Some(bytes) = camera.preview {
        let mut uri = String::from("data:image/jpeg;base64,");
        STANDARD.encode_string(bytes, &mut uri);
        result["preview"] = Value::String(uri);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_picker_deduplicates_but_distinguishes_saved_and_found() {
        let mut lib = Library::new(Value::Null);
        for link in [
            "rtsp://viewer:secret@192.168.3.8/main",
            "rtsp://192.168.3.8/sub",
            "rtsp://192.168.3.9/live",
            "rtsp://cam.lan/main",
            "rtsp://8.8.8.8/example",
            "http://192.168.3.22/video",
        ] {
            lib.queue
                .push(stream::item(Url::parse(link).unwrap(), "Feed").unwrap());
        }
        let found = discovery::Camera {
            host: "192.168.3.8".parse().unwrap(),
            name: "Entrance".into(),
            model: String::new(),
            manufacturer: String::new(),
        };
        let result = combine(saved_cameras(&lib), vec![found]);
        assert!(!result.to_string().contains("secret"));
        let rows = result["cameras"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "Entrance");
        assert_eq!(rows[0]["saved"], true);
        assert_eq!(rows[0]["discovered"], true);
        assert_eq!(rows[1]["discovered"], false);
    }

    #[test]
    fn camera_setup_keeps_credentials_out_of_the_authority_and_path_components() {
        for host in [
            "127.0.0.1",
            "169.254.169.254",
            "8.8.8.8",
            "camera.lan",
            "192.168.0.1:8080",
            "10.0.0.1@10.0.0.2",
        ] {
            assert!(camera_url(host, "", "").is_err());
        }
        let url = camera_url("192.168.0.6", "a:b", "#%2F@/?").unwrap();
        assert_eq!(url.host_str(), Some("192.168.0.6"));
        assert_eq!(url.path(), "/");
        assert_eq!(url.username(), "a%3Ab");
        assert_eq!(url.password(), Some("%23%252F%40%2F%3F"));
    }

    #[test]
    fn private_snapshot_parameters_cannot_change_camera_channel_or_path() {
        let advertised = "http://192.168.1.20/jpeg?ch=1";
        let check = |url| snapshot_links(&json!({(advertised):url}).to_string()).is_some();
        assert!(check("http://192.168.1.20/jpeg?ch=1&token=private"));
        assert!(!check("http://192.168.1.20/jpeg?ch=2&token=private"));
        assert!(!check("http://192.168.1.21/jpeg?ch=1"));
        assert!(!check("http://192.168.1.20/other?ch=1"));
    }
}

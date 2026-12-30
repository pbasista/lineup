//! A playback-scoped loopback endpoint keeps credentials, signed camera URLs
//! and HTSP tickets out of the media player. Forward footage without caching.
use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    routing::get,
};
use bytes::BytesMut;
use futures_util::StreamExt;
use http::{HeaderMap, Response, StatusCode, header};
use tokio::{net::TcpListener, time::timeout};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

pub(crate) type Relay = DropGuard;
const MAX_MANIFEST: usize = 512 * 1024;
const MAX_REFERENCES: usize = 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const PROBE_GRACE: Duration = Duration::from_secs(3);
const HLS_MIME: &str = "application/vnd.apple.mpegurl";

struct Session {
    root: Url,
    handle: String,
    authority: String,
    client: reqwest::Client,
    cancel: CancellationToken,
    // Give the first reader the same open stream used for type detection.
    initial: Mutex<Option<Response<Body>>>,
    // Do not grow with an indefinitely sliding HLS window.
    links: Mutex<VecDeque<(String, Url)>>,
}

fn handle(url: &Url) -> String {
    let extension = url
        .path()
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .filter(|s| s.len() <= 8 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("ts");
    format!("{:032x}.{extension}", rand::random::<u128>())
}

fn hls_path(url: &Url) -> bool {
    url.path()
        .rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("m3u8"))
}

pub(super) async fn start(
    root: Url,
    address: IpAddr,
    detect_type: bool,
) -> Result<(String, Relay, bool)> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .resolve(root.host_str().unwrap(), (address, 0).into())
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(READ_TIMEOUT)
        .build()
        .context("Could not initialize live streaming")?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let authority = listener.local_addr()?.to_string();
    let handle = handle(&root);
    let endpoint = format!("http://{authority}/{handle}");
    let cancel = CancellationToken::new();
    let mut hls = hls_path(&root);
    let session = Arc::new(Session {
        root,
        handle,
        authority,
        client,
        cancel: cancel.clone(),
        initial: Mutex::default(),
        links: Mutex::default(),
    });
    if detect_type && !hls {
        // Media3 needs a source type before preparing. Many cameras have no
        // filename extension or serve their playlist as application/octet-stream.
        let response = timeout(
            PROBE_TIMEOUT,
            session.forward(session.root.clone(), HeaderMap::new()),
        )
        .await
        .context("Timed out opening the live stream")?
        .map_err(|_| anyhow::anyhow!("Could not open the live stream"))?;
        hls = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == HLS_MIME);
        *session.initial.lock().unwrap() = Some(response);
        let session = session.clone();
        tokio::spawn(async move {
            let _ = timeout(PROBE_GRACE, session.cancel.cancelled()).await;
            session.initial.lock().unwrap().take();
        });
    }
    let router = Router::new()
        .route("/{handle}", get(serve))
        .with_state(session);
    let stop = cancel.clone().cancelled_owned();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(stop)
            .await;
    });
    Ok((endpoint, cancel.drop_guard(), hls))
}

impl Session {
    fn lookup(&self, id: &str) -> Option<Url> {
        if id == self.handle {
            return Some(self.root.clone());
        }
        self.links
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(k, _)| k == id)
            .map(|(_, url)| url.clone())
    }

    fn reference(&self, base: &Url, uri: &str) -> Result<String> {
        ensure!(
            !uri.is_empty() && uri.len() <= 4096 && !uri.contains(['\\', '\0']),
            "Invalid HLS reference"
        );
        let mut url = base.join(uri)?;
        ensure!(
            url.origin() == self.root.origin() && url.fragment().is_none(),
            "External HLS reference"
        );
        // Absolute same-origin links still need the root camera credentials.
        url.set_username(self.root.username())
            .map_err(|_| anyhow::anyhow!("Invalid username"))?;
        url.set_password(self.root.password())
            .map_err(|_| anyhow::anyhow!("Invalid password"))?;
        let mut links = self.links.lock().unwrap();
        // Preserve the URL of a child playlist across parent refreshes.
        let id = if let Some(i) = links.iter().rposition(|(_, u)| *u == url) {
            links.remove(i).unwrap().0
        } else {
            handle(&url)
        };
        if links.len() == MAX_REFERENCES {
            links.pop_front();
        }
        let local = format!("http://{}/{id}", self.authority);
        links.push_back((id, url));
        Ok(local)
    }

    fn rewrite(&self, base: &Url, manifest: &str) -> Result<String> {
        let mut output = String::with_capacity(manifest.len());
        let mut count = 0;
        let mut link = |uri: &str| {
            count += 1;
            ensure!(count <= MAX_REFERENCES / 2, "Too many HLS references");
            self.reference(base, uri)
        };
        for line in manifest.lines().map(str::trim) {
            if line.starts_with('#') {
                if line.starts_with("#EXT-X-")
                    && let Some((tag, attributes)) = line.split_once(':')
                {
                    output.push_str(tag);
                    output.push(':');
                    rewrite_attributes(attributes, &mut output, &mut link)?;
                } else {
                    output.push_str(line);
                }
            } else if !line.is_empty() {
                output.push_str(&link(line)?);
            }
            output.push('\n');
        }
        Ok(output)
    }

    async fn forward(&self, url: Url, headers: HeaderMap) -> Result<Response<Body>> {
        let mut request = self
            .client
            .get(url.clone())
            .header(header::CACHE_CONTROL, "no-cache");
        // mpv probes ordinary streams with bytes=0-. Many IP cameras reject
        // that; only forward explicit byte ranges for HLS subresources.
        if url != self.root
            && let Some(range) = headers.get(header::RANGE)
            && range != "bytes=0-"
        {
            request = request.header(header::RANGE, range);
        }
        let mut upstream = request.send().await?;
        ensure!(upstream.status().is_success(), "Stream request failed");
        let mut response = Response::builder()
            .status(upstream.status())
            .header(header::CACHE_CONTROL, "no-store");
        let mime = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        ensure!(
            !mime.starts_with("text/html") && !mime.contains("dash+xml"),
            "Not a direct stream"
        );
        let mut first = upstream.chunk().await?.context("Empty stream")?;
        // Untyped playlists can arrive split across HTTP chunks. An encrypted
        // segment or a binary AES key can also start with '#'.
        const MAGIC: &[u8] = b"#EXTM3U";
        if first.len() < MAGIC.len() && MAGIC.starts_with(&first) {
            let mut prefix = BytesMut::from(first.as_ref());
            while prefix.len() < MAGIC.len() && MAGIC.starts_with(&prefix) {
                let Some(next) = upstream.chunk().await? else {
                    break;
                };
                prefix.extend_from_slice(&next);
            }
            first = prefix.freeze();
        }
        if mime.contains("mpegurl") || hls_path(&url) || first.starts_with(MAGIC) {
            // A read timeout alone does not bound a playlist dripped out over
            // many small chunks. Footage below still streams without a deadline.
            let manifest = timeout(READ_TIMEOUT, async {
                ensure!(first.len() <= MAX_MANIFEST, "Oversized playlist");
                let Some(second) = upstream.chunk().await? else {
                    return Ok(first);
                };
                ensure!(
                    second.len() <= MAX_MANIFEST - first.len(),
                    "Oversized playlist"
                );
                let mut manifest = BytesMut::with_capacity(first.len() + second.len());
                manifest.extend_from_slice(&first);
                manifest.extend_from_slice(&second);
                while let Some(bytes) = upstream.chunk().await? {
                    ensure!(
                        bytes.len() <= MAX_MANIFEST - manifest.len(),
                        "Oversized playlist"
                    );
                    manifest.extend_from_slice(&bytes);
                }
                Ok::<_, anyhow::Error>(manifest.freeze())
            })
            .await
            .context("Timed out reading the HLS playlist")??;
            let manifest = std::str::from_utf8(&manifest)?;
            ensure!(
                manifest.starts_with("#EXTM3U") && manifest.contains("#EXT-X-"),
                "Expected a live HLS stream"
            );
            return Ok(response
                .header(header::CONTENT_TYPE, HLS_MIME)
                .body(Body::from(self.rewrite(&url, manifest)?))?);
        }
        for h in [
            header::CONTENT_TYPE,
            header::CONTENT_LENGTH,
            header::CONTENT_RANGE,
        ] {
            if let Some(value) = upstream.headers().get(&h) {
                response = response.header(h, value);
            }
        }
        let body = futures_util::stream::once(async { Ok(first) })
            .chain(upstream.bytes_stream())
            .take_until(self.cancel.clone().cancelled_owned());
        Ok(response.body(Body::from_stream(body))?)
    }
}

fn rewrite_attributes(
    attributes: &str,
    out: &mut String,
    link: &mut impl FnMut(&str) -> Result<String>,
) -> Result<()> {
    let mut write = |attr: &str, out: &mut String| -> Result<()> {
        if let Some((name, value)) = attr.split_once('=')
            && (name.trim() == "URI" || name.trim().ends_with("-URI"))
        {
            let uri = value
                .trim()
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .context("Invalid HLS URI")?;
            out.push_str(name);
            out.push_str("=\"");
            out.push_str(&link(uri)?);
            out.push('"');
        } else {
            out.push_str(attr);
        }
        Ok(())
    };

    let mut start = 0;
    let mut quoted = false;
    for (i, b) in attributes.bytes().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b',' if !quoted => {
                write(&attributes[start..i], out)?;
                out.push(',');
                start = i + 1;
            }
            _ => (),
        }
    }
    ensure!(!quoted, "Unterminated HLS attribute");
    write(&attributes[start..], out)
}

async fn serve(
    State(session): State<Arc<Session>>,
    Path(handle): Path<String>,
    headers: HeaderMap,
) -> Result<Response<Body>, StatusCode> {
    if headers.get(header::HOST).and_then(|h| h.to_str().ok()) != Some(&session.authority) {
        return Err(StatusCode::FORBIDDEN);
    }
    let url = session.lookup(&handle).ok_or(StatusCode::NOT_FOUND)?;
    if session.cancel.is_cancelled() {
        return Err(StatusCode::GONE);
    }
    if handle == session.handle
        && !headers.contains_key(header::RANGE)
        && let Some(initial) = session.initial.lock().unwrap().take()
    {
        return Ok(initial);
    }
    tokio::select! { biased;
        () = session.cancel.cancelled() => Err(StatusCode::GONE),
        result = session.forward(url, headers) => result.map_err(|_|StatusCode::BAD_GATEWAY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn extensionless_hls_type_probe_keeps_the_first_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = Url::parse(&format!("http://{}/live", listener.local_addr().unwrap())).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let routes = Router::new().route("/live", get({
            let hits = hits.clone();
            move || async move {
                hits.fetch_add(1, Ordering::Relaxed);
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nclip.ts\n"
            }
        }));
        let upstream = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let (endpoint, _lease, hls) = start(root, Ipv4Addr::LOCALHOST.into(), true).await.unwrap();
        assert!(hls);
        let player = reqwest::Client::builder().no_proxy().build().unwrap();
        let playlist = player
            .get(endpoint)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(playlist.lines().last().unwrap().starts_with("http://127.0.0.1:"));
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        upstream.abort();
    }

    #[tokio::test]
    async fn hls_camera_credentials_are_scoped_and_sessions_expire() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = Url::parse(&format!(
            "http://viewer:test@{}/video/master.m3u8?secret",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let routes = Router::new()
            .route("/video/master.m3u8", get(|| async {
                "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/private\"\n\
                 #EXT-X-DATERANGE:ID=\"guide,URI=show\"\n#EXTINF:4,News URI=guide\nsegment.ts?secret\n"
            }))
            .route("/video/segment.ts", get(|headers:HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION],"Basic dmlld2VyOnRlc3Q=");
                "#binary segment"
            }))
            .route("/private",get(|| async {"#EXTM3U\n#EXT-X-TARGETDURATION:5\nhttp://169.254.169.254/file.ts\n"}));
        let upstream = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let (endpoint, lease, _) = start(root, Ipv4Addr::LOCALHOST.into(), false).await.unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let playlist = http
            .get(&endpoint)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!playlist.contains("secret") && !playlist.contains("viewer"));
        assert!(playlist.contains("#EXT-X-DATERANGE:ID=\"guide,URI=show\""));
        assert!(playlist.contains("#EXTINF:4,News URI=guide"));
        let segment = playlist.lines().last().unwrap();
        assert!(segment.ends_with(".ts"));
        assert_eq!(
            http.get(segment)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "#binary segment"
        );
        let key = playlist.split('"').nth(1).unwrap();
        assert_eq!(
            http.get(key).send().await.unwrap().status(),
            StatusCode::BAD_GATEWAY
        );
        drop(lease);
        assert!(
            !http
                .get(segment)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
        );
        upstream.abort();
    }
}

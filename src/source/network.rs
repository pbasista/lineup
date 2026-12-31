use std::{
    future::{Future, poll_fn},
    io::{self, Write},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, ready},
    time::Duration,
};

use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use reqwest::{
    Client,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{HeaderMap, HeaderName, HeaderValue},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};
use url::Url;

use super::MAX_URL;

#[path = "../shared/public_dns.rs"]
mod public_dns;

pub(crate) use public_dns::PublicDns;
#[cfg(test)]
use public_dns::public;
use public_dns::public_addresses;

fn googlevideo(host: &str) -> bool {
    host == "googlevideo.com"
        || host.strip_suffix(".googlevideo.com").is_some_and(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn https(input: &str) -> Option<Url> {
    if !input.starts_with("https://")
        || input.len() > MAX_URL
        || input
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b' ' | b'\\'))
    {
        return None;
    }
    let url = Url::parse(input).ok()?;
    clean_https(&url).then_some(url)
}

fn clean_https(url: &Url) -> bool {
    url.scheme() == "https"
        && url.as_str().len() <= MAX_URL
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

pub(super) fn media_url(input: &str) -> Option<Url> {
    let url = https(input)?;
    (googlevideo(url.host_str()?) && url.path() == "/videoplayback").then_some(url)
}

const HLS_PLAYLIST_PATH: &str = "/api/manifest/hls_playlist/";

pub(super) fn live_playlist_url(input: &str) -> Option<Url> {
    let url = https(input)?;
    (url.host_str() == Some("manifest.googlevideo.com") && playlist_path(&url)).then_some(url)
}

fn playlist_path(url: &Url) -> bool {
    url.path()
        .strip_prefix(HLS_PLAYLIST_PATH)
        .is_some_and(|tail| !tail.is_empty())
}

fn live_resource_url(url: &Url) -> bool {
    clean_https(url)
        && url.host_str().is_some_and(googlevideo)
        && (url.path() == "/videoplayback"
            || url.path().starts_with("/videoplayback/")
            || playlist_path(url))
}

pub(crate) async fn open_youtube_live(
    track: &serde_json::Value,
) -> anyhow::Result<(String, crate::live::Relay)> {
    use anyhow::Context;

    use super::youtube::policy::{TextStyle, allowed_headers};

    let root = track["url"]
        .as_str()
        .and_then(live_playlist_url)
        .context("Invalid YouTube live stream URL")?;
    let mut headers = HeaderMap::new();
    for (name, value) in allowed_headers(&track["headers"], TextStyle::Plain) {
        if let Ok(value) = HeaderValue::from_str(value.as_str().unwrap()) {
            headers.insert(HeaderName::from_bytes(name.as_bytes()).unwrap(), value);
        }
    }
    let client = Client::builder()
        .https_only(true)
        .no_proxy()
        .referer(false)
        .dns_resolver(Arc::new(MediaDns))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() <= 10
                && !attempt.previous().contains(attempt.url())
                && live_resource_url(attempt.url())
                && (!attempt.previous().first().is_some_and(playlist_path)
                    || playlist_path(attempt.url()))
            {
                attempt.follow()
            } else {
                attempt.error("disallowed live media redirect")
            }
        }))
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(10))
        .build()
        .context("Could not initialize YouTube live streaming")?;
    crate::live::start_public_hls(root, client, headers, live_resource_url).await
}

#[cfg(test)]
#[test]
fn youtube_live_request_urls_are_confined_to_google_video() {
    assert!(
        live_playlist_url("https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/91")
            .is_some()
    );
    for (url, allowed) in [
        (
            "https://rr2---sn-hpa7zn76.googlevideo.com/videoplayback/id/abcdefghijk",
            true,
        ),
        (
            "https://rr2---sn-hpa7zn76.googlevideo.com/videoplayback?sig=test",
            true,
        ),
        ("https://rr2.googlevideo.com:8443/videoplayback", false),
        (
            "https://user@manifest.googlevideo.com/api/manifest/hls_playlist/91",
            false,
        ),
        (
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/%2e%2e/vod",
            false,
        ),
        (
            "https://manifest.googlevideo.com/videoplayback#anything",
            false,
        ),
        (
            "https://manifest.googlevideo.com.evil.test/videoplayback",
            false,
        ),
        ("https://192.168.1.1/videoplayback", false),
        ("http://rr2.googlevideo.com/videoplayback", false),
    ] {
        assert_eq!(
            live_resource_url(&Url::parse(url).unwrap()),
            allowed,
            "{url}"
        );
    }
}

pub(super) const SUBTITLE_HOST: &str = "www.youtube.com";

pub(super) fn subtitle_url(input: &str, video: Option<&str>) -> Option<Url> {
    let url = https(input)?;
    super::youtube::policy::timed_text(&url, video, false).then_some(url)
}

struct MediaDns;

impl Resolve for MediaDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            if !googlevideo(name.as_str()) {
                return Err(io::Error::other("Unexpected media host").into());
            }
            Ok(Box::new(public_addresses(name.as_str(), 0).await?.into_iter()) as Addrs)
        })
    }
}

pub(super) static MEDIA_CLIENT: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .dns_resolver(Arc::new(MediaDns))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 4 && media_url(attempt.url().as_str()).is_some() {
                attempt.follow()
            } else {
                attempt.error("disallowed media redirect")
            }
        }))
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(1)
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()
});

pub(super) fn image_url(input: &str, id: &str, storyboard: bool) -> bool {
    let Some(url) = https(input) else {
        return false;
    };
    if url.host_str() != Some("i.ytimg.com") {
        return false;
    }
    let mut path = url.path().split('/').skip(1);
    let kind = path.next();
    (if storyboard {
        kind == Some("sb")
    } else {
        matches!(kind, Some("vi" | "vi_webp"))
    }) && path.next() == Some(id)
        && path.next().is_some_and(|p| !p.is_empty())
}

fn connect_host(line: &str) -> Option<&str> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "CONNECT" {
        return None;
    }
    let host = words.next()?.strip_suffix(":443")?;
    if !matches!(words.next()?, "HTTP/1.0" | "HTTP/1.1") || words.next().is_some() {
        return None;
    }
    (matches!(
        host,
        "www.youtube.com"
            | "youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtubei.googleapis.com"
            | "jnn-pa.googleapis.com"
            | "i.ytimg.com"
            | "www.gstatic.com"
    ) || googlevideo(host))
    .then_some(host)
}

const MAX_TUNNELS: usize = 8;
const MAX_CONNECTIONS: usize = 128;
const MAX_PROXY_BYTES: usize = 64 * 1024 * 1024;

// A fresh CONNECT-only proxy per extraction. The extractor still validates TLS; this
// proxy controls each destination, including redirects, and dials the checked address.
pub(super) async fn serve(listener: TcpListener) -> io::Result<()> {
    let mut tunnels = JoinSet::new();
    let budget = Arc::new(AtomicUsize::new(MAX_PROXY_BYTES));
    let mut connections = 0;
    loop {
        tokio::select! {
            biased;
            _ = tunnels.join_next(), if !tunnels.is_empty() => {},
            socket = listener.accept() => {
                let (socket, _) = socket?;
                if tunnels.len() < MAX_TUNNELS && connections < MAX_CONNECTIONS {
                    connections += 1;
                    let budget = budget.clone();
                    tunnels.spawn(async move {
                        if let Ok(Some((client, upstream))) =
                            establish(socket, None, &PublicOrigin).await
                        {
                            let _ = relay::<false>(client, upstream, &budget).await;
                        }
                    });
                }
            }
        }
    }
}

const PROXY_USER: &str = "lineup";
const PASSWORD_LEN: usize = 32; // 128 bits encoded as hex
const CREDENTIAL_LEN: usize = PROXY_USER.len() + 1 + PASSWORD_LEN;
type Authorization = [u8; CREDENTIAL_LEN.div_ceil(3) * 4];

fn basic_token(password: &str) -> Authorization {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let mut credentials = [0; CREDENTIAL_LEN];
    credentials[..PROXY_USER.len()].copy_from_slice(PROXY_USER.as_bytes());
    credentials[PROXY_USER.len()] = b':';
    credentials[PROXY_USER.len() + 1..].copy_from_slice(password.as_bytes());
    let mut token = [0; size_of::<Authorization>()];
    STANDARD
        .encode_slice(credentials, &mut token)
        .expect("fixed Basic credential length");
    token
}

type Admission = watch::Sender<Option<mpsc::Sender<TcpStream>>>;
type Relays = FuturesUnordered<BoxFuture<'static, ()>>;

struct Active<'a> {
    admission: &'a Admission,
    relays: &'a mut Relays,
    complete: bool,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.admission.send_replace(None);
        if !self.complete {
            self.relays.clear();
        }
    }
}

pub(super) struct WorkerProxy {
    addr: SocketAddr,
    password: String,
    authorization: Authorization,
    admission: Admission,
    acceptor: JoinSet<io::Result<()>>,
    relays: Relays,
    budget: Arc<AtomicUsize>,
}

impl WorkerProxy {
    pub(super) fn new(listener: TcpListener) -> Self {
        let addr = listener.local_addr().expect("bound worker proxy");
        let password = format!("{:032x}", rand::random::<u128>());
        let authorization = basic_token(&password);
        let (admission, active) = watch::channel::<Option<mpsc::Sender<TcpStream>>>(None);

        // Always drain the listener, even when idle. Authentication also prevents a
        // socket queued around a request boundary from using the worker's active window.
        let mut acceptor = JoinSet::new();
        acceptor.spawn(async move {
            loop {
                let (socket, _) = listener.accept().await?;
                if let Some(tx) = active.borrow().as_ref() {
                    let _ = tx.try_send(socket);
                }
            }
        });
        Self {
            addr,
            password,
            authorization,
            admission,
            acceptor,
            relays: FuturesUnordered::new(),
            budget: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(super) fn url(&self) -> String {
        format!("http://{PROXY_USER}:{}@{}", self.password, self.addr)
    }

    pub(super) async fn request<F: Future>(&mut self, work: F) -> io::Result<F::Output> {
        self.request_with(work, &PublicOrigin, MAX_PROXY_BYTES)
            .await
    }

    async fn request_with<F: Future>(
        &mut self,
        work: F,
        dial: &impl Dial,
        limit: usize,
    ) -> io::Result<F::Output> {
        // Only this future polls the relays. Keep established tunnels on normal
        // completion, but close them on cancellation, along with any partial setups.
        let mut setups = FuturesUnordered::new();
        let initial = self.relays.len();
        let mut new = 0;
        self.budget.store(limit, Ordering::Relaxed);
        let (sender, mut sockets) = mpsc::channel(MAX_TUNNELS);
        self.admission.send_replace(Some(sender));
        let mut active = Active {
            admission: &self.admission,
            relays: &mut self.relays,
            complete: false,
        };
        tokio::pin!(work);

        let result = loop {
            tokio::select! {
                biased;
                accepted = self.acceptor.join_next() => {
                    let err = match accepted {
                        Some(Ok(Err(err))) => err,
                        Some(Err(err)) => io::Error::other(err),
                        _ => io::Error::other("Worker proxy listener stopped"),
                    };
                    break Err(err);
                }
                output = &mut work => break Ok(output),
                _ = active.relays.next(), if !active.relays.is_empty() => {}
                setup = setups.next(), if !setups.is_empty() => {
                    if let Some(Ok(Some((client, upstream)))) = setup {
                        let budget = self.budget.clone();
                        active.relays.push(Box::pin(async move {
                            let _ = relay::<true>(client, upstream, &budget).await;
                        }));
                    }
                }
                Some(socket) = sockets.recv() => {
                    if setups.len() + active.relays.len() < MAX_TUNNELS
                        && initial + new < MAX_CONNECTIONS
                    {
                        new += 1;
                        setups.push(establish(socket, Some(&self.authorization), dial));
                    }
                }
            }
        };
        active.complete = result.is_ok();
        drop(active);
        drop(setups);
        if crate::startup::enabled() {
            let bytes = limit - self.budget.load(Ordering::Relaxed);
            let _ = writeln!(
                io::stderr().lock(),
                "lineup_profile worker_proxy initial={initial} new={new} bytes={bytes}"
            );
        }
        result
    }
}

const MAX_HTTP_HEAD: u64 = 8192;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const FAMILY_FALLBACK_DELAY: Duration = Duration::from_millis(250);

fn proxy_authorization(line: &[u8], expected: &Authorization) -> Option<bool> {
    let colon = line.iter().position(|&b| b == b':')?;
    if !line[..colon].eq_ignore_ascii_case(b"Proxy-Authorization") {
        return None;
    }
    let mut words = line[colon + 1..]
        .split(u8::is_ascii_whitespace)
        .filter(|word| !word.is_empty());
    Some(
        words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case(b"Basic"))
            && words.next().is_some_and(|token| {
                token.len() == expected.len()
                    && token
                        .iter()
                        .zip(expected)
                        .fold(0, |diff, (&a, &b)| diff | (a ^ b))
                        == 0
            })
            && words.next().is_none(),
    )
}

async fn read_head(
    reader: &mut BufReader<TcpStream>,
    head: &mut Vec<u8>,
    expected: Option<&Authorization>,
) -> io::Result<bool> {
    let mut reader = reader.take(MAX_HTTP_HEAD);
    reader.read_until(b'\n', head).await?;
    if !head.ends_with(b"\r\n") {
        return Err(io::Error::other("Invalid CONNECT request"));
    }
    let first_len = head.len();
    let mut authorized = None;
    loop {
        head.truncate(first_len);
        reader.read_until(b'\n', head).await?;
        let line = &head[first_len..];
        if line == b"\r\n" {
            head.truncate(first_len);
            return Ok(expected.is_none() || authorized == Some(true));
        }
        if !line.ends_with(b"\r\n") {
            return Err(io::Error::other("Invalid CONNECT headers"));
        }
        if let Some(expected) = expected
            && let Some(valid) = proxy_authorization(line, expected)
        {
            authorized = Some(authorized.is_none() && valid);
        }
    }
}

async fn connect_family(
    first: SocketAddr,
    rest: impl Iterator<Item = SocketAddr>,
) -> io::Result<TcpStream> {
    let mut result = TcpStream::connect(first).await;
    for addr in rest {
        if result.is_ok() {
            break;
        }
        result = TcpStream::connect(addr).await;
    }
    result
}

async fn connect_checked(addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    let first = addrs[0];
    let rest = addrs[1..].iter().copied();
    let (preferred, mut fallback) = (
        rest.clone()
            .filter(|addr| addr.is_ipv6() == first.is_ipv6()),
        rest.filter(|addr| addr.is_ipv6() != first.is_ipv6()),
    );
    let Some(second) = fallback.next() else {
        return TcpStream::connect(addrs).await;
    };

    // Preserve DNS order within each family, but don't let a stalled IPv6 or IPv4
    // route use up the entire connection deadline before trying the other family.
    let preferred = connect_family(first, preferred);
    tokio::pin!(preferred);
    match timeout(FAMILY_FALLBACK_DELAY, &mut preferred).await {
        Ok(Ok(stream)) => return Ok(stream),
        Ok(Err(_)) => return connect_family(second, fallback).await,
        Err(_) => {}
    }
    let fallback = connect_family(second, fallback);
    tokio::pin!(fallback);
    tokio::select! {
        result = &mut preferred => match result {
            Ok(stream) => Ok(stream),
            Err(_) => fallback.await,
        },
        result = &mut fallback => match result {
            Ok(stream) => Ok(stream),
            Err(_) => preferred.await,
        },
    }
}

const FORBIDDEN: &[u8] = b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n";
const BAD_GATEWAY: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n";
const GATEWAY_TIMEOUT: &[u8] = b"HTTP/1.1 504 Gateway Timeout\r\nConnection: close\r\n\r\n";
const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";

trait Dial: Sync {
    fn connect(&self, host: &str) -> impl Future<Output = Result<TcpStream, &'static [u8]>> + Send;
}

struct PublicOrigin;

impl Dial for PublicOrigin {
    async fn connect(&self, host: &str) -> Result<TcpStream, &'static [u8]> {
        let addrs = public_addresses(host, 443).await.map_err(|err| {
            if err.kind() == io::ErrorKind::PermissionDenied {
                FORBIDDEN
            } else {
                BAD_GATEWAY
            }
        })?;
        connect_checked(&addrs).await.map_err(|_| BAD_GATEWAY)
    }
}

async fn establish(
    socket: TcpStream,
    authorization: Option<&Authorization>,
    dial: &impl Dial,
) -> io::Result<Option<(BufReader<TcpStream>, TcpStream)>> {
    let mut reader = BufReader::new(socket);
    let mut head = Vec::new();
    let authorized = timeout(
        Duration::from_secs(3),
        read_head(&mut reader, &mut head, authorization),
    )
    .await??;

    let response = match std::str::from_utf8(&head).ok().and_then(connect_host) {
        Some(host) if authorized => timeout(CONNECT_TIMEOUT, dial.connect(host))
            .await
            .unwrap_or(Err(GATEWAY_TIMEOUT)),
        _ => Err(FORBIDDEN),
    };
    let upstream = match response {
        Ok(upstream) => upstream,
        Err(response) => {
            reader.get_mut().write_all(response).await?;
            return Ok(None);
        }
    };
    // Match yt-dlp's direct sockets. A CONNECT relay otherwise reintroduces
    // Nagle delays between small TLS writes on both halves of the tunnel.
    reader.get_ref().set_nodelay(true)?;
    upstream.set_nodelay(true)?;
    reader.get_mut().write_all(ESTABLISHED).await?;
    Ok(Some((reader, upstream)))
}

async fn relay<const RESUMABLE: bool>(
    reader: BufReader<TcpStream>,
    mut upstream: TcpStream,
    budget: &AtomicUsize,
) -> io::Result<()> {
    write_payload::<RESUMABLE>(&mut upstream, reader.buffer(), budget).await?;
    let mut client = reader.into_inner();
    let (client_read, client_write) = client.split();
    let (origin_read, origin_write) = upstream.split();
    tokio::try_join!(
        copy::<RESUMABLE>(client_read, origin_write, budget),
        copy::<RESUMABLE>(origin_read, client_write, budget)
    )?;
    Ok(())
}

fn debit(budget: &AtomicUsize, count: usize) -> io::Result<()> {
    let mut remaining = budget.load(Ordering::Relaxed);
    while let Some(next) = remaining.checked_sub(count) {
        match budget.compare_exchange_weak(remaining, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(()),
            Err(current) => remaining = current,
        }
    }
    Err(budget_exhausted())
}

fn budget_exhausted() -> io::Error {
    io::Error::other("Extraction network budget exhausted")
}

async fn write_payload<const RESUMABLE: bool>(
    mut to: impl AsyncWrite + Unpin,
    mut bytes: &[u8],
    budget: &AtomicUsize,
) -> io::Result<()> {
    if !RESUMABLE {
        debit(budget, bytes.len())?;
        return to.write_all(bytes).await;
    }

    // A pending write can resume in a different request. Charge only bytes
    // actually written in this poll to the current request. All worker relay
    // futures are polled serially, so the load and store cannot interleave.
    while !bytes.is_empty() {
        let written = poll_fn(|cx| {
            let remaining = budget.load(Ordering::Relaxed);
            if bytes.len() > remaining {
                return Poll::Ready(Err(budget_exhausted()));
            }
            let written = ready!(Pin::new(&mut to).poll_write(cx, bytes))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            budget.store(remaining - written, Ordering::Relaxed);
            Poll::Ready(Ok(written))
        })
        .await?;
        bytes = &bytes[written..];
    }
    Ok(())
}

async fn copy<const RESUMABLE: bool>(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    budget: &AtomicUsize,
) -> io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        let read = from.read(&mut buf).await?;
        if read == 0 {
            return to.shutdown().await;
        }
        write_payload::<RESUMABLE>(&mut to, &buf[..read], budget).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_private_special_and_translated_addresses() {
        for ip in [
            "127.1.2.3",
            "10.0.0.1",
            "192.168.0.2",
            "100.100.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "172.31.0.1",
            "198.19.0.5",
            "239.0.0.1",
            "192.0.2.25",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:8.8.8.8",
            "64:ff9b::a00:1",
            "2002:7f00:1::",
            "2001:db8::1",
        ] {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "2001:4860:4860::8888"] {
            assert!(public(ip.parse().unwrap()));
        }
    }

    #[test]
    fn only_direct_https_media_and_matching_artwork_are_exported() {
        let base = "https://rr1---sn-test.googlevideo.com/videoplayback?sig=temporary";
        assert!(media_url(base).is_some());
        for url in [
            "http://rr1.googlevideo.com/videoplayback",
            "https://googlevideo.com.evil/videoplayback",
            "https://googlevideo.com:81/videoplayback",
            "https://user@googlevideo.com/videoplayback",
            "https://googlevideo.com/manifest/playlist.m3u8",
            "https://127.0.0.1/videoplayback",
        ] {
            assert!(media_url(url).is_none(), "{url}");
        }
        assert!(image_url(
            "https://i.ytimg.com/sb/abcdefghijk/storyboard.jpg?sigh=key",
            "abcdefghijk",
            true
        ));
        assert!(!image_url(
            "https://i.ytimg.com/vi/lmnopqrstuv/hqdefault.jpg",
            "abcdefghijk",
            false
        ));
    }

    #[tokio::test]
    async fn connect_uses_alternate_family_when_preferred_family_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fallback = listener.local_addr().unwrap();
        let stream = connect_checked(&["[::1]:0".parse().unwrap(), fallback])
            .await
            .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), fallback);
    }

    #[tokio::test]
    async fn proxy_refuses_private_redirect_targets_and_plain_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener));
        for req in [
            "CONNECT 127.0.0.1:443 HTTP/1.1",
            "CONNECT www.youtube.com:80 HTTP/1.1",
            "GET http://www.youtube.com/ HTTP/1.1",
            "CONNECT www.youtube.com.evil.test:443 HTTP/1.1",
        ] {
            let mut socket = TcpStream::connect(addr).await.unwrap();
            socket
                .write_all(format!("{req}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).await.unwrap();
            assert!(response.starts_with(b"HTTP/1.1 403"), "{req}");
        }
        server.abort();
    }

    struct LocalOrigin(TcpListener);

    impl Dial for LocalOrigin {
        async fn connect(&self, _: &str) -> Result<TcpStream, &'static [u8]> {
            TcpStream::connect(self.0.local_addr().unwrap())
                .await
                .map_err(|_| BAD_GATEWAY)
        }
    }

    async fn worker() -> (WorkerProxy, LocalOrigin, SocketAddr, String) {
        let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = local.local_addr().unwrap();
        let proxy = WorkerProxy::new(local);
        let url = Url::parse(&proxy.url()).unwrap();
        let token = basic_token(url.password().unwrap());
        let header = format!(
            "proxy-authorization:\tBasic {}\r\n",
            std::str::from_utf8(&token).unwrap()
        );
        (proxy, LocalOrigin(origin), addr, header)
    }

    async fn worker_connect(addr: SocketAddr, host: &str, headers: &str) -> TcpStream {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(format!("CONNECT {host}:443 HTTP/1.1\r\n{headers}\r\n").as_bytes())
            .await
            .unwrap();
        client
    }

    async fn established(
        addr: SocketAddr,
        header: &str,
        origin: &LocalOrigin,
    ) -> (TcpStream, TcpStream) {
        let mut client = worker_connect(addr, "www.youtube.com", header).await;
        let mut response = [0; ESTABLISHED.len()];
        client.read_exact(&mut response).await.unwrap();
        assert_eq!(&response[..], ESTABLISHED);
        let (upstream, _) = origin.0.accept().await.unwrap();
        (client, upstream)
    }

    async fn peer_closed(stream: &mut TcpStream) {
        match stream.read(&mut [0]).await {
            Ok(0) => {}
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
            result => panic!("expected closed peer, got {result:?}"),
        }
    }

    #[tokio::test]
    async fn worker_rejects_unauthenticated_connections_and_disallowed_hosts() {
        assert_eq!(
            basic_token("00000000000000000000000000000000"),
            *b"bGluZXVwOjAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAw"
        );
        timeout(Duration::from_secs(3), async {
            let (mut proxy, origin, addr, header) = worker().await;
            proxy
                .request_with(
                    async {
                        for (host, headers) in [
                            ("www.youtube.com", ""),
                            ("www.youtube.com", "Proxy-Authorization: Basic fake\r\n"),
                            ("localhost", header.as_str()),
                        ] {
                            let mut client = worker_connect(addr, host, headers).await;
                            let mut response = Vec::new();
                            client.read_to_end(&mut response).await.unwrap();
                            assert_eq!(response.as_slice(), FORBIDDEN);
                        }
                    },
                    &origin,
                    MAX_PROXY_BYTES,
                )
                .await
                .unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worker_reuses_a_tunnel_but_rejects_new_connections_and_pauses_traffic_while_idle() {
        timeout(Duration::from_secs(3), async {
            let (mut proxy, origin, addr, header) = worker().await;
            let (mut client, mut upstream) = proxy
                .request_with(
                    established(addr, &header, &origin),
                    &origin,
                    MAX_PROXY_BYTES,
                )
                .await
                .unwrap();
            client.write_all(b"from client").await.unwrap();
            upstream.write_all(b"from origin").await.unwrap();

            let mut unrelated = TcpStream::connect(addr).await.unwrap();
            peer_closed(&mut unrelated).await;
            let mut buf = [0; 11];
            for endpoint in [&mut client, &mut upstream] {
                assert_eq!(
                    endpoint.try_read(&mut buf).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }

            proxy
                .request_with(
                    async {
                        client.read_exact(&mut buf).await.unwrap();
                        assert_eq!(&buf, b"from origin");
                        upstream.read_exact(&mut buf).await.unwrap();
                        assert_eq!(&buf, b"from client");
                    },
                    &origin,
                    MAX_PROXY_BYTES,
                )
                .await
                .unwrap();

            drop(proxy);
            peer_closed(&mut client).await;
            peer_closed(&mut upstream).await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn worker_resets_a_shared_byte_budget_for_reused_tunnels() {
        timeout(Duration::from_secs(3), async {
            let (mut proxy, origin, addr, header) = worker().await;
            let (mut client, mut upstream) = proxy
                .request_with(
                    async {
                        let (mut client, mut upstream) = established(addr, &header, &origin).await;
                        client.write_all(b"one!").await.unwrap();
                        let mut buf = [0; 4];
                        upstream.read_exact(&mut buf).await.unwrap();
                        assert_eq!(&buf, b"one!");
                        (client, upstream)
                    },
                    &origin,
                    4,
                )
                .await
                .unwrap();

            proxy
                .request_with(
                    async {
                        upstream.write_all(b"two!").await.unwrap();
                        let mut buf = [0; 4];
                        client.read_exact(&mut buf).await.unwrap();
                        assert_eq!(&buf, b"two!");
                        client.write_all(b"!").await.unwrap();
                        peer_closed(&mut upstream).await;
                        peer_closed(&mut client).await;
                    },
                    &origin,
                    4,
                )
                .await
                .unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_worker_request_closes_its_tunnels() {
        timeout(Duration::from_secs(3), async {
            let (mut proxy, origin, addr, header) = worker().await;
            let (mut client, mut upstream) = proxy
                .request_with(
                    established(addr, &header, &origin),
                    &origin,
                    MAX_PROXY_BYTES,
                )
                .await
                .unwrap();
            {
                let request = proxy.request(std::future::pending::<()>());
                tokio::pin!(request);
                client.write_all(b"x").await.unwrap();
                let mut byte = [0];
                tokio::select! {
                    _ = &mut request => panic!("proxy stopped during the request"),
                    result = upstream.read_exact(&mut byte) => {
                        result.unwrap();
                        assert_eq!(byte, *b"x");
                    }
                }
            }

            peer_closed(&mut client).await;
            peer_closed(&mut upstream).await;
            let mut idle = TcpStream::connect(addr).await.unwrap();
            peer_closed(&mut idle).await;
        })
        .await
        .unwrap();
    }
}

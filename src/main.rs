mod cache;
mod controller;
mod hardware;
mod i18n;
#[path = "shared/identity.rs"]
mod identity;
mod immich;
mod library;
mod live;
mod native;
mod network;
#[path = "shared/osd.rs"]
mod osd;
#[path = "shared/playback.rs"]
mod playback;
mod player;
mod scanout;
mod server;
#[path = "shared/settings.rs"]
mod settings;
mod snapshot;
mod source;
mod startup;
mod updater;

use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde_json::json;
use tokio::{
    net::{TcpListener, TcpSocket},
    sync::{mpsc, watch},
};

#[derive(Clone)]
pub struct Options {
    pub data: PathBuf,
    pub cache: PathBuf,
    pub(crate) download_cache: Arc<std::sync::OnceLock<cache::Cache>>,
    pub(crate) photos: immich::Photos,
    pub runtime: PathBuf,
    pub tools: PathBuf,
    pub base_url: String,
    pub hostname: Option<String>,
    pub local_hostname: Option<String>,
    pub resolve_hostname: bool,
    pub controller_listen: SocketAddr,
    pub sample: Option<PathBuf>,
    pub(crate) activity: server::Activity,
    pub(crate) resume_requested: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) tv_power_tx: Option<mpsc::Sender<bool>>,
}

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Controller IP and port. Local only by default. Use a trusted network: no sign-in.
    #[arg(
        long,
        global = true,
        env = "LINEUP_LISTEN",
        default_value = "127.0.0.1:8080"
    )]
    listen: SocketAddr,
    /// Advertise and accept this DNS name in addition to the IP and LAN device names.
    #[arg(long, global = true, env = "LINEUP_HOST")]
    host: Option<String>,
    /// Optional Kodi JSON-RPC notification TCP/WebSocket port on the same interface.
    #[arg(long, global = true, env = "LINEUP_KODI_PORT")]
    kodi_port: Option<u16>,
    /// Optional Kodi-only HTTP port on the controller's address.
    ///
    /// Kodi HTTP is already available on --listen's port. Use 0 for a separate
    /// ephemeral port.
    #[arg(long, global = true, env = "LINEUP_KODI_HTTP_PORT")]
    kodi_http_port: Option<u16>,
    /// Persistent queue, settings and library directory.
    #[arg(long, global = true, env = "LINEUP_DATA")]
    data: Option<PathBuf>,
    /// Persistent replay cache directory.
    #[arg(long, global = true, env = "LINEUP_CACHE")]
    cache: Option<PathBuf>,
    /// Verified extractor/runtime directory (defaults to DATA/tools).
    #[arg(long, global = true, env = "LINEUP_TOOLS")]
    tools: Option<PathBuf>,
    /// Private runtime directory for player IPC.
    #[arg(long, global = true, env = "LINEUP_RUNTIME")]
    runtime: Option<PathBuf>,
    /// Play an authorized local test fixture; never settable over HTTP.
    #[arg(long, global = true, value_name = "FILE")]
    sample: Option<PathBuf>,
    /// Check local playback readiness without displaying video, playing audio or sending CEC.
    #[arg(long, conflicts_with = "sample")]
    verify_playback: bool,
    /// Leave HDMI-CEC control of the TV to another application.
    #[arg(long, global = true)]
    no_cec: bool,
    /// Let an external updater manage extractor/runtime installation and updates.
    #[arg(long, global = true)]
    no_update: bool,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Print local capability discovery as JSON, without starting playback.
    Probe,
    /// Check for and install verified tools now.
    Update {
        /// Check even if the tools were checked recently.
        #[arg(long)]
        force: bool,
    },
    /// Restore the previous verified tools.
    Rollback,
}

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(path.join("lineup"));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context("No absolute home directory; specify the LineUp directories explicitly")?;
    Ok(home.join(fallback).join("lineup"))
}

fn make_private(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("Create {}", path.display()))
}

fn runtime_dir(path: &Path) -> Result<()> {
    make_private(path)?;
    let meta = path.symlink_metadata()?;
    // The mpv IPC does not authenticate callers; its parent must be private.
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "Runtime directory {} must be owned by this user with mode 0700",
        path.display()
    );
    Ok(())
}

fn controller_listener(addr: SocketAddr) -> io::Result<TcpListener> {
    let (socket, level, option) = if addr.is_ipv4() {
        (TcpSocket::new_v4()?, libc::IPPROTO_IP, libc::IP_FREEBIND)
    } else {
        (
            TcpSocket::new_v6()?,
            libc::IPPROTO_IPV6,
            libc::IPV6_FREEBIND,
        )
    };
    socket.set_reuseaddr(true)?;
    if !addr.ip().is_loopback() {
        // Keep the exact configured IP, but start playback without waiting for DHCP.
        let enabled: libc::c_int = 1;
        if unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                option,
                std::ptr::from_ref(&enabled).cast(),
                std::mem::size_of_val(&enabled) as libc::socklen_t,
            )
        } == -1
        {
            return Err(io::Error::last_os_error());
        }
    }
    socket.bind(addr)?;
    socket.listen(1024)
}

async fn update_loop(dir: &Path) {
    loop {
        if let Err(err) = updater::update(dir, false).await {
            eprintln!("LineUp tool update: {err:#}");
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // A non-forced pass may return Ok without checking, including when
        // another process holds the updater lock. Only its persisted deadline
        // can justify a long sleep.
        let delay = updater::status(dir)["next_retry"]
            .as_u64()
            .filter(|next| *next > now)
            .map_or(30, |next| next - now);
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.verify_playback {
        ensure!(
            cli.command.is_none(),
            "--verify-playback cannot be combined with a subcommand"
        );
        print!("{}", hardware::verify::playback().await);
        return Ok(());
    }
    if matches!(cli.command, Some(Action::Probe)) {
        println!("{}", serde_json::to_string_pretty(&hardware::probe())?);
        return Ok(());
    }
    let default_data = || xdg("XDG_DATA_HOME", ".local/share");
    if let Some(action) = cli.command {
        let tools = match cli.tools {
            Some(dir) => dir,
            None => cli.data.map_or_else(default_data, Ok)?.join("tools"),
        };
        return match action {
            Action::Update { force } => updater::update(&tools, force).await,
            Action::Rollback => updater::rollback(&tools),
            Action::Probe => unreachable!(),
        };
    }

    let data = cli.data.map_or_else(default_data, Ok)?;
    let tools = cli.tools.unwrap_or_else(|| data.join("tools"));
    let cache = cli
        .cache
        .map_or_else(|| xdg("XDG_CACHE_HOME", ".cache"), Ok)?;
    let runtime = cli.runtime.unwrap_or_else(|| {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map_or_else(|| data.join("runtime"), |p| p.join("lineup"))
    });
    let sample = cli
        .sample
        .map(|path| {
            let path = path
                .canonicalize()
                .with_context(|| format!("Open sample {}", path.display()))?;
            ensure!(path.is_file(), "The sample must be a regular file");
            Ok::<_, anyhow::Error>(path)
        })
        .transpose()?;
    let bind_ip = cli.listen.ip();
    ensure!(
        !bind_ip.is_unspecified()
            && !bind_ip.is_multicast()
            && bind_ip != std::net::Ipv4Addr::BROADCAST,
        "Use the address of a single trusted interface, not a wildcard, multicast or broadcast address"
    );
    ensure!(
        !matches!(cli.listen, SocketAddr::V6(addr) if addr.scope_id() != 0),
        "Use a loopback, ULA or other non-scoped IPv6 address for the browser controller"
    );
    let main_port = cli.listen.port();
    let kodi_http_port = cli
        .kodi_http_port
        .filter(|&port| port == 0 || port != main_port);
    if let Some(port) = cli.kodi_port.filter(|&port| port != 0) {
        ensure!(
            port != main_port,
            "--kodi-port {port} conflicts with --listen {}; Kodi notifications need a separate port",
            cli.listen
        );
        ensure!(
            Some(port) != kodi_http_port,
            "--kodi-port and --kodi-http-port both specify {port}; these listeners need separate ports"
        );
    }

    let mut controller = None;
    let mut notifications = None;
    let mut kodi_http = None;
    // Reserve fixed ports before asking the OS for any ephemeral ones.
    for ephemeral in [false, true] {
        for (service, port, listener) in [
            ("LineUp controller", Some(main_port), &mut controller),
            ("Kodi notifications", cli.kodi_port, &mut notifications),
            ("Kodi HTTP", kodi_http_port, &mut kodi_http),
        ] {
            if let Some(port) = port.filter(|&port| (port == 0) == ephemeral) {
                let mut address = cli.listen;
                address.set_port(port);
                *listener = Some(controller_listener(address).with_context(|| {
                    format!("Cannot start {service} on {address}. Check the address and whether another application is using that port")
                })?);
            }
        }
    }

    let listener = controller.unwrap();
    let controller_listen = listener.local_addr()?;
    let authority = server::AllowedHosts::new(controller_listen, cli.host.as_deref())?;
    let base_url = authority.base_url();
    let kodi_listener = |socket: Option<TcpListener>, service: &str| -> Result<_> {
        socket
            .map(|socket| {
                let address = socket.local_addr()?;
                eprintln!("{service} listening at {address}");
                Ok((socket, authority.with_port(address.port())))
            })
            .transpose()
    };
    let kodi = server::KodiListeners {
        notifications: kodi_listener(notifications, "Kodi notifications")?,
        http: kodi_listener(kodi_http, "Kodi HTTP")?,
    };
    make_private(&data)?;
    live::load_snapshot_links(&data);
    make_private(&cache)?;
    runtime_dir(&runtime)?;
    let (keys, cec) = mpsc::channel(32);
    let resume_requested = Arc::default();
    let tv_power_tx = (!cli.no_cec).then(|| hardware::listen(keys, Arc::clone(&resume_requested)));
    let options = Options {
        data,
        cache,
        download_cache: Arc::default(),
        photos: immich::Photos::default(),
        runtime,
        tools,
        base_url,
        hostname: authority.instance_name(),
        local_hostname: identity::local_hostname(),
        resolve_hostname: cli.host.is_none() && !bind_ip.to_canonical().is_loopback(),
        controller_listen,
        sample,
        activity: server::Activity::default(),
        resume_requested,
        tv_power_tx,
    };
    let (commands, requests) = mpsc::channel(32);
    let (state, snapshots) = watch::channel(Arc::new(snapshot::Snapshot::startup(json!({
        "base_url": options.base_url, "version": env!("CARGO_PKG_VERSION"),
        "hostname": options.hostname, "local_hostname": options.local_hostname,
        "address": controller_listen,
    }))));
    let (screen, captures) = mpsc::channel(1);
    let (app, clients) = server::router(
        authority,
        commands,
        snapshots,
        screen,
        options.activity.clone(),
        options.download_cache.clone(),
        options.photos.clone(),
        kodi,
    );
    let updater = (!cli.no_update).then(|| {
        tokio::spawn({
            let tools = options.tools.clone();
            async move { update_loop(&tools).await }
        })
    });
    eprintln!("LineUp is listening at {}", options.base_url);
    if bind_ip.to_canonical().is_loopback() {
        eprintln!("Open http://{controller_listen} in a browser on this computer.");
        eprintln!(
            "For phone control on a trusted network, restart with this computer’s private address, for example --listen 192.168.1.20:{}",
            controller_listen.port()
        );
    } else {
        eprintln!(
            "Open {} on the same trusted network. Anyone who can reach this address can control playback without signing in.",
            options.base_url
        );
    }
    let result = tokio::select! {
        result = controller::run(options, requests, state, captures, cec, clients) => result.context("Playback controller stopped"),
        result = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()) => result.context("HTTP listener stopped"),
    };
    if let Some(updater) = updater {
        updater.abort();
    }
    result
}

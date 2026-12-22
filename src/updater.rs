mod artifact;
mod runtime;

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{PermissionsExt, symlink},
    },
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tempfile::{NamedTempFile, TempDir};

use self::runtime::Runtime;

const PROGRESS: &str = "updater.json";
const BUNDLE: &str = "bundle.json";
const VERSIONS: &str = "versions";
const CHECK_INTERVAL: u64 = 6 * 60 * 60;
const RETIRE_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

type Version = [u32; 4];

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Progress {
    source: String,
    etag: Option<String>,
    last_check: Option<u64>,
    next_check: u64,
    failures: u32,
    high_water: Version,
    error: String,
    quarantined: BTreeMap<String, String>,
    rollback_from: Option<String>,
    rollback_reason: String,
}

#[derive(Deserialize, Serialize)]
struct Bundle {
    version: String,
    previous: Option<String>,
    runtime: Runtime,
    portable: bool,
}

struct Installed {
    id: String,
    dir: PathBuf,
    bundle: Bundle,
}

struct Selection {
    repo: &'static str,
    pin: Option<String>,
}

impl Selection {
    fn from_env() -> Result<Self> {
        let repo = match std::env::var("LINEUP_YTDLP_CHANNEL").as_deref() {
            Ok("stable") => artifact::STABLE,
            Ok("nightly") | Err(std::env::VarError::NotPresent) => artifact::NIGHTLY,
            _ => bail!("LINEUP_YTDLP_CHANNEL must be nightly or stable"),
        };
        let pin = match std::env::var("LINEUP_YTDLP_PIN") {
            Ok(pin) => {
                parse_version(&pin)?;
                Some(pin)
            }
            Err(std::env::VarError::NotPresent) => None,
            Err(err) => return Err(err).context("read LINEUP_YTDLP_PIN"),
        };
        Ok(Self { repo, pin })
    }

    fn key(&self) -> String {
        format!("{}@{}", self.repo, self.pin.as_deref().unwrap_or("latest"))
    }
}

fn parse_version(tag: &str) -> Result<Version> {
    let mut parts = tag.split('.');
    let year = parts.next().filter(|s| s.len() == 4);
    let month = parts.next().filter(|s| s.len() == 2);
    let day = parts.next().filter(|s| s.len() == 2);
    let number = |part: &str| {
        if part.bytes().all(|c| c.is_ascii_digit()) {
            part.parse::<u32>().ok()
        } else {
            None
        }
    };
    let (Some(year), Some(month), Some(day)) = (
        year.and_then(number),
        month.and_then(number),
        day.and_then(number),
    ) else {
        bail!("invalid yt-dlp release tag");
    };
    let rev = match parts.next() {
        None => 0,
        Some(s) if (1..=6).contains(&s.len()) => {
            number(s).context("invalid yt-dlp release revision")?
        }
        _ => bail!("invalid yt-dlp release revision"),
    };
    ensure!(
        (1..=12).contains(&month) && (1..=31).contains(&day) && parts.next().is_none(),
        "invalid yt-dlp release tag"
    );
    Ok([year, month, day, rev])
}

/// Run one maintenance pass. A forced check bypasses the schedule, not verification or quarantine.
pub async fn update(dir: &Path, force: bool) -> Result<()> {
    fs::create_dir_all(dir)?;
    let dir = fs::canonicalize(dir)?;
    let Some(_lock) = try_lock(&dir)? else {
        return Ok(());
    };
    let mut progress = read_json::<Progress>(&dir.join(PROGRESS))?.unwrap_or_default();
    let now = unix_now();
    let selection = Selection::from_env();
    if let Ok(selection) = &selection
        && !force
        && progress.rollback_from.is_none()
        && progress.source == selection.key()
        && progress.last_check.is_some_and(|last| last <= now)
        && now < progress.next_check
    {
        return Ok(());
    }
    progress.last_check = Some(now);
    let result = match selection {
        Ok(selection) => {
            if progress.source != selection.key() {
                progress.source = selection.key();
                progress.etag = None;
                progress.failures = 0;
            }
            update_locked(&dir, &mut progress, &selection, force).await
        }
        Err(err) => Err(err),
    };
    let after = unix_now();
    match &result {
        Ok(()) => {
            progress.failures = 0;
            progress.error.clear();
            // Base freshness on the start of the attempt, as a systemd timer might.
            progress.next_check = now + CHECK_INTERVAL - rand::random_range(1..=300);
        }
        Err(err) => {
            progress.failures = progress.failures.saturating_add(1);
            progress.error = format!("{err:#}");
            progress.next_check =
                after + retry_delay(progress.failures) + rand::random_range(0..=30);
        }
    }
    let saved = write_json(&dir, PROGRESS, &progress).context("save tool updater status");
    match result {
        Err(err) if saved.is_err() => Err(err).context(saved.unwrap_err()),
        Err(err) => Err(err),
        Ok(()) => saved,
    }
}

async fn update_locked(
    dir: &Path,
    progress: &mut Progress,
    selection: &Selection,
    force: bool,
) -> Result<()> {
    let versions = dir.join(VERSIONS);
    fs::create_dir_all(&versions)?;
    // Recover abandoned staging before writing large files; a different update cannot be active.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".lineup-stage-")
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    let stage = make_stage(dir)?;
    let mut current = active(dir)?;
    let healthy = repair_current(dir, &stage, progress, &mut current).await?;
    progress.rollback_from = None;
    prune_versions(&versions, current.as_ref());

    let needs_refresh = current
        .as_ref()
        .is_some_and(|installed| installed.bundle.runtime.needs_refresh());
    let client = artifact::client()?;
    let etag = if healthy && !force && !needs_refresh {
        progress.etag.as_deref()
    } else {
        None
    };
    let Some((release, next_etag)) =
        artifact::release(&client, selection.repo, selection.pin.as_deref(), etag).await?
    else {
        return Ok(());
    };
    let version = &release.tag_name;
    let key = parse_version(version)?;
    ensure!(
        selection.pin.as_ref().is_none_or(|pin| pin == version),
        "upstream release did not match the configured pin"
    );
    if let Some(reason) = progress.quarantined.get(version) {
        ensure!(healthy, "yt-dlp {version} is quarantined: {reason}");
        progress.etag = next_etag;
        return Ok(());
    }
    let same_release = current
        .as_ref()
        .filter(|installed| healthy && installed.bundle.version == *version);
    ensure!(
        key >= progress.high_water || same_release.is_some(),
        "refusing an unexpected yt-dlp downgrade to {version}"
    );
    let host = runtime::Host::new(stage.path());
    let Some(asset) = replacement_asset(
        &release,
        &host,
        same_release.filter(|_| !needs_refresh),
        force,
    )
    .await?
    else {
        progress.etag = next_etag;
        return Ok(());
    };

    let bundle_dir = stage.path().join("bundle");
    fs::create_dir(&bundle_dir)?;
    artifact::fetch_ytdlp(
        &client,
        selection.repo,
        &release,
        asset,
        stage.path(),
        &bundle_dir,
    )
    .await?;
    let runtime = runtime::install(
        &client,
        current
            .as_ref()
            .map(|item| (item.dir.as_path(), &item.bundle.runtime)),
        &host,
        &bundle_dir,
    )
    .await?;
    let portable = asset == "yt-dlp";
    if let Err(error) = runtime::check_ytdlp(&bundle_dir, &stage, version, portable).await {
        // Missing space or permissions are local problems, not evidence of a bad release.
        if error.downcast_ref::<io::Error>().is_none() {
            progress
                .quarantined
                .insert(version.clone(), format!("{error:#}"));
        }
        return Err(error)
            .with_context(|| format!("yt-dlp {version} failed its pre-activation check"));
    }
    let bundle = Bundle {
        version: version.clone(),
        previous: current
            .as_ref()
            .filter(|_| healthy)
            .map(|installed| installed.id.clone()),
        runtime,
        portable,
    };
    write_json(&bundle_dir, BUNDLE, &bundle)?;
    fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o755))?;
    sync_dirs(&bundle_dir)?;
    let nonce = stage
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(".lineup-stage-"))
        .context("invalid staging directory name")?;
    let id = format!("{version}-{nonce}");
    fs::rename(&bundle_dir, versions.join(&id))?;
    File::open(&versions)?.sync_all()?;
    activate(dir, &stage, &id, current.as_ref())?;
    progress.etag = next_etag;
    progress.high_water = progress.high_water.max(key);
    progress
        .quarantined
        .retain(|version, _| parse_version(version).is_ok_and(|v| v >= key));
    progress.rollback_reason.clear();
    Ok(())
}

async fn replacement_asset(
    release: &artifact::Release,
    host: &runtime::Host<'_>,
    up_to_date: Option<&Installed>,
    force: bool,
) -> Result<Option<&'static str>> {
    // Existing manifests distinguish the portable Python launcher, but not the
    // native layouts. Only onedir installs have the adjacent PyInstaller files.
    if up_to_date.is_some_and(|installed| {
        !force || installed.bundle.portable || installed.dir.join(artifact::YTDLP_INTERNAL).is_dir()
    }) {
        return Ok(None);
    }
    runtime::choose_asset(release, host, up_to_date.is_some()).await
}

fn retry_delay(failures: u32) -> u64 {
    (60_u64 << failures.saturating_sub(1).min(9)).min(CHECK_INTERVAL - 30)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn try_lock(dir: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".update.lock"))?;
    loop {
        // Lock follows the open file descriptor and is released on close, even after a crash.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::WouldBlock => return Ok(None),
            io::ErrorKind::Interrupted => continue,
            _ => return Err(err).context("lock tool updater"),
        }
    }
}

fn make_stage(dir: &Path) -> Result<TempDir> {
    Ok(tempfile::Builder::new()
        .prefix(".lineup-stage-")
        .tempdir_in(dir)?)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))?,
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn write_json(dir: &Path, name: &str, data: &impl Serialize) -> Result<()> {
    let mut temp = NamedTempFile::new_in(dir)?;
    serde_json::to_writer(temp.as_file_mut(), data)?;
    temp.as_file_mut().flush()?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    temp.as_file().sync_all()?;
    temp.persist(dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.split_once('-').is_some_and(|(version, nonce)| {
        parse_version(version).is_ok()
            && nonce.len() == 6
            && nonce.bytes().all(|c| c.is_ascii_alphanumeric())
    })
}

fn get_bundle(dir: &Path, id: &str) -> Result<Option<Installed>> {
    ensure!(valid_id(id), "invalid tool version directory name");
    let dir = dir.join(VERSIONS).join(id);
    let Some(bundle) = read_json::<Bundle>(&dir.join(BUNDLE))? else {
        return Ok(None);
    };
    ensure!(
        id.starts_with(&format!("{}-", bundle.version)),
        "tool version directory disagrees with its manifest"
    );
    Ok(Some(Installed {
        id: id.to_owned(),
        dir,
        bundle,
    }))
}

fn active(dir: &Path) -> Result<Option<Installed>> {
    let target = match fs::read_link(dir.join("current")) {
        Ok(target) => target,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("read current tool version pointer"),
    };
    let mut components = target.components();
    ensure!(
        components.next() == Some(Component::Normal(VERSIONS.as_ref())),
        "unsafe current tool version pointer"
    );
    let Some(Component::Normal(id)) = components.next() else {
        bail!("invalid current tool version pointer")
    };
    ensure!(
        components.next().is_none(),
        "invalid current tool version pointer"
    );
    let id = id
        .to_str()
        .context("invalid current version directory name")?;
    Ok(Some(
        get_bundle(dir, id)?.context("current tool version has no manifest")?,
    ))
}

fn previous(dir: &Path, current: &Installed) -> Result<Option<Installed>> {
    let Some(id) = &current.bundle.previous else {
        return Ok(None);
    };
    ensure!(id != &current.id, "invalid previous tool version pointer");
    get_bundle(dir, id)
}

async fn check_installed(installed: &Installed, stage: &TempDir) -> Result<()> {
    runtime::check_installed_js(&installed.bundle.runtime, &installed.dir, stage.path()).await?;
    runtime::check_ytdlp(
        &installed.dir,
        stage,
        &installed.bundle.version,
        installed.bundle.portable,
    )
    .await
}

async fn repair_current(
    dir: &Path,
    stage: &TempDir,
    progress: &mut Progress,
    current: &mut Option<Installed>,
) -> Result<bool> {
    let Some(installed) = current.as_ref() else {
        return Ok(false);
    };
    progress.high_water = progress
        .high_water
        .max(parse_version(&installed.bundle.version)?);
    let pending = progress.rollback_from.as_ref() == Some(&installed.id);
    let reason = if pending {
        progress.rollback_reason.clone()
    } else {
        match check_installed(installed, stage).await {
            Ok(()) => return Ok(true),
            Err(error) => format!("startup check failed: {error:#}"),
        }
    };
    let fallback = async {
        let previous = previous(dir, installed)?.context("no previous tool version available")?;
        check_installed(&previous, stage).await?;
        Ok::<_, anyhow::Error>(previous)
    }
    .await;
    match fallback {
        Ok(previous) => {
            roll_back(dir, stage, progress, installed, &previous, reason)?;
            *current = Some(previous);
            Ok(true)
        }
        // An interrupted rollback must finish before considering any release.
        Err(error) if pending => {
            Err(error).context("cannot finish rollback: the previous tool version is not usable")
        }
        // A broken historical manifest or install must not prevent repair
        // using a verified release when there is no recorded rollback intent.
        Err(_) => Ok(false),
    }
}

fn sync_dirs(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_dirs(&entry.path())?;
        }
    }
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn activate(dir: &Path, stage: &TempDir, id: &str, retiring: Option<&Installed>) -> Result<()> {
    let link = stage.path().join("next-current");
    symlink(Path::new(VERSIONS).join(id), &link)?;
    if let Some(retiring) = retiring {
        // Bound disk use without removing the directory from under jobs that held the old path.
        let file = File::open(&retiring.dir)?;
        file.set_modified(SystemTime::now())?;
        file.sync_all()?;
    }
    fs::rename(link, dir.join("current"))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn prune_versions(versions: &Path, current: Option<&Installed>) {
    let Ok(entries) = fs::read_dir(versions) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| valid_id(id)) else {
            continue;
        };
        if current.is_some_and(|item| id == item.id || item.bundle.previous.as_deref() == Some(id))
        {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|mtime| mtime.elapsed().is_ok_and(|age| age >= RETIRE_GRACE))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn roll_back(
    dir: &Path,
    stage: &TempDir,
    progress: &mut Progress,
    current: &Installed,
    previous: &Installed,
    reason: String,
) -> Result<()> {
    progress.rollback_reason = reason;
    progress.rollback_from = Some(current.id.clone());
    progress.quarantined.insert(
        current.bundle.version.clone(),
        progress.rollback_reason.clone(),
    );
    progress.high_water = progress
        .high_water
        .max(parse_version(&current.bundle.version)?);
    // Record the rollback intent before moving the pointer. The next update can finish it
    // if interrupted; the rejected build cannot be reselected by an unattended check.
    write_json(dir, PROGRESS, progress)?;
    activate(dir, stage, &previous.id, Some(current))?;
    progress.rollback_from = None;
    write_json(dir, PROGRESS, progress)
}

/// Roll back after an administrator or playback supervisor confirms a regression.
pub fn rollback(dir: &Path) -> Result<()> {
    let _lock = try_lock(dir)?.context("tool update is already in progress")?;
    let current = active(dir)?.context("no active tool version to roll back")?;
    let previous = previous(dir, &current)?.context("no previous tool version available")?;
    ensure!(
        previous.dir.join("yt-dlp").is_file()
            && previous.dir.join(previous.bundle.runtime.name()).is_file(),
        "previous tool installation is incomplete"
    );
    let mut progress = read_json::<Progress>(&dir.join(PROGRESS))?.unwrap_or_default();
    let reason = format!(
        "Rolled back yt-dlp {} to {}",
        current.bundle.version, previous.bundle.version
    );
    let stage = make_stage(dir)?;
    roll_back(dir, &stage, &mut progress, &current, &previous, reason)
}

/// Read-only diagnostics; this never starts a subprocess or waits for the updater lock.
pub fn status(dir: &Path) -> Value {
    let (installed, active_error) = match active(dir) {
        Ok(installed) => (installed, String::new()),
        Err(err) => (None, format!("{err:#}")),
    };
    let (progress, state_error) = match read_json::<Progress>(&dir.join(PROGRESS)) {
        Ok(progress) => (progress.unwrap_or_default(), String::new()),
        Err(err) => (Progress::default(), format!("{err:#}")),
    };
    let version = installed
        .as_ref()
        .map_or("", |item| item.bundle.version.as_str());
    let usable = installed.as_ref().is_some_and(|item| {
        item.dir.join("yt-dlp").is_file() && item.dir.join(item.bundle.runtime.name()).is_file()
    });
    let error = if !active_error.is_empty() {
        active_error
    } else if !state_error.is_empty() {
        state_error
    } else if installed.is_some() && !usable {
        "Current tool installation is incomplete".into()
    } else {
        progress.error
    };
    let state = if usable {
        "ready"
    } else if error.is_empty() {
        "missing"
    } else {
        "error"
    };
    json!({
        "status": state, "version": version, "error": error,
        "last_check": progress.last_check,
        "next_retry": (progress.next_check > 0).then_some(progress.next_check),
        "rollback_reason": progress.rollback_reason,
    })
}

#[cfg(test)]
mod tests;

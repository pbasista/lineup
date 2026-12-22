use std::{
    fs::{self, File},
    io::Read,
    os::unix::{
        fs::{MetadataExt, symlink},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::OnceCell,
    time::timeout,
};

use super::artifact::{self, DENO_VERSION, Release};

const SYSTEM_PATH: &str = "/usr/bin:/bin";
const MAX_OUTPUT: u64 = 64 * 1024;
const PROBE_CODE: &str = "console.log(JSON.stringify({lineup: 42}))";
type Version = (u32, u32, u32);

pub(super) struct Host<'a> {
    scratch: &'a Path,
    glibc: OnceCell<Option<Version>>,
}

impl<'a> Host<'a> {
    pub(super) fn new(scratch: &'a Path) -> Self {
        Self {
            scratch,
            glibc: OnceCell::new(),
        }
    }

    async fn glibc(&self) -> Option<Version> {
        *self.glibc.get_or_init(|| glibc_version(self.scratch)).await
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Runtime {
    SystemDeno,
    SystemNode,
    ManagedDeno(String),
}

impl Runtime {
    pub fn name(&self) -> &'static str {
        match self {
            Self::SystemNode => "node",
            _ => "deno",
        }
    }

    pub fn needs_refresh(&self) -> bool {
        matches!(self, Self::ManagedDeno(version) if version != DENO_VERSION)
    }

    pub fn is_current_pin(&self) -> bool {
        matches!(self, Self::ManagedDeno(version) if version == DENO_VERSION)
    }
}

fn version(text: &str) -> Option<Version> {
    let mut parts = text.trim().split('.');
    let result = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    );
    parts.next().is_none().then_some(result)
}

fn trusted_path(path: &Path) -> Option<PathBuf> {
    // Check the link's original parent and destination. Updater and playback must not
    // execute a PATH entry that either service identity can replace.
    let original_parent = path.parent()?;
    let path = path.canonicalize().ok()?;
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
        return None;
    }
    for entry in path.ancestors().chain(original_parent.ancestors()) {
        let metadata = entry.metadata().ok()?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return None;
        }
    }
    Some(path)
}

fn system_tool(name: &str) -> Option<PathBuf> {
    SYSTEM_PATH
        .split(':')
        .chain(["/usr/local/bin"])
        .find_map(|dir| trusted_path(&Path::new(dir).join(name)))
}

#[cfg(target_env = "gnu")]
async fn glibc_version(_: &Path) -> Option<Version> {
    use std::ffi::CStr;
    unsafe extern "C" {
        fn gnu_get_libc_version() -> *const libc::c_char;
    }
    // The string is statically owned by glibc for the lifetime of the process.
    version(
        unsafe { CStr::from_ptr(gnu_get_libc_version()) }
            .to_str()
            .ok()?,
    )
}

#[cfg(not(target_env = "gnu"))]
async fn glibc_version(scratch: &Path) -> Option<Version> {
    // The Rust executable's libc is not necessarily the host's. Require the
    // loader used by the upstream archives before consulting a host executable.
    let interpreter = match (std::env::consts::ARCH, usize::BITS) {
        ("x86_64", 64) => "/lib64/ld-linux-x86-64.so.2",
        ("aarch64", 64) => "/lib/ld-linux-aarch64.so.1",
        ("arm", 32) if cfg!(target_abi = "eabihf") => "/lib/ld-linux-armhf.so.3",
        _ => return None,
    };
    check_elf(&trusted_path(Path::new(interpreter))?).ok()?;

    for (name, args) in [
        ("getconf", &["GNU_LIBC_VERSION"][..]),
        (
            "python3",
            &[
                "-I",
                "-S",
                "-c",
                "import os; print(os.confstr('CS_GNU_LIBC_VERSION') or '')",
            ],
        ),
    ] {
        // A 64-bit tool on a multiarch system cannot report the 32-bit libc.
        let tool = SYSTEM_PATH
            .split(':')
            .filter_map(|dir| trusted_path(&Path::new(dir).join(name)))
            .find(|path| check_elf(path).is_ok());
        if let Some(tool) = tool
            && let Ok(text) = probe(&tool, args, scratch).await
            && let Some(glibc) = parse_glibc_report(&text)
        {
            return Some(glibc);
        }
    }
    None
}

#[cfg(any(not(target_env = "gnu"), test))]
fn parse_glibc_report(text: &str) -> Option<Version> {
    let report = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .strip_prefix("glibc ")?;
    if !report.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return None;
    }
    version(report)
}

#[cfg(all(target_arch = "arm", target_abi = "eabihf"))]
fn armv7_hard_float() -> bool {
    // AT_PLATFORM describes the CPU visible to this 32-bit process, not the kernel's uname.
    let platform = unsafe { libc::getauxval(libc::AT_PLATFORM) } as *const libc::c_char;
    !platform.is_null()
        && matches!(
            unsafe { std::ffi::CStr::from_ptr(platform) }.to_bytes(),
            b"v7l" | b"v8l"
        )
}

#[cfg(not(all(target_arch = "arm", target_abi = "eabihf")))]
fn armv7_hard_float() -> bool {
    false
}

async fn musl_supported(scratch: &Path) -> bool {
    if !cfg!(target_env = "musl") {
        return false;
    }
    let arch = std::env::consts::ARCH;
    let Some(loader) = trusted_path(&Path::new("/lib").join(format!("ld-musl-{arch}.so.1"))) else {
        return false;
    };
    // With no executable argument the musl loader prints its version on stderr and exits 1.
    run(&loader, &[], scratch, true)
        .await
        .is_ok_and(|(_, text)| {
            text.lines().any(|line| {
                line.strip_prefix("Version ")
                    .and_then(version)
                    .is_some_and(|v| v >= (1, 2, 0))
            })
        })
}

pub(super) async fn choose_asset(
    release: &Release,
    host: &Host<'_>,
    onedir_only: bool,
) -> Result<Option<&'static str>> {
    let glibc = host.glibc().await;
    let armv7 = armv7_hard_float();
    let native = match (std::env::consts::ARCH, usize::BITS) {
        ("aarch64", 64) if glibc >= Some((2, 17, 0)) => {
            Some(("yt-dlp_linux_aarch64.zip", Some("yt-dlp_linux_aarch64")))
        }
        ("x86_64", 64) if glibc >= Some((2, 17, 0)) => {
            Some(("yt-dlp_linux.zip", Some("yt-dlp_linux")))
        }
        ("aarch64", 64) if musl_supported(host.scratch).await => Some((
            "yt-dlp_musllinux_aarch64.zip",
            Some("yt-dlp_musllinux_aarch64"),
        )),
        ("x86_64", 64) if musl_supported(host.scratch).await => {
            Some(("yt-dlp_musllinux.zip", Some("yt-dlp_musllinux")))
        }
        ("arm", 32) if armv7 && glibc >= Some((2, 31, 0)) => {
            Some(("yt-dlp_linux_armv7l.zip", None))
        }
        _ => None,
    };
    let asset = match native {
        Some((zip, _)) if release.contains(zip) => return Ok(Some(zip)),
        // Layout-only upgrades must never replace a healthy bundle with another onefile
        // launcher or try a different ABI when the matching archive is not published.
        _ if onedir_only => return Ok(None),
        Some((_, Some(onefile))) => onefile,
        // ARMv7 has neither an upstream onefile nor a musllinux build.
        _ if armv7 => "yt-dlp",
        _ => bail!(
            "no compatible yt-dlp build for this Linux userspace ({}-bit {})",
            usize::BITS,
            std::env::consts::ARCH
        ),
    };
    ensure!(
        release.contains(asset),
        "upstream release has no compatible yt-dlp asset ({asset})"
    );
    if asset == "yt-dlp" {
        let python = ["/usr/bin/python3", "/bin/python3"]
            .into_iter()
            .find_map(|path| trusted_path(Path::new(path)))
            .context("portable yt-dlp requires system Python 3.11 or newer")?;
        let (status, text) = run(&python, &["-I", "--version"], host.scratch, false).await?;
        ensure!(
            status.success()
                && text.trim().strip_prefix("Python ").and_then(version) >= Some((3, 11, 0)),
            "portable yt-dlp requires system Python 3.11 or newer"
        );
    }
    Ok(Some(asset))
}

pub(super) async fn install(
    client: &reqwest::Client,
    previous: Option<(&Path, &Runtime)>,
    host: &Host<'_>,
    bundle: &Path,
) -> Result<Runtime> {
    let stage = host.scratch;
    for runtime in [Runtime::SystemDeno, Runtime::SystemNode] {
        let Some(tool) = system_tool(runtime.name()) else {
            continue;
        };
        if check_js(&runtime, &tool, stage).await.is_ok() {
            symlink(tool, bundle.join(runtime.name()))?;
            return Ok(runtime);
        }
    }
    let arch = std::env::consts::ARCH;
    ensure!(
        usize::BITS == 64
            && matches!(arch, "x86_64" | "aarch64")
            && host.glibc().await >= Some((2, 27, 0)),
        "pinned Deno requires 64-bit x86_64 or aarch64 with glibc 2.27+; install trusted system Deno 2.3+ or Node.js 22+"
    );
    let runtime = Runtime::ManagedDeno(DENO_VERSION.to_owned());
    let deno = bundle.join("deno");
    if let Some((old_bundle, old_runtime)) = previous
        && old_runtime.is_current_pin()
        && check_js(old_runtime, &old_bundle.join("deno"), stage)
            .await
            .is_ok()
    {
        fs::hard_link(old_bundle.join("deno"), &deno)?;
    } else {
        artifact::fetch_deno(client, arch, stage, bundle).await?;
        check_elf(&deno)?;
        check_js(&runtime, &deno, stage)
            .await
            .context("pinned Deno is not usable on this system")?;
    }
    Ok(runtime)
}

async fn check_js(runtime: &Runtime, tool: &Path, scratch: &Path) -> Result<()> {
    let output = probe(tool, &["--version"], scratch).await?;
    let reported = output.lines().next().unwrap_or("");
    let args: &[&str] = match runtime {
        Runtime::SystemNode => {
            ensure!(
                reported.strip_prefix('v').and_then(version) >= Some((22, 0, 0)),
                "Node.js 22 or newer is required"
            );
            &["-e", PROBE_CODE]
        }
        _ => {
            let reported = reported
                .strip_prefix("deno ")
                .and_then(|line| line.split_whitespace().next());
            match runtime {
                Runtime::ManagedDeno(expected) => ensure!(
                    reported == Some(expected.as_str()),
                    "Deno reported a different version than expected"
                ),
                _ => ensure!(
                    reported.and_then(version) >= Some((2, 3, 0)),
                    "Deno 2.3 or newer is required"
                ),
            }
            &[
                "eval",
                "--no-config",
                "--no-lock",
                "--cached-only",
                PROBE_CODE,
            ]
        }
    };
    let output = probe(tool, args, scratch).await?;
    let value: serde_json::Value =
        serde_json::from_str(&output).context("invalid JavaScript runtime smoke output")?;
    ensure!(
        value.get("lineup").and_then(serde_json::Value::as_u64) == Some(42),
        "incorrect JavaScript runtime smoke output"
    );
    Ok(())
}

fn check_elf(path: &Path) -> Result<()> {
    let (class, machine) = match std::env::consts::ARCH {
        "aarch64" => (2, 183u16),
        "x86_64" => (2, 62),
        "arm" => (1, 40),
        _ => bail!("unsupported target architecture"),
    };
    let mut elf = [0; 20];
    let mut file = File::open(path)?;
    file.read_exact(&mut elf)?;
    ensure!(
        &elf[..4] == b"\x7fELF"
            && elf[4] == class
            && elf[5] == 1
            && elf[18..20] == machine.to_le_bytes(),
        "downloaded executable does not match the Linux userspace ABI"
    );
    if cfg!(all(target_arch = "arm", target_abi = "eabihf")) {
        let mut rest = [0; 20];
        file.read_exact(&mut rest)?;
        // ELF32 e_flags is at offset 36. Require the hard-float ABI, not armel.
        let flags = u32::from_le_bytes(rest[16..].try_into().unwrap());
        ensure!(
            flags & 0x600 == 0x400,
            "executable does not match the ARM hard-float userspace ABI"
        );
    }
    Ok(())
}

pub(super) async fn check_ytdlp(
    bundle: &Path,
    scratch: &TempDir,
    version: &str,
    portable: bool,
) -> Result<()> {
    let tool = bundle.join("yt-dlp");
    if !portable {
        check_elf(&tool)?;
    }
    let args = [
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-remote-components",
        "--no-update",
    ];
    let output = probe(
        &tool,
        &[args.as_slice(), &["--version"]].concat(),
        scratch.path(),
    )
    .await?;
    ensure!(
        output.trim() == version,
        "yt-dlp reported a different version than the signed release asset"
    );
    // The generic direct-file extractor exercises structured output without any network,
    // credentials, cookies, or ffmpeg. In simulate mode it does not decode the fixture.
    let fixture = scratch.path().join("probe.mp4");
    fs::write(
        &fixture,
        b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom",
    )?;
    let url = reqwest::Url::from_file_path(fixture)
        .map_err(|_| anyhow::anyhow!("invalid smoke fixture path"))?;
    let output = probe(
        &tool,
        &[
            args.as_slice(),
            &[
                "--enable-file-urls",
                "--simulate",
                "--dump-single-json",
                "--",
                url.as_str(),
            ],
        ]
        .concat(),
        scratch.path(),
    )
    .await?;
    let value: serde_json::Value =
        serde_json::from_str(&output).context("invalid yt-dlp structured smoke output")?;
    ensure!(
        value["ext"] == "mp4" && value["url"] == url.as_str(),
        "incorrect yt-dlp structured smoke output"
    );
    Ok(())
}

pub(super) async fn check_installed_js(
    runtime: &Runtime,
    dir: &Path,
    scratch: &Path,
) -> Result<()> {
    let path = dir.join(runtime.name());
    let tool = match runtime {
        Runtime::ManagedDeno(_) => path,
        _ => {
            let system = fs::read_link(path)?;
            trusted_path(&system).context(
                "the configured system JavaScript runtime is no longer trusted or installed",
            )?
        }
    };
    check_js(runtime, &tool, scratch).await
}

async fn probe(path: &Path, args: &[&str], scratch: &Path) -> Result<String> {
    let (status, text) = run(path, args, scratch, false).await?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    ensure!(
        status.success(),
        "{name} compatibility probe failed ({status}{})",
        status
            .signal()
            .map_or_else(String::new, |sig| format!(", signal {sig}"))
    );
    Ok(text)
}

struct ProbeProcess(Child);

impl Drop for ProbeProcess {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            // PyInstaller onefile launchers have a child that also holds the
            // pipe and scratch directory. Cancel the whole probe, not just its launcher.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
    }
}

async fn read_probe_output(reader: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    reader.take(MAX_OUTPUT + 1).read_to_end(&mut output).await?;
    ensure!(
        output.len() as u64 <= MAX_OUTPUT,
        "compatibility probe output exceeded its limit"
    );
    Ok(output)
}

async fn run(
    path: &Path,
    args: &[&str],
    scratch: &Path,
    stderr: bool,
) -> Result<(ExitStatus, String)> {
    let mut command = Command::new(path);
    command
        .args(args)
        .current_dir(scratch)
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("HOME", scratch)
        .env("TMPDIR", scratch)
        .env("XDG_CONFIG_HOME", scratch)
        .env("XDG_CACHE_HOME", scratch)
        .env("DENO_NO_UPDATE_CHECK", "1")
        .env("PYTHONSAFEPATH", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    if stderr {
        command.stdout(Stdio::null()).stderr(Stdio::piped());
    } else {
        command.stdout(Stdio::piped()).stderr(Stdio::null());
    }
    // The maintenance unit runs as an unprivileged user; do not allow exec to gain privileges.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = ProbeProcess(
        command
            .spawn()
            .with_context(|| format!("launch {} compatibility probe", path.display()))?,
    );
    let (status, output) = timeout(Duration::from_secs(30), async {
        let output = if stderr {
            read_probe_output(child.0.stderr.take().expect("piped probe stderr")).await?
        } else {
            read_probe_output(child.0.stdout.take().expect("piped probe stdout")).await?
        };
        Ok::<_, anyhow::Error>((child.0.wait().await?, output))
    })
    .await
    .context("compatibility probe timed out")??;
    Ok((
        status,
        String::from_utf8(output).context("compatibility probe did not return UTF-8")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_glibc_report_requires_one_numeric_version() {
        for (report, expected) in [
            ("glibc 2.17\n", Some((2, 17, 0))),
            ("glibc 2.39.1", Some((2, 39, 1))),
            ("musl 1.2.5\n", None),
            ("glibc 2.39\nother output\n", None),
            ("glibc 2.+39\n", None),
            ("glibc 2.39.0.1\n", None),
            ("glibc 2.4294967296\n", None),
        ] {
            assert_eq!(parse_glibc_report(report), expected, "{report:?}");
        }
    }

    #[cfg(all(target_arch = "arm", target_abi = "eabihf"))]
    #[test]
    fn soft_float_arm_elf_is_not_a_compatible_host_tool() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("armel");
        let mut header = [0; 40];
        header[..6].copy_from_slice(b"\x7fELF\x01\x01");
        header[18..20].copy_from_slice(&40u16.to_le_bytes());
        header[36..40].copy_from_slice(&0x0500_0200u32.to_le_bytes());
        fs::write(&executable, header).unwrap();
        assert!(
            check_elf(&executable)
                .unwrap_err()
                .to_string()
                .contains("hard-float")
        );
    }

    #[test]
    fn foreign_elf_is_rejected_before_it_can_be_run() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("wrong-abi");
        let mut header = [0; 20];
        header[..6].copy_from_slice(b"\x7fELF\x02\x01");
        // RISC-V is not one of the architectures for which we provision binaries.
        header[18..20].copy_from_slice(&243u16.to_le_bytes());
        fs::write(&executable, header).unwrap();
        assert!(
            check_elf(&executable)
                .unwrap_err()
                .to_string()
                .contains("userspace ABI")
        );
    }
}

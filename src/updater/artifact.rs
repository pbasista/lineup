use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::{Component, Path},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use pgp::{
    composed::{Deserializable, DetachedSignature, SignedPublicKey},
    crypto::hash::HashAlgorithm,
    packet::SignatureType,
};
use reqwest::{Client, Response, StatusCode, Url, header, redirect};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub(super) const NIGHTLY: &str = "yt-dlp/yt-dlp-nightly-builds";
pub(super) const STABLE: &str = "yt-dlp/yt-dlp";
pub(super) const DENO_VERSION: &str = "2.9.9";
pub(super) const YTDLP_INTERNAL: &str = "_internal";
const DENO: &str = "denoland/deno";
const SUMS: &str = "SHA2-256SUMS";
const SIGNATURE: &str = "SHA2-256SUMS.sig";
const MAX_YTDLP: u64 = 64 * 1024 * 1024;
const MAX_SUMS: usize = 32 * 1024;
const MAX_SIGNATURE: usize = 8 * 1024;
const MAX_EXPANDED: u64 = 160 * 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct Release {
    pub tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
}

impl Release {
    pub fn contains(&self, name: &str) -> bool {
        self.assets.iter().any(|asset| asset.name == name)
    }

    fn size(&self, name: &str, limit: u64) -> Result<u64> {
        let mut matches = self.assets.iter().filter(|asset| asset.name == name);
        let asset = matches
            .next()
            .with_context(|| format!("release does not publish {name}"))?;
        ensure!(
            matches.next().is_none() && (1..=limit).contains(&asset.size),
            "invalid release asset: {name}"
        );
        Ok(asset.size)
    }
}

fn asset_url(repo: &str, tag: &str, asset: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{tag}/{asset}")
}

fn github_asset_redirect(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
        )
        && url.path().starts_with("/github-production-release-asset")
}

pub(super) fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("lineup/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .no_proxy()
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(180))
        .redirect(redirect::Policy::custom(|hop| {
            if hop.previous().len() == 1
                && hop.previous()[0].host_str() == Some("github.com")
                && github_asset_redirect(hop.url())
            {
                hop.follow()
            } else {
                hop.error("unexpected upstream redirect")
            }
        }))
        .build()?)
}

pub(super) async fn release(
    client: &Client,
    repo: &str,
    pin: Option<&str>,
    etag: Option<&str>,
) -> Result<Option<(Release, Option<String>)>> {
    let selector = pin.map_or_else(|| "latest".to_owned(), |tag| format!("tags/{tag}"));
    let mut request = client
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/{selector}"
        ))
        .timeout(Duration::from_secs(20))
        .header(header::ACCEPT, "application/vnd.github+json");
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let response = request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("check upstream yt-dlp release")?;
    if response.status() == StatusCode::NOT_MODIFIED {
        ensure!(etag.is_some(), "unexpected HTTP 304 from GitHub");
        return Ok(None);
    }
    let next_etag = response
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = bounded_bytes(response, 512 * 1024)
        .await
        .context("read GitHub release metadata")?;
    Ok(Some((serde_json::from_slice(&bytes)?, next_etag)))
}

async fn bounded_bytes(response: Response, max: usize) -> Result<Vec<u8>> {
    let mut response = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response
            .content_length()
            .is_none_or(|size| size <= max as u64),
        "upstream response too large"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            chunk.len() <= max - bytes.len(),
            "upstream response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn verify_signature(sums: &[u8], signature: &[u8]) -> Result<()> {
    // Upstream primary signing key: AC0C BBE6 848D 6A87 3464 AF4E 57CF 6593 3B5A 7581.
    let (key, _) = SignedPublicKey::from_string(include_str!("yt-dlp-public.asc"))
        .context("read pinned yt-dlp signing key")?;
    let (signature, _) = DetachedSignature::from_reader_single(signature)
        .context("read yt-dlp checksum signature")?;
    ensure!(
        signature.signature.typ() == Some(SignatureType::Binary)
            && matches!(
                signature.signature.hash_alg(),
                Some(HashAlgorithm::Sha256 | HashAlgorithm::Sha384 | HashAlgorithm::Sha512)
            ),
        "unexpected yt-dlp signature type or digest algorithm"
    );
    signature
        .verify(&key.primary_key, sums)
        .context("yt-dlp checksum signature verification failed")
}

fn digest(text: &str) -> Result<[u8; 32]> {
    ensure!(
        text.len() == 64 && text.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid SHA-256 digest"
    );
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
    }
    Ok(bytes)
}

fn signed_digest(sums: &[u8], asset: &str) -> Result<[u8; 32]> {
    let mut expected = None;
    for line in std::str::from_utf8(sums)?.lines() {
        // GNU sha256sum uses a space plus a mode marker (' ' or '*').
        if let Some((hash, name)) = line.split_once("  ").or_else(|| line.split_once(" *"))
            && name == asset
        {
            ensure!(expected.is_none(), "duplicate checksum for {asset}");
            expected = Some(digest(hash)?);
        }
    }
    expected.with_context(|| format!("no signed SHA-256 checksum for {asset}"))
}

async fn verified_download(
    client: &Client,
    url: String,
    path: &Path,
    size: u64,
    sha256: [u8; 32],
) -> Result<()> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        response
            .content_length()
            .is_none_or(|length| length == size),
        "upstream asset length differs from expected size"
    );
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    let mut hasher = Sha256::new();
    let mut received = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        received += chunk.len() as u64;
        ensure!(received <= size, "upstream asset exceeds expected size");
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    ensure!(received == size, "upstream asset was truncated");
    ensure!(
        matches_digest(hasher, sha256),
        "upstream asset SHA-256 mismatch"
    );
    // Finish Tokio's buffered writes before opening the asset for unpacking
    // or installation. Only the files that are published need to be fsynced.
    file.flush().await?;
    Ok(())
}

fn matches_digest(hasher: Sha256, expected: [u8; 32]) -> bool {
    let actual: [u8; 32] = hasher.finalize().into();
    actual == expected
}

pub(super) async fn fetch_ytdlp(
    client: &Client,
    repo: &str,
    release: &Release,
    asset: &str,
    stage: &Path,
    bundle: &Path,
) -> Result<()> {
    let tag = &release.tag_name;
    let size = release.size(asset, MAX_YTDLP)?;
    release.size(SUMS, MAX_SUMS as u64)?;
    release.size(SIGNATURE, MAX_SIGNATURE as u64)?;
    let metadata = |name, limit| async move {
        let response = client
            .get(asset_url(repo, tag, name))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        bounded_bytes(response, limit).await
    };
    let (sums, signature) =
        tokio::try_join!(metadata(SUMS, MAX_SUMS), metadata(SIGNATURE, MAX_SIGNATURE))
            .context("fetch signed yt-dlp checksums")?;
    verify_signature(&sums, &signature)?;
    let expected = signed_digest(&sums, asset)?;
    let executable = bundle.join("yt-dlp");
    let url = asset_url(repo, tag, asset);
    if let Some(launcher) = asset.strip_suffix(".zip") {
        let archive = stage.join("yt-dlp.zip");
        verified_download(client, url, &archive, size, expected)
            .await
            .with_context(|| format!("verify {asset}"))?;
        unpack(&archive, bundle, ZipLayout::YtDlp(launcher))?;
        // Release the compressed archive before staging a replacement runtime.
        let _ = fs::remove_file(archive);
    } else {
        verified_download(client, url, &executable, size, expected)
            .await
            .with_context(|| format!("verify {asset}"))?;
    }
    set_executable(&executable)?;
    Ok(())
}

pub(super) async fn fetch_deno(
    client: &Client,
    arch: &str,
    stage: &Path,
    bundle: &Path,
) -> Result<()> {
    // Digests from the versioned upstream release and its .sha256sum assets, not a moving URL.
    let (name, size, hash) = match arch {
        "aarch64" => (
            "deno-aarch64-unknown-linux-gnu.zip",
            40_977_444,
            "038787cef2029b4c8260abfea17bbfd7b7af2d62e023d4d629d0006848c36df1",
        ),
        "x86_64" => (
            "deno-x86_64-unknown-linux-gnu.zip",
            43_134_427,
            "96d071a7efe3104f3aab665ea4cfd7be8268a9b0e1ecdb4648b0108da91dd909",
        ),
        _ => anyhow::bail!("no pinned Deno archive for {arch}"),
    };
    let archive = stage.join("deno.zip");
    verified_download(
        client,
        asset_url(DENO, &format!("v{DENO_VERSION}"), name),
        &archive,
        size,
        digest(hash)?,
    )
    .await
    .context("verify pinned Deno archive")?;
    unpack(&archive, bundle, ZipLayout::Deno)?;
    let _ = fs::remove_file(archive);
    set_executable(&bundle.join("deno"))?;
    Ok(())
}

fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let file = File::open(path)?;
    ensure!(file.metadata()?.is_file(), "missing release executable");
    file.set_permissions(fs::Permissions::from_mode(0o555))?;
    file.sync_all()?;
    Ok(())
}

enum ZipLayout<'a> {
    YtDlp(&'a str),
    Deno,
}

fn unpack(path: &Path, dest: &Path, layout: ZipLayout<'_>) -> Result<()> {
    // Official yt-dlp onedir archives contain the suffixed launcher at the
    // root and a sibling _internal tree. PyInstaller locates that tree relative
    // to the launcher, so only the launcher's name changes on installation.
    let (launcher, executable, internal) = match layout {
        ZipLayout::YtDlp(launcher) => (launcher, "yt-dlp", Some(Path::new(YTDLP_INTERNAL))),
        ZipLayout::Deno => ("deno", "deno", None),
    };
    let launcher = Path::new(launcher);
    let mut archive = zip::ZipArchive::new(File::open(path)?)?;
    ensure!(
        (1..=4096).contains(&archive.len()),
        "invalid release ZIP entry count"
    );
    ensure!(
        internal.is_some() || archive.len() == 1,
        "unexpected Deno ZIP contents"
    );
    let mut remaining = MAX_EXPANDED;
    let mut has_launcher = false;
    let mut has_support_files = false;
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        // `enclosed_name` alone can normalize a non-leading `..`; reject it too.
        let name = Path::new(entry.name().trim_end_matches('/'));
        ensure!(
            !entry.name().contains(['\\', '\0', ':'])
                && entry.enclosed_name().is_some()
                && name.components().next().is_some()
                && name.components().all(|c| matches!(c, Component::Normal(_)))
                && !entry.is_symlink(),
            "unsafe release ZIP entry"
        );
        let kind = entry.unix_mode().unwrap_or(0) & 0o170000;
        ensure!(
            kind == 0 || kind == if entry.is_dir() { 0o040000 } else { 0o100000 },
            "unsupported release ZIP file type"
        );
        let out = if name == launcher && !entry.is_dir() {
            has_launcher = true;
            dest.join(executable)
        } else {
            ensure!(
                internal
                    .is_some_and(|dir| name.starts_with(dir) && (name != dir || entry.is_dir())),
                "unexpected release ZIP entry"
            );
            has_support_files |= !entry.is_dir();
            dest.join(name)
        };
        if entry.is_dir() {
            ensure!(entry.size() == 0, "invalid release ZIP directory");
            fs::create_dir_all(out)?;
        } else {
            let size = entry.size();
            ensure!(size <= remaining, "release ZIP expansion exceeds its limit");
            remaining -= size;
            fs::create_dir_all(out.parent().context("missing ZIP parent")?)?;
            let file = OpenOptions::new().write(true).create_new(true).open(out)?;
            let mut writer = BufWriter::new(file);
            let copied = io::copy(&mut entry.take(size + 1), &mut writer)?;
            ensure!(copied == size, "release ZIP entry length mismatch");
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }
    }
    ensure!(has_launcher, "missing release ZIP launcher");
    ensure!(
        internal.is_none() || has_support_files,
        "missing yt-dlp ZIP support files"
    );
    Ok(())
}

#[cfg(test)]
mod tests;

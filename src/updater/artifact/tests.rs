use super::*;

#[test]
fn authentic_upstream_signature_rejects_modified_checksums() {
    // Official nightly 2026.12.14.235905, with the binary signature ASCII-armored.
    let sums = include_bytes!("nightly-sums.txt");
    let signature = include_bytes!("nightly-sums.asc");
    verify_signature(sums, signature).unwrap();
    let mut modified = sums.to_vec();
    modified[0] = b'0';
    assert!(verify_signature(&modified, signature).is_err());
    assert!(verify_signature(sums, &signature[..100]).is_err());
}

#[test]
fn checksum_must_match_exactly_one_asset_and_its_bytes() {
    let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let sums = format!("{hash}  yt-dlp_linux.zip\n{hash} *yt-dlp_linux\n");
    let expected = signed_digest(sums.as_bytes(), "yt-dlp_linux").unwrap();
    assert!(matches_digest(Sha256::new_with_prefix(b"abc"), expected));
    assert!(!matches_digest(Sha256::new_with_prefix(b"abC"), expected));
    assert!(signed_digest(sums.as_bytes(), "yt-dlp").is_err());
    assert!(signed_digest(sums.repeat(2).as_bytes(), "yt-dlp_linux").is_err());
}

#[test]
fn rejects_zip_traversal_links_and_unrelated_paths() {
    for (name, link) in [
        ("../outside", false),
        ("_internal/../../outside", false),
        ("/absolute", false),
        ("_internal/one\\two", false),
        ("_internal/link", true),
        ("deno", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("asset.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        if link {
            zip.add_symlink(name, "../outside", options).unwrap();
        } else {
            zip.start_file(name, options).unwrap();
            zip.write_all(b"unexpected bytes").unwrap();
        }
        zip.finish().unwrap();
        let bundle = dir.path().join("bundle");
        fs::create_dir(&bundle).unwrap();
        assert!(
            unpack(&path, &bundle, ZipLayout::YtDlp("yt-dlp_linux")).is_err(),
            "allowed {name}"
        );
        assert!(!dir.path().join("outside").exists());
        assert!(bundle.read_dir().unwrap().next().is_none());
    }
}

#[test]
fn installs_yt_dlp_launcher_next_to_its_support_tree() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("asset.zip");
    let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.add_directory("_internal/", options).unwrap();
    for (name, bytes) in [
        ("yt-dlp_linux_aarch64", b"launcher".as_slice()),
        ("_internal/libpython3.14.so.1.0", b"library"),
        ("_internal/yt_dlp_ejs/yt/solver.js", b"script"),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    let bundle = dir.path().join("bundle");
    fs::create_dir(&bundle).unwrap();
    unpack(&path, &bundle, ZipLayout::YtDlp("yt-dlp_linux_aarch64")).unwrap();

    assert_eq!(fs::read(bundle.join("yt-dlp")).unwrap(), b"launcher");
    assert_eq!(
        fs::read(bundle.join("_internal/libpython3.14.so.1.0")).unwrap(),
        b"library"
    );
    assert_eq!(
        fs::read(bundle.join("_internal/yt_dlp_ejs/yt/solver.js")).unwrap(),
        b"script"
    );
    assert!(!bundle.join("yt-dlp_linux_aarch64").exists());
}

#[test]
fn release_redirect_cannot_leave_the_upstream_asset_hosts() {
    for url in [
        "http://release-assets.githubusercontent.com/github-production-release-asset/a",
        "https://release-assets.githubusercontent.com@127.0.0.1/github-production-release-asset/a",
        "https://release-assets.githubusercontent.com:8443/github-production-release-asset/a",
        "https://release-assets.githubusercontent.com/unrelated",
        "https://release-assets.githubusercontent.com.example.org/github-production-release-asset/a",
    ] {
        assert!(
            !github_asset_redirect(&Url::parse(url).unwrap()),
            "allowed {url}"
        );
    }
    assert!(github_asset_redirect(
        &Url::parse(
            "https://release-assets.githubusercontent.com/github-production-release-asset/a"
        )
        .unwrap()
    ));
}

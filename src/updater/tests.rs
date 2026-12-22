use super::*;

fn install_fixture(dir: &Path, id: &str, previous: Option<&str>, marker: &[u8]) -> Installed {
    let bundle_dir = dir.join(VERSIONS).join(id);
    fs::create_dir_all(&bundle_dir).unwrap();
    fs::write(bundle_dir.join("yt-dlp"), marker).unwrap();
    fs::write(bundle_dir.join("deno"), b"runtime").unwrap();
    write_json(
        &bundle_dir,
        BUNDLE,
        &Bundle {
            version: id.split_once('-').unwrap().0.to_owned(),
            previous: previous.map(str::to_owned),
            runtime: Runtime::ManagedDeno(artifact::DENO_VERSION.to_owned()),
            portable: false,
        },
    )
    .unwrap();
    get_bundle(dir, id).unwrap().unwrap()
}

#[test]
fn rollback_does_not_invalidate_jobs_holding_the_retired_directory() {
    let storage = tempfile::tempdir().unwrap();
    let dir = storage.path();
    let stage = make_stage(dir).unwrap();
    let old = install_fixture(dir, "2026.10.11-aaaaaa", None, b"last known good");
    let new = install_fixture(dir, "2026.10.12-aaaaaa", Some(&old.id), b"candidate");
    activate(dir, &stage, &old.id, None).unwrap();
    let started_before_update = dir.join("current/yt-dlp").canonicalize().unwrap();
    activate(dir, &stage, &new.id, Some(&old)).unwrap();
    let started_before_rollback = dir.join("current/yt-dlp").canonicalize().unwrap();
    assert_eq!(
        fs::read(&started_before_update).unwrap(),
        b"last known good"
    );
    rollback(dir).unwrap();
    prune_versions(&dir.join(VERSIONS), active(dir).unwrap().as_ref());
    assert_eq!(
        fs::read(dir.join("current/yt-dlp")).unwrap(),
        b"last known good"
    );
    assert_eq!(fs::read(&started_before_rollback).unwrap(), b"candidate");
    let progress = read_json::<Progress>(&dir.join(PROGRESS)).unwrap().unwrap();
    assert!(progress.quarantined.contains_key(&new.bundle.version));
    assert_eq!(
        progress.high_water,
        parse_version(&new.bundle.version).unwrap()
    );
    let state = status(dir);
    assert_eq!(state["status"], "ready");
    assert_eq!(state["version"], old.bundle.version);
    assert!(
        state["rollback_reason"]
            .as_str()
            .unwrap()
            .contains(&new.bundle.version)
    );
}

#[test]
fn incomplete_rollback_target_leaves_current_untouched() {
    let storage = tempfile::tempdir().unwrap();
    let dir = storage.path();
    let stage = make_stage(dir).unwrap();
    let old = install_fixture(dir, "2026.10.11-aaaaaa", None, b"old");
    let current = install_fixture(dir, "2026.10.12-aaaaaa", Some(&old.id), b"working");
    fs::remove_file(old.dir.join("deno")).unwrap();
    activate(dir, &stage, &current.id, None).unwrap();
    assert!(rollback(dir).is_err());
    assert_eq!(fs::read(dir.join("current/yt-dlp")).unwrap(), b"working");
    assert!(!dir.join(PROGRESS).exists());
}

#[tokio::test]
async fn corrupt_previous_manifest_only_blocks_repair_of_a_pending_rollback() {
    let storage = tempfile::tempdir().unwrap();
    let dir = storage.path();
    let stage = make_stage(dir).unwrap();
    let old = install_fixture(dir, "2026.10.11-aaaaaa", None, b"old");
    let new = install_fixture(dir, "2026.10.12-aaaaaa", Some(&old.id), b"broken");
    fs::write(old.dir.join(BUNDLE), b"{").unwrap();
    fs::remove_file(new.dir.join("deno")).unwrap();
    activate(dir, &stage, &new.id, None).unwrap();

    let mut current = active(dir).unwrap();
    let mut progress = Progress::default();
    assert!(
        !repair_current(dir, &stage, &mut progress, &mut current)
            .await
            .unwrap()
    );
    assert_eq!(
        progress.high_water,
        parse_version(&new.bundle.version).unwrap()
    );

    progress.rollback_from = Some(new.id.clone());
    let error = repair_current(dir, &stage, &mut progress, &mut current)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot finish rollback"));
    assert_eq!(progress.rollback_from.as_deref(), Some(new.id.as_str()));
    assert_eq!(active(dir).unwrap().unwrap().id, new.id);
}

#[tokio::test]
async fn concurrent_writer_cannot_activate_or_remove_staging() {
    let storage = tempfile::tempdir().unwrap();
    let dir = storage.path();
    let lock = try_lock(dir).unwrap().unwrap();
    let stage = make_stage(dir).unwrap();
    let in_flight = stage.path().join("download");
    fs::write(&in_flight, b"working download").unwrap();
    update(dir, true).await.unwrap();
    assert!(
        rollback(dir)
            .unwrap_err()
            .to_string()
            .contains("already in progress")
    );
    assert_eq!(fs::read(in_flight).unwrap(), b"working download");
    drop(lock);
    assert!(try_lock(dir).unwrap().is_some());
}

#[cfg(all(
    target_env = "gnu",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
#[tokio::test]
async fn same_release_replacement_requires_a_forced_onedir_upgrade() {
    let storage = tempfile::tempdir().unwrap();
    let installed = install_fixture(storage.path(), "2026.12.14-aaaaaa", None, b"onefile");
    let (archive, onefile) = if cfg!(target_arch = "aarch64") {
        ("yt-dlp_linux_aarch64.zip", "yt-dlp_linux_aarch64")
    } else {
        ("yt-dlp_linux.zip", "yt-dlp_linux")
    };
    let release = |names: &[&str]| {
        serde_json::from_value::<artifact::Release>(json!({
            "tag_name": installed.bundle.version,
            "assets": names.iter().map(|name| json!({"name": name, "size": 1})).collect::<Vec<_>>(),
        }))
        .unwrap()
    };
    let fallback = release(&[onefile]);
    let preferred = release(&[onefile, archive]);
    let host = runtime::Host::new(storage.path());
    for (release, current, force, expected) in [
        (&fallback, None, false, Some(onefile)),
        (&preferred, None, false, Some(archive)),
        (&preferred, Some(&installed), false, None),
        (&fallback, Some(&installed), true, None),
        (&preferred, Some(&installed), true, Some(archive)),
    ] {
        let asset = replacement_asset(release, &host, current, force)
            .await
            .unwrap();
        assert_eq!(
            asset,
            expected,
            "archive present: {}, force: {force}",
            release.contains(archive)
        );
    }

    fs::create_dir(installed.dir.join(artifact::YTDLP_INTERNAL)).unwrap();
    assert_eq!(
        replacement_asset(&preferred, &host, Some(&installed), true)
            .await
            .unwrap(),
        None
    );
}

#[test]
fn versions_compare_numerically_and_cannot_inject_url_components() {
    assert!(parse_version("2026.12.12.10").unwrap() > parse_version("2026.12.12.9").unwrap());
    assert!(parse_version("2026.12.13").unwrap() > parse_version("2026.12.12.235959").unwrap());
    for tag in [
        "2026.12.12/../../stable",
        "2026.12.12#file",
        "2026.12.12.+1",
        "2026.12.12.1.1",
        "2026.00.12",
    ] {
        assert!(parse_version(tag).is_err(), "allowed {tag}");
    }
}

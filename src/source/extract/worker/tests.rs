use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::source::extract::{NoFormats, Terminal, video};

static FIXTURES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const FIRST: &str = "abcdefghijk";
const SECOND: &str = "lmnopqrstuv";
const RATE_LIMIT: &str = "bbbbbbbbbbb";
const NO_FORMATS: &str = "ccccccccccc";
const CRASH: &str = "ddddddddddd";
const WRONG_ID: &str = "eeeeeeeeeee";
const BLOCKED: &str = "fffffffffff";

struct Fixture {
    root: tempfile::TempDir,
    tool: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(mode: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let tool = root.path().join("yt-dlp");
        let log = root.path().join("requests");
        let fixture = Self { root, tool, log };
        std::fs::write(fixture.root.path().join("bundle.json"), "{}").unwrap();
        fixture.install(mode, "old");
        fixture
    }

    fn install(&self, mode: &str, version: &str) {
        let staged = self.root.path().join("next");
        let source = r#"#!/bin/sh
mode='@MODE@'
version='@VERSION@'
log='@LOG@'
for arg; do url=$arg; done
if [ "$url" != lineup:input ]; then
    id=${url#*=}; id=${id%%&*}
    printf 'direct %s\n' "$id" >> "$log"
    printf '{"id":"%s","title":"direct"}\n[]\n' "$id"
    exit
fi
printf 'boot %s\n' "$version" >> "$log"
words() { dd bs=1 count="$1" 2>/dev/null | od -An -tu1; }
set -- $(words 2)
[ "$#" -eq 2 ] || exit 1
dd bs=1 count="$((256 * $1 + $2))" of=/dev/null 2>/dev/null
case "$mode" in
    incompatible) printf 'NOT A WORKER 1!!'; exit 1 ;;
    close_input) exec 0<&-; printf 'LINEUP WORKER 1\n'; exec sleep 30 ;;
esac
# Raw startup stderr is never mixed into a per-job frame, nor left as an undrained pipe.
head -c 262144 /dev/zero >&2
printf 'LINEUP WORKER 1\n'
while :; do
    set -- $(words 8)
    [ "$#" -eq 8 ] || exit 0
    seq=$4
    url=$(dd bs=1 count="$((256 * $7 + $8))" 2>/dev/null)
    case "$(words 1 | tr -d ' ')" in
        165) role=worker ;;
        166) role=recovery ;;
        *) exit 1 ;;
    esac
    id=${url#*=}; id=${id%%&*}
    printf '%s %s\n' "$role" "$id" >> "$log"
    status=0; json=; diag=
    case "$id" in
        bbbbbbbbbbb) status=1; diag='ERROR: HTTP Error 429: Too Many Requests' ;;
        ccccccccccc) status=1; diag='ERROR: No video formats found' ;;
        ddddddddddd) exit 3 ;;
        eeeeeeeeeee) json='{"id":"unexpected0","formats":[]}' ;;
        fffffffffff) exec sleep 30 ;;
        *) json=$(printf '{"id":"%s","title":"%s:%s","subtitles":{"en":[{"ext":"vtt"}]},"formats":[{"http_headers":{"User-Agent":"Fixture"}}]}' "$id" "$version" "$seq") ;;
    esac
    header=$(printf '\\000\\000\\000\\%03o\\%03o\\000\\000\\000\\%03o\\000\\000\\000\\%03o' "$seq" "$status" "${#json}" "${#diag}")
    printf "$header"
    printf '@TIMES@%s%s' "$json" "$diag"
done
"#;
        std::fs::write(
            &staged,
            source
                .replace("@MODE@", mode)
                .replace("@VERSION@", version)
                .replace("@LOG@", self.log.to_str().unwrap())
                .replace("@TIMES@", &"\\000".repeat(28)),
        )
        .unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(staged, &self.tool).unwrap();
    }

    async fn warm(&self, primer: &Primer) {
        let _slot = crate::source::extract::PLAYBACK.acquire().await.unwrap();
        primer.start(&self.tool).await.unwrap();
        assert!(primer.is_ready());
    }

    async fn video(
        &self,
        primer: &Primer,
        suffix: &str,
        profile: Profile,
    ) -> Result<(Value, Vec<u8>)> {
        video(
            &self.tool,
            &format!("{WATCH_PREFIX}{suffix}"),
            profile,
            primer,
        )
        .await
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

fn roomy_primer() -> Primer {
    let primer = Primer::default();
    primer.observe_memory(Some(MEMORY_RESUME));
    primer
}

async fn reaped() {
    // The manager only releases this permit after waiting for the killed child.
    let _permit = timeout(Duration::from_secs(3), WORKERS.acquire())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn reuses_the_worker_across_urls_and_classified_errors() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;

    let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "old:1");
    assert_eq!(info["subtitles"]["en"][0]["ext"], "vtt");
    assert_eq!(info["formats"][0]["http_headers"]["User-Agent"], "Fixture");
    let rate_limit = fixture
        .video(&primer, RATE_LIMIT, Profile::Fast)
        .await
        .unwrap_err();
    assert!(rate_limit.is::<Terminal>() && rate_limit.to_string().contains("rate-limiting"));
    assert!(
        fixture
            .video(&primer, NO_FORMATS, Profile::Fast)
            .await
            .unwrap_err()
            .is::<NoFormats>()
    );
    let (normal, _) = fixture.video(&primer, FIRST, Profile::Full).await.unwrap();
    assert_eq!(normal["title"], "direct");
    let (info, diagnostic) = fixture
        .video(&primer.clone(), &format!("{SECOND}&t=3.5"), Profile::Fast)
        .await
        .unwrap();
    assert_eq!(info["id"], SECOND);
    assert_eq!(info["title"], "old:4");
    assert!(diagnostic.is_empty());
    assert_eq!(
        fixture.log(),
        format!(
            "boot old\nworker {FIRST}\nworker {RATE_LIMIT}\nworker {NO_FORMATS}\ndirect {FIRST}\nworker {SECOND}\n"
        )
    );
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn recovery_reuses_the_worker_and_does_not_change_subsequent_requests() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    for (id, profile) in [
        (FIRST, Profile::Fast),
        (FIRST, Profile::Recovery),
        (SECOND, Profile::Fast),
    ] {
        let (info, _) = fixture.video(&primer, id, profile).await.unwrap();
        assert_eq!(info["id"], id);
    }
    assert_eq!(
        fixture.log(),
        format!("boot old\nworker {FIRST}\nrecovery {FIRST}\nworker {SECOND}\n")
    );
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn update_can_warm_the_replacement_while_the_old_process_is_retiring() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;
    fixture.install("normal", "new");
    primer.discard();
    fixture.warm(&primer).await;
    let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "new:1");
    assert_eq!(
        fixture.log(),
        format!("boot old\nboot new\nworker {FIRST}\n")
    );
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn different_resolvers_cannot_leave_two_workers_idle() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let owner = roomy_primer();
    let other = roomy_primer();
    fixture.warm(&owner).await;
    let (info, _) = fixture.video(&other, FIRST, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "direct");
    assert!(!other.is_ready());
    drop(owner);
    reaped().await;
    let (info, _) = fixture.video(&other, SECOND, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "old:1");
    assert_eq!(
        fixture.log(),
        format!("boot old\ndirect {FIRST}\nboot old\nworker {SECOND}\n")
    );
    drop(other);
    reaped().await;
}

#[tokio::test]
async fn invalidates_the_worker_on_executable_and_bundle_changes() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;
    fixture.install("normal", "new");
    let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "new:1");
    std::fs::write(
        fixture.root.path().join("bundle.json"),
        "{\"version\":\"changed\"}",
    )
    .unwrap();
    let (info, _) = fixture.video(&primer, SECOND, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "new:1");
    assert_eq!(
        fixture.log(),
        format!("boot old\nboot new\nworker {FIRST}\nboot new\nworker {SECOND}\n")
    );
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn maintenance_evicts_an_idle_worker_if_the_tool_was_replaced_in_place() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;
    assert!(!primer.maintain(Some(&fixture.tool)));

    fixture.install("normal", "new");
    assert!(primer.maintain(Some(&fixture.tool)));
    reaped().await;
    fixture.warm(&primer).await;
    let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "new:1");
    assert_eq!(
        fixture.log(),
        format!("boot old\nboot new\nworker {FIRST}\n")
    );
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn an_expired_worker_is_not_reused_before_its_timer_runs() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;
    primer.0.lock().unwrap().idle.as_mut().unwrap().expires = Instant::now();

    let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "old:1");
    assert_eq!(
        fixture.log(),
        format!("boot old\nboot old\nworker {FIRST}\n")
    );
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn idle_pressure_uses_direct_extraction_until_memory_recovers() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;

    primer.observe_memory(Some(MEMORY_RELEASE - 1));
    reaped().await;
    for available in [MEMORY_RELEASE - 1, MEMORY_RESUME - 1] {
        primer.observe_memory(Some(available));
        {
            let _slot = crate::source::extract::PLAYBACK.acquire().await.unwrap();
            primer.start(&fixture.tool).await.unwrap();
        }
        let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
        assert_eq!(info["title"], "direct");
    }
    assert_eq!(
        fixture.log(),
        format!("boot old\ndirect {FIRST}\ndirect {FIRST}\n")
    );

    primer.observe_memory(Some(MEMORY_RESUME));
    let (info, _) = fixture.video(&primer, SECOND, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "old:1");
    drop(primer);
    reaped().await;
}

#[tokio::test]
async fn pressure_does_not_interrupt_a_checked_out_worker() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Fixture::new("normal");
    let primer = roomy_primer();
    fixture.warm(&primer).await;
    {
        let _slot = crate::source::extract::PLAYBACK.acquire().await.unwrap();
        let (mut worker, identity, generation) = primer
            .checkout(&fixture.tool, false)
            .await
            .unwrap()
            .unwrap();
        primer.observe_memory(Some(MEMORY_RELEASE - 1));
        let mut committed = false;
        let response = worker
            .exchange(
                &format!("{WATCH_PREFIX}{FIRST}"),
                FIRST,
                Profile::Fast,
                &mut committed,
            )
            .await
            .unwrap();
        assert_eq!(
            response.into_video(Profile::Fast).unwrap().0["title"],
            "old:1"
        );
        primer.park(worker, identity, generation);
    }
    reaped().await;
    let (info, _) = fixture.video(&primer, SECOND, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "direct");
}

#[test]
fn cgroup_headroom_uses_parent_limits_and_allows_reclaimable_cache() {
    let root = tempfile::tempdir().unwrap();
    let group = root.path().join("lineup");
    std::fs::create_dir(&group).unwrap();
    let mib = 1024 * 1024;
    for (path, limit, used, cache) in [
        (root.path(), 256 * mib, 240 * mib, 80 * mib),
        (&group, 512 * mib, 200 * mib, 0),
    ] {
        std::fs::write(path.join("memory.max"), limit.to_string()).unwrap();
        std::fs::write(path.join("memory.current"), used.to_string()).unwrap();
        std::fs::write(path.join("memory.stat"), format!("inactive_file {cache}\n")).unwrap();
    }
    std::fs::write(group.join("memory.high"), "max\n").unwrap();
    assert_eq!(cgroup_headroom(root.path(), &group), Some(96 * mib));
    std::fs::write(group.join("memory.high"), (224 * mib).to_string()).unwrap();
    assert_eq!(cgroup_headroom(root.path(), &group), Some(24 * mib));
}

#[tokio::test]
async fn falls_back_only_before_the_worker_receives_the_commit_byte() {
    let _fixtures = FIXTURES.lock().await;
    for mode in ["incompatible", "close_input"] {
        let fixture = Fixture::new(mode);
        let primer = roomy_primer();
        let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
        assert_eq!(info["title"], "direct");
        reaped().await;
        assert_eq!(fixture.log(), format!("boot old\ndirect {FIRST}\n"));
        if mode == "incompatible" {
            let (info, _) = fixture.video(&primer, SECOND, Profile::Fast).await.unwrap();
            assert_eq!(info["title"], "direct");
            assert_eq!(
                fixture.log(),
                format!("boot old\ndirect {FIRST}\ndirect {SECOND}\n")
            );
            fixture.install("normal", "new");
            let (info, _) = fixture.video(&primer, FIRST, Profile::Fast).await.unwrap();
            assert_eq!(info["title"], "new:1");
        }
        drop(primer);
        reaped().await;
    }

    for (id, message) in [
        (CRASH, "stopped before returning a result"),
        (WRONG_ID, "requested video"),
    ] {
        let fixture = Fixture::new("normal");
        let primer = roomy_primer();
        let error = fixture.video(&primer, id, Profile::Fast).await.unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
        assert!(!primer.is_ready());
        reaped().await;
        assert_eq!(fixture.log(), format!("boot old\nworker {id}\n"));
    }
}

#[tokio::test]
async fn cancelling_a_committed_request_kills_the_worker_and_never_reuses_its_stream() {
    let _fixtures = FIXTURES.lock().await;
    let fixture = Arc::new(Fixture::new("normal"));
    let primer = roomy_primer();
    let extract = tokio::spawn({
        let fixture = fixture.clone();
        let primer = primer.clone();
        async move { fixture.video(&primer, BLOCKED, Profile::Fast).await }
    });
    // Wait until the subprocess has consumed the entire committed frame.
    timeout(Duration::from_secs(3), async {
        while !fixture.log().contains(BLOCKED) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    extract.abort();
    assert!(extract.await.unwrap_err().is_cancelled());
    reaped().await;
    assert!(!primer.is_ready());
    let (info, _) = fixture.video(&primer, SECOND, Profile::Fast).await.unwrap();
    assert_eq!(info["title"], "old:1");
    assert_eq!(
        fixture.log(),
        format!("boot old\nworker {BLOCKED}\nboot old\nworker {SECOND}\n")
    );
    drop(primer);
    reaped().await;
}

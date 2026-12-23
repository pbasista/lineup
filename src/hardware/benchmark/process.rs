use std::{
    io,
    process::{Output, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    runtime::Handle,
    sync::{Mutex, MutexGuard},
    time::timeout,
};

const RELEASE_LIMIT: Duration = Duration::from_secs(3);
// SIGKILL does not release the decoder until the child finishes kernel teardown.
static CHILD: Mutex<Option<Child>> = Mutex::const_new(None);

async fn idle() -> Result<MutexGuard<'static, Option<Child>>> {
    let mut slot = timeout(RELEASE_LIMIT, CHILD.lock())
        .await
        .context("mpv benchmark release timed out")?;
    if let Some(child) = slot.as_mut() {
        // A reaper that errored or was shut down left the handle behind.
        ensure!(
            child
                .try_wait()
                .context("could not reap previous mpv")?
                .is_some(),
            "previous mpv benchmark process has not exited"
        );
        *slot = None;
    }
    Ok(slot)
}

/// Call after joining an aborted benchmark, before giving output back to playback.
pub(crate) async fn released() -> Result<()> {
    drop(idle().await?);
    Ok(())
}

struct Running {
    slot: Option<MutexGuard<'static, Option<Child>>>,
    runtime: Handle,
}

impl Running {
    fn slot(&mut self) -> &mut Option<Child> {
        self.slot.as_deref_mut().unwrap()
    }

    async fn kill_and_reap(&mut self) -> Result<()> {
        let child = self.slot().as_mut().unwrap();
        child.start_kill().context("could not kill mpv")?;
        timeout(RELEASE_LIMIT, child.wait())
            .await
            .context("mpv benchmark release timed out after SIGKILL")?
            .context("could not reap mpv")?;
        *self.slot() = None;
        Ok(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut slot = self.slot.take().unwrap();
        let Some(child) = slot.as_mut() else { return };
        // Signal synchronously on cancellation, then keep the gate occupied
        // until wait confirms exit. Callers need not wait for a wedged driver.
        let _ = child.start_kill();
        self.runtime.spawn(async move {
            if slot.as_mut().unwrap().wait().await.is_ok() {
                *slot = None;
            }
        });
    }
}

async fn collect(child: &mut Child) -> io::Result<Output> {
    async fn drain(mut pipe: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).await?;
        Ok(bytes)
    }

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, stdout, stderr) = tokio::try_join!(child.wait(), drain(stdout), drain(stderr))?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Collect both output pipes and reap mpv. `None` means it timed out and was reaped.
pub(in crate::hardware) async fn execute(
    command: &mut Command,
    limit: Duration,
) -> Result<Option<Output>> {
    let mut slot = idle().await?;
    let runtime = Handle::current();
    *slot = Some(
        command
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start mpv")?,
    );
    let mut running = Running {
        slot: Some(slot),
        runtime,
    };
    match timeout(limit, collect(running.slot().as_mut().unwrap())).await {
        Ok(Ok(output)) => {
            *running.slot() = None;
            Ok(Some(output))
        }
        Ok(Err(err)) => {
            running.kill_and_reap().await?;
            Err(err).context("could not collect mpv benchmark output")
        }
        Err(_) => {
            running.kill_and_reap().await?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{os::fd::OwnedFd, path::Path};

    use tokio::{
        io::{AsyncBufReadExt, BufReader, Lines},
        net::UnixStream,
    };

    use super::*;

    fn sleeper() -> (Command, Lines<BufReader<UnixStream>>) {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let reader = BufReader::new(UnixStream::from_std(reader).unwrap()).lines();
        let mut command = Command::new("sh");
        command
            .args(["-c", "printf '%s\\n' \"$$\" >&0; exec sleep 60"])
            .stdin(Stdio::from(OwnedFd::from(writer)));
        (command, reader)
    }

    async fn started(reader: &mut Lines<BufReader<UnixStream>>) -> String {
        timeout(Duration::from_secs(4), reader.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn collects_both_pipes_without_waiting_for_exit_first() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "head -c 262144 /dev/zero; head -c 262144 /dev/zero >&2; exit 7",
        ]);
        let output = execute(&mut command, Duration::from_secs(3))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout, vec![0; 262144]);
        assert_eq!(output.stderr, vec![0; 262144]);
    }

    #[tokio::test]
    async fn timeout_returns_only_after_child_is_reaped() {
        let (mut command, mut reader) = sleeper();
        let (output, pid) = tokio::join!(
            execute(&mut command, Duration::from_secs(1)),
            started(&mut reader)
        );
        assert!(output.unwrap().is_none());
        assert!(!Path::new("/proc").join(pid).exists());
    }

    #[tokio::test]
    async fn cancellation_reaps_child_before_the_next_process_starts() {
        let (mut command, mut reader) = sleeper();
        let task =
            tokio::spawn(async move { execute(&mut command, Duration::from_secs(60)).await });
        let pid = started(&mut reader).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        let mut next = Command::new("sh");
        next.args(["-c", "test ! -e \"/proc/$1\"", "benchmark", &pid]);
        let output = execute(&mut next, Duration::from_secs(3))
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success());
    }
}

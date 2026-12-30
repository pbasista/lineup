use std::{
    fs, io,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

pub(super) const MAX_FRAME: usize = 2 * 1024 * 1024;
const PLAYLIST_LIMIT: usize = 5000;

pub(super) struct Wake(OwnedFd);

impl Wake {
    pub(super) fn new() -> io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub(super) fn notify(&self) {
        let signal = 1u64;
        // If the eventfd counter is full the worker is already guaranteed to wake.
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const signal).cast(), 8) };
    }

    fn drain(&self) {
        let mut signal = 0u64;
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut signal).cast(), 8) };
    }
}

/// These worker pipes belong to a library loaded into Android's JVM, where we
/// must not assume Rust's usual executable-wide SIGPIPE disposition.
pub(super) fn block_sigpipe() {
    unsafe {
        let mut mask = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
    }
}

pub(super) struct Scope<'a> {
    pub(super) deadline: Instant,
    pub(super) wake: &'a Wake,
    pub(super) cancelled: &'a dyn Fn() -> bool,
}

impl Scope<'_> {
    pub(super) fn check(&self) -> io::Result<Duration> {
        if (self.cancelled)() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }

    fn wait(&self, pipe: RawFd, events: libc::c_short) -> io::Result<()> {
        let mut fds = [
            libc::pollfd {
                fd: pipe,
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let remaining = self.check()?;
            let timeout = remaining
                .as_millis()
                .saturating_add(1)
                .min(i32::MAX as u128) as i32;
            let count = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            } else if count > 0 {
                if fds[1].revents != 0 {
                    self.wake.drain();
                }
                self.check()?;
                if fds[0].revents != 0 {
                    return Ok(());
                }
            }
        }
    }
}

pub(super) struct Runtime {
    pub(super) root: PathBuf,
    pub(super) python: PathBuf,
    pub(super) quickjs: PathBuf,
}

pub(super) struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    scratch: tempfile::TempDir,
    buffer: Vec<u8>,
}

impl Worker {
    pub(super) fn launch(runtime: &Runtime) -> io::Result<Self> {
        let root = &runtime.root;
        let scratch = tempfile::Builder::new()
            .prefix("worker-")
            .tempdir_in(root)?;
        let zip = root.join("extractor.zip");
        let libs =
            std::env::join_paths([root.join("stdlib.zip"), root.join("dynload"), zip.clone()])
                .map_err(io::Error::other)?;
        let mut child = Command::new(&runtime.python)
            .args(["-B", "-S", "-P", "-u"])
            .arg(&zip)
            .arg("--qjs")
            .arg(&runtime.quickjs)
            .current_dir(root)
            .env_clear()
            .env("PATH", "/system/bin")
            .env("HOME", root)
            .env("TMPDIR", scratch.path())
            .env("LD_LIBRARY_PATH", root.join("needed"))
            .env("PYTHONHOME", root)
            .env("PYTHONPATH", libs)
            .env("PYTHONUTF8", "1")
            .env("SSL_CERT_FILE", root.join("cert.pem"))
            .env("OPENSSL_CONF", root.join("openssl.cnf"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let worker = Self {
            child,
            input,
            output,
            scratch,
            buffer: Vec::new(),
        };
        if let Err(error) = nonblocking(&worker.input).and_then(|_| nonblocking(&worker.output)) {
            worker.retire();
            return Err(error);
        }
        Ok(worker)
    }

    pub(super) fn alive(&mut self) -> bool {
        self.child.try_wait().is_ok_and(|status| status.is_none())
    }

    pub(super) fn ready(&mut self, scope: &Scope<'_>) -> io::Result<()> {
        if self.read(scope)?["ready"] != 1 {
            return Err(invalid_frame());
        }
        Ok(())
    }

    pub(super) fn exchange(&mut self, request: &Value, scope: &Scope<'_>) -> io::Result<Value> {
        self.buffer.clear();
        self.buffer.extend_from_slice(&[0; 4]);
        serde_json::to_writer(&mut self.buffer, request)?;
        let len = self.buffer.len() - 4;
        if len > MAX_FRAME {
            return Err(invalid_frame());
        }
        self.buffer[..4].copy_from_slice(&(len as u32).to_be_bytes());
        let mut bytes = &self.buffer[..];
        while !bytes.is_empty() {
            scope.wait(self.input.as_raw_fd(), libc::POLLOUT)?;
            match self.input.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => bytes = &bytes[n..],
                Err(error) if transient(&error) => (),
                Err(error) => return Err(error),
            }
        }
        let mut result = self.read(scope)?;
        if request["op"] == "playlist"
            && let Some(n) = result.as_object_mut().unwrap().remove("_remaining")
        {
            let len = n
                .as_u64()
                .filter(|&n| n <= PLAYLIST_LIMIT as u64)
                .ok_or_else(invalid_frame)?;
            let mut items = Vec::with_capacity(len as usize);
            while items.len() < len as usize {
                let mut frame = self.read(scope)?;
                let Value::Array(page) = frame["items"].take() else {
                    return Err(invalid_frame());
                };
                if page.is_empty()
                    || page.len() > len as usize - items.len()
                    || !page.iter().all(Value::is_object)
                {
                    return Err(invalid_frame());
                }
                items.extend(page);
            }
            result["items"] = Value::Array(items);
        }
        Ok(result)
    }

    fn read(&mut self, scope: &Scope<'_>) -> io::Result<Value> {
        let mut size = [0; 4];
        read_exact(&mut self.output, &mut size, scope)?;
        let size = u32::from_be_bytes(size) as usize;
        if size == 0 || size > MAX_FRAME {
            return Err(invalid_frame());
        }
        self.buffer.resize(size, 0);
        read_exact(&mut self.output, &mut self.buffer, scope)?;
        let result: Value = serde_json::from_slice(&self.buffer)?;
        if !result.is_object() {
            return Err(invalid_frame());
        }
        Ok(result)
    }

    pub(super) fn retire(self) {
        let Self {
            mut child,
            input,
            output,
            scratch,
            ..
        } = self;
        // Give CPython time to unwind its QuickJS child. A stuck extractor must
        // not block the next job, and its temporary directory is not reused.
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        drop(input);
        drop(output);
        thread::spawn(move || {
            for _ in 0..40 {
                if child.try_wait().is_ok_and(|status| status.is_some()) {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
            drop(scratch);
        });
    }
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid resolver frame")
}

fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

fn read_exact(pipe: &mut ChildStdout, mut bytes: &mut [u8], scope: &Scope<'_>) -> io::Result<()> {
    while !bytes.is_empty() {
        scope.wait(pipe.as_raw_fd(), libc::POLLIN)?;
        match pipe.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => bytes = &mut bytes[n..],
            Err(error) if transient(&error) => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(super) fn clean_scratch(root: &Path) {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == "tmp" || name.as_encoded_bytes().starts_with(b"worker-") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        os::unix::net::UnixStream,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
    };

    use super::*;

    #[test]
    fn cancellation_wakes_a_worker_blocked_on_its_output() {
        let wake = Wake::new().unwrap();
        let (reader, _writer) = UnixStream::pair().unwrap();
        let cancelled = AtomicBool::new(false);
        let (waiting, started) = mpsc::channel();
        let (done, finished) = mpsc::channel();

        thread::scope(|threads| {
            threads.spawn(|| {
                let checked = Cell::new(false);
                let scope = Scope {
                    deadline: Instant::now() + Duration::from_secs(3),
                    wake: &wake,
                    cancelled: &|| {
                        let stopped = cancelled.load(Ordering::Acquire);
                        if !checked.replace(true) {
                            waiting.send(()).unwrap();
                        }
                        stopped
                    },
                };
                done.send(
                    scope
                        .wait(reader.as_raw_fd(), libc::POLLIN)
                        .unwrap_err()
                        .kind(),
                )
                .unwrap();
            });
            started.recv().unwrap();
            cancelled.store(true, Ordering::Release);
            wake.notify();
            assert_eq!(
                finished.recv_timeout(Duration::from_secs(2)).unwrap(),
                io::ErrorKind::Interrupted
            );
        });
    }
}

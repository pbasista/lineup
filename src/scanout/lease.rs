use std::{
    fs::OpenOptions,
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use super::{MAX_PIXELS, Overlay};

const NAME: &str = "scanout-v1";
const MAGIC: u32 = u32::from_le_bytes(*b"DRM1");
const IDLE: u32 = 0;
const REQUESTING: u32 = 1;
const READY: u32 = 2;
const STATUS: u32 = 3;
const WAIT: Duration = Duration::from_millis(40);
const POLL: Duration = Duration::from_millis(1);

type Words = [AtomicU32; 16];
const LENGTH: usize = 64;
const _: () = assert!(size_of::<Words>() == LENGTH);

pub(super) fn prepare(dir: &Path) -> Result<PathBuf> {
    let path = dir.canonicalize()?.join(NAME);
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .context("creating mpv's scanout lease")?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.set_len(LENGTH as u64)?;
    Ok(path)
}

pub(super) struct Lease(NonNull<Words>);

impl Lease {
    pub(super) fn open(dir: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(NAME))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.len() == LENGTH as u64
                && meta.permissions().mode() & 0o777 == 0o600,
            "invalid mpv scanout lease file"
        );
        // Both processes access every word atomically. mmap supplies the
        // alignment and the zero-filled file initially represents all zeros.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                LENGTH,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error()).context("mapping mpv's scanout lease");
        }
        Ok(Self(
            NonNull::new(addr.cast()).expect("non-null file mapping"),
        ))
    }

    pub(super) fn request(&self) -> Result<Reservation<'_>> {
        let words = unsafe { self.0.as_ref() };
        ensure!(
            words[1].load(Ordering::Acquire) == MAGIC.to_le(),
            "mpv has no scanout lease support"
        );
        let reservation = Reservation::begin(words).context("mpv scanout lease unavailable")?;
        let deadline = Instant::now() + WAIT;
        loop {
            match reservation.state() {
                state if state == reservation.ready() => return Ok(reservation),
                state if state == reservation.request && Instant::now() < deadline => {
                    thread::sleep(POLL);
                }
                _ => bail!("mpv did not retain a scanout frame"),
            }
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0.as_ptr().cast(), LENGTH) };
    }
}

fn transition(word: &AtomicU32, from: u32, to: u32) -> bool {
    word.compare_exchange(
        from.to_le(),
        to.to_le(),
        Ordering::AcqRel,
        Ordering::Acquire,
    )
    .is_ok()
}

pub(super) struct Reservation<'a> {
    words: &'a Words,
    request: u32,
}

impl<'a> Reservation<'a> {
    fn begin(words: &'a Words) -> Option<Self> {
        let idle = u32::from_le(words[0].load(Ordering::Acquire));
        if idle & STATUS != IDLE {
            return None;
        }
        let request = idle.wrapping_add(STATUS + 1) | REQUESTING;
        Self::claim(words, idle, request)
    }

    fn claim(words: &'a Words, idle: u32, request: u32) -> Option<Self> {
        transition(&words[0], idle, request).then(|| Self { words, request })
    }

    fn state(&self) -> u32 {
        u32::from_le(self.words[0].load(Ordering::Acquire))
    }

    fn ready(&self) -> u32 {
        self.request & !STATUS | READY
    }

    pub(super) fn check(&self) -> Result<()> {
        ensure!(
            self.state() == self.ready(),
            "mpv revoked the scanout lease"
        );
        Ok(())
    }

    pub(super) fn finish(self) -> Result<()> {
        ensure!(
            transition(&self.words[0], self.ready(), self.request & !STATUS),
            "mpv revoked the scanout lease during readback"
        );
        // This transition was the release; no cancellation remains for Drop.
        std::mem::forget(self);
        Ok(())
    }

    pub(super) fn frame(&self) -> Result<Frame> {
        self.check()?;
        let payload =
            std::array::from_fn(|i| u32::from_le(self.words[i + 2].load(Ordering::Relaxed)));
        // Do not allow the compiler or CPU to move payload loads after the
        // final state sample if the writer revoked the reservation midway.
        std::sync::atomic::fence(Ordering::Acquire);
        self.check()?;
        Frame::from_payload(payload)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let idle = self.request & !STATUS;
        if !transition(&self.words[0], self.request, idle) {
            // Publication may have won the race against timeout. Drop that
            // reply as well, but never clear a revoked or newer ticket.
            transition(&self.words[0], self.ready(), idle);
        }
    }
}

pub(super) struct Frame {
    pub(super) primary: u32,
    pub(super) size: (u32, u32),
    overlays: [Overlay; 2],
    count: usize,
}

impl Frame {
    fn from_payload([primary, w, h, count, bands @ ..]: [u32; 14]) -> Result<Self> {
        ensure!(
            primary != 0
                && w != 0
                && h != 0
                && u64::from(w) * u64::from(h) <= MAX_PIXELS as u64
                && count <= 2,
            "invalid retained DRM frame"
        );
        let mut overlays = [Overlay {
            fb: 0,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }; 2];
        let count = count as usize;
        for (rect, band) in overlays[..count].iter_mut().zip(bands.chunks_exact(5)) {
            let &[fb, x, y, width, height] = band else {
                unreachable!()
            };
            ensure!(
                fb != 0
                    && fb != primary
                    && width != 0
                    && height != 0
                    && x.checked_add(width).is_some_and(|end| end <= w)
                    && y.checked_add(height).is_some_and(|end| end <= h),
                "invalid retained DRM overlay"
            );
            *rect = Overlay {
                fb,
                x,
                y,
                width,
                height,
            };
        }
        if count == 2 {
            let [a, b] = overlays;
            ensure!(
                a.fb != b.fb && (a.y + a.height <= b.y || b.y + b.height <= a.y),
                "retained DRM overlay bands are not distinct"
            );
        }
        Ok(Self {
            primary,
            size: (w, h),
            overlays,
            count,
        })
    }

    pub(super) fn overlays(&self) -> &[Overlay] {
        &self.overlays[..self.count]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_out_ticket_cannot_publish_into_the_next_request() {
        let words = [const { AtomicU32::new(0) }; 16];
        let expired = Reservation::begin(&words).unwrap();
        let (old_request, old_ready) = (expired.request, expired.ready());
        drop(expired);
        let next = Reservation::begin(&words).unwrap();
        assert!(!transition(&words[0], old_request, old_ready));
        assert!(next.check().is_err());
        assert!(transition(&words[0], next.request, next.ready()));
        assert!(next.check().is_ok());
    }

    #[test]
    fn losing_the_request_cas_does_not_cancel_the_winner() {
        let words = [const { AtomicU32::new(0) }; 16];
        let winner = Reservation::begin(&words).unwrap();
        assert!(Reservation::claim(&words, IDLE, winner.request).is_none());
        assert!(transition(&words[0], winner.request, winner.ready()));
        assert!(winner.check().is_ok());
    }

    #[test]
    fn dropping_a_request_handles_concurrent_publication_but_not_revocation() {
        let words = [const { AtomicU32::new(0) }; 16];
        let first = Reservation::begin(&words).unwrap();
        assert!(transition(&words[0], first.request, first.ready()));
        drop(first);
        let second = Reservation::begin(&words).unwrap();
        assert!(transition(&words[0], second.request, second.ready()));
        let idle = second.request & !STATUS;
        assert!(transition(&words[0], second.ready(), idle | STATUS));
        assert!(second.frame().is_err());
        assert!(transition(&words[0], idle | STATUS, idle));
        let third = Reservation::begin(&words).unwrap();
        assert!(transition(&words[0], third.request, third.ready()));
        assert!(second.finish().is_err());
        assert!(third.check().is_ok());
        third.finish().unwrap();
        assert!(Reservation::begin(&words).is_some());
    }

    #[test]
    fn malformed_overlay_metadata_cannot_alias_or_escape_the_display() {
        let payload = [10, 1920, 1080, 2, 11, 0, 0, 1920, 80, 12, 0, 960, 1920, 120];
        assert!(Frame::from_payload(payload).is_ok());
        for (index, bad) in [
            (3, 3),
            (4, 10),
            (9, 11),
            (11, 79),
            (11, u32::MAX),
            (13, 121),
        ] {
            let mut corrupted = payload;
            corrupted[index] = bad;
            assert!(Frame::from_payload(corrupted).is_err());
        }
    }
}

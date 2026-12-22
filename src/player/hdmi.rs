//! Repair a connected VC4 HDMI scanout that has stopped generating vblanks.

use std::{
    cmp::Reverse,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    hardware::linux::{CONNECTOR_HDMI_A, CONNECTOR_HDMI_B, Connector, Crtc, Encoder, Mode},
    scanout::{Resources, Sequence, check_master, child_card, drm},
};

use super::{Mpv, Output};

const SAMPLE: Duration = Duration::from_millis(300);
const STALL: Duration = Duration::from_millis(1500);
const PROBE_INTERVAL: Duration = Duration::from_millis(1250);
const COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct Target {
    card: PathBuf,
    sys_card: PathBuf,
    sys_connector: PathBuf,
    connector_type: u32,
    connector_number: u32,
}

impl Target {
    fn for_output(output: &Output) -> Option<Self> {
        let Output::Drm {
            device: Some(card),
            connector: Some(connector),
            ..
        } = output
        else {
            return None;
        };
        let (kind, number) = connector.rsplit_once('-')?;
        let connector_type = match kind {
            "HDMI-A" => CONNECTOR_HDMI_A,
            "HDMI-B" => CONNECTOR_HDMI_B,
            _ => return None,
        };
        let connector_number = number.parse().ok()?;
        let card_name = Path::new(card).file_name()?.to_str()?;
        card_name.strip_prefix("card")?.parse::<u32>().ok()?;
        let sys_card = Path::new("/sys/class/drm").join(card_name);
        Some(Self {
            card: PathBuf::from(card),
            sys_connector: sys_card.with_file_name(format!("{card_name}-{connector}")),
            sys_card,
            connector_type,
            connector_number,
        })
    }

    fn vc4(&self) -> io::Result<bool> {
        Ok(fs::read_link(self.sys_card.join("device/driver"))?
            .file_name()
            .is_some_and(|name| name == "vc4-drm"))
    }

    fn connector_id(&self) -> Result<u32> {
        ensure!(
            fs::read_to_string(self.sys_connector.join("status"))?.trim() == "connected",
            "HDMI sink is not connected"
        );
        Ok(fs::read_to_string(self.sys_connector.join("connector_id"))?
            .trim()
            .parse()?)
    }

    fn connected(&self, connector: &Connector) -> bool {
        connector.connection == 1
            && connector.connector_type == self.connector_type
            && connector.connector_type_id == self.connector_number
    }
}

fn connector(fd: &File, id: u32, modes: &mut [Mode]) -> Result<Connector> {
    let mut link = Connector::default();
    link.connector_id = id;
    // Nonzero count with a valid destination queries cached state; zero would
    // force a connector probe when called on the DRM master description.
    link.count_modes = modes.len() as u32;
    link.modes_ptr = modes.as_mut_ptr() as u64;
    drm(fd, 0xa7, &mut link).context("reading HDMI connector")?;
    Ok(link)
}

fn crtc(fd: &File, id: u32) -> Result<Crtc> {
    let mut crtc = Crtc::default();
    crtc.id = id;
    drm(fd, 0xa1, &mut crtc).context("reading HDMI CRTC")?;
    Ok(crtc)
}

fn routed_crtc(fd: &File, connector: &Connector) -> Result<u32> {
    if connector.encoder_id == 0 {
        return Ok(0);
    }
    let mut encoder = Encoder::default();
    encoder.id = connector.encoder_id;
    drm(fd, 0xa6, &mut encoder).context("reading HDMI encoder")?;
    Ok(encoder.crtc_id)
}

fn sequence(fd: &File, id: u32) -> Result<u64> {
    let mut seq = Sequence {
        id,
        ..Default::default()
    };
    drm(fd, 0x3b, &mut seq).context("reading HDMI vblank sequence")?;
    ensure!(seq.active != 0, "HDMI vblank CRTC inactive");
    Ok(seq.sequence)
}

#[derive(PartialEq, Eq)]
struct Reading {
    connector: u32,
    crtc: u32,
    mode: Mode,
    sequence: u64,
}

fn sample(fd: &File, target: &Target) -> Result<Reading> {
    let connector_id = target.connector_id()?;
    let link = connector(fd, connector_id, &mut [Mode::default()])?;
    ensure!(target.connected(&link), "HDMI connector changed");
    let id = routed_crtc(fd, &link)?;
    ensure!(id != 0, "HDMI connector is not routed to a CRTC");
    let crtc = crtc(fd, id)?;
    ensure!(
        crtc.mode_valid != 0 && crtc.fb_id != 0,
        "HDMI scanout inactive"
    );
    let mut fbs = [0u32; 128];
    let mut res = Resources {
        fb_count: fbs.len() as u32,
        fb_ptr: fbs.as_mut_ptr() as u64,
        ..Default::default()
    };
    drm(fd, 0xa0, &mut res).context("checking HDMI framebuffer ownership")?;
    // GETRESOURCES only lists framebuffers from this exact DRM file. A static
    // or paused video can keep one framebuffer and still advance vblanks.
    ensure!(
        fbs.get(..res.fb_count as usize)
            .is_some_and(|fbs| fbs.contains(&crtc.fb_id)),
        "HDMI scanout does not belong to mpv"
    );
    Ok(Reading {
        connector: connector_id,
        crtc: id,
        mode: crtc.mode,
        sequence: sequence(fd, id)?,
    })
}

fn stalled(first: &Reading, middle: &Reading, last: &Reading, elapsed: Duration) -> bool {
    elapsed >= STALL && first == middle && middle == last
}

fn isolated(fd: &File, id: u32, link: u32) -> Result<()> {
    let mut crtcs = [0u32; 32];
    let mut links = [0u32; 64];
    let mut res = Resources {
        crtc_count: crtcs.len() as u32,
        crtc_ptr: crtcs.as_mut_ptr() as u64,
        connector_count: links.len() as u32,
        connector_ptr: links.as_mut_ptr() as u64,
        ..Default::default()
    };
    drm(fd, 0xa0, &mut res).context("checking isolated HDMI output")?;
    let crtcs = crtcs
        .get(..res.crtc_count as usize)
        .context("too many CRTCs")?;
    let links = links
        .get(..res.connector_count as usize)
        .context("too many connectors")?;
    ensure!(
        crtcs.contains(&id) && links.contains(&link),
        "HDMI topology changed"
    );
    for &other in crtcs.iter().filter(|&&other| other != id) {
        ensure!(crtc(fd, other)?.mode_valid == 0, "another CRTC has a mode");
    }
    for &other in links.iter().filter(|&&other| other != link) {
        let connector = connector(fd, other, &mut [Mode::default()])?;
        ensure!(connector.encoder_id == 0, "another connector is routed");
    }
    Ok(())
}

fn lower_mode(active: Mode, modes: &[Mode]) -> Option<Mode> {
    modes
        .iter()
        .copied()
        .filter_map(|mode| {
            let hz = mode.mpv_refresh_hundredths();
            // The alternate timing must meaningfully change the pixel clock,
            // not merely switch from 60 to 59.94 Hz at the original resolution.
            (mode.progressive()
                && (1..=1920).contains(&mode.width)
                && (1..=1080).contains(&mode.height)
                && (2300..=6100).contains(&hz)
                && mode.clock != 0
                && u64::from(mode.clock) * 4 <= u64::from(active.clock) * 3)
                .then_some((mode, hz))
        })
        .max_by_key(|(mode, hz)| {
            (
                (mode.width, mode.height) == (1280, 720) && (5994..=6000).contains(hz),
                u32::from(mode.width) * u32::from(mode.height),
                Reverse(hz.abs_diff(6000)),
                Reverse(mode.clock),
            )
        })
        .map(|(mode, _)| mode)
}

fn advertised_lower(fd: &File, target: &Target, active: &Reading) -> Result<Mode> {
    let read = |modes: &mut [Mode]| -> Result<usize> {
        let link = connector(fd, active.connector, modes)?;
        let route = routed_crtc(fd, &link)?;
        ensure!(
            target.connected(&link) && (route == 0 || route == active.crtc),
            "HDMI route changed"
        );
        Ok(link.count_modes as usize)
    };
    let mut one = [Mode::default()];
    let count = read(&mut one)?;
    let mode = if count == 1 {
        lower_mode(active.mode, &one)
    } else {
        ensure!((2..=512).contains(&count), "invalid count of HDMI modes");
        let mut modes = vec![Mode::default(); count];
        let count = read(&mut modes)?;
        lower_mode(
            active.mode,
            modes.get(..count).context("HDMI modes changed")?,
        )
    };
    mode.context("no supported lower-clock HDMI mode")
}

pub(super) struct Plan {
    target: Target,
    stalled: Reading,
    node: (u64, u64),
}

fn node(fd: &File) -> io::Result<(u64, u64)> {
    let meta = fd.metadata()?;
    Ok((meta.rdev(), meta.ino()))
}

fn diagnose(target: Target, pid: u32, cancel: &oneshot::Sender<Probe>) -> Result<Probe> {
    if !target.vc4()? {
        return Ok(Probe::Unsupported);
    }
    let read = || -> Result<Reading> {
        let (_, fd) = child_card(pid, &target.card)?;
        sample(&fd, &target)
    };
    // Do not hold mpv's DRM file across sampling intervals: it must be able
    // to exit and hand off ownership even if output changes during this probe.
    let first = read()?;
    let start = std::time::Instant::now();
    thread::sleep(SAMPLE);
    if cancel.is_closed() {
        return Ok(Probe::NoStall);
    }
    let middle = read()?;
    if first != middle {
        return Ok(Probe::NoStall);
    }
    thread::sleep(STALL.saturating_sub(start.elapsed()));
    if cancel.is_closed() {
        return Ok(Probe::NoStall);
    }
    let (_, fd) = child_card(pid, &target.card)?;
    let last = sample(&fd, &target)?;
    if !stalled(&first, &middle, &last, start.elapsed()) {
        return Ok(Probe::NoStall);
    }
    isolated(&fd, last.crtc, last.connector)?;
    advertised_lower(&fd, &target, &last)?;
    if sample(&fd, &target)? != last {
        return Ok(Probe::NoStall);
    }
    check_master(&fd)?;
    Ok(Probe::Stalled(Plan {
        target,
        stalled: last,
        node: node(&fd)?,
    }))
}

#[repr(C)]
#[derive(Default)]
struct Dumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Default)]
struct Framebuffer {
    id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}

fn cycle(plan: Plan, cancel: &CancellationToken) -> Result<()> {
    let Plan {
        target,
        stalled,
        node: original,
    } = plan;
    if cancel.is_cancelled() {
        return Ok(());
    }
    ensure!(
        target.vc4()? && target.connector_id()? == stalled.connector,
        "VC4 HDMI output changed"
    );
    let fd = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&target.card)?;
    ensure!(node(&fd)? == original, "DRM device node changed");
    // Opening a primary node can acquire master only when it is unclaimed.
    // Never force SET_MASTER, DROP_MASTER, create leases or modify another
    // client's output. Revalidate everything after mpv gave up its own fd.
    check_master(&fd)?;
    isolated(&fd, stalled.crtc, stalled.connector)?;
    let mode = advertised_lower(&fd, &target, &stalled)?;
    let (width, height) = (u32::from(mode.width), u32::from(mode.height));
    let mut dumb = Dumb {
        width,
        height,
        bpp: 32,
        ..Default::default()
    };
    drm(&fd, 0xb2, &mut dumb).context("allocating temporary HDMI scanout")?;
    let mut fb = Framebuffer {
        width,
        height,
        pitch: dumb.pitch,
        bpp: 32,
        depth: 24,
        handle: dumb.handle,
        id: 0,
    };
    drm(&fd, 0xae, &mut fb).context("registering temporary HDMI framebuffer")?;
    ensure!(
        target.connector_id()? == stalled.connector,
        "HDMI connector changed before modeset"
    );
    isolated(&fd, stalled.crtc, stalled.connector)?;
    if cancel.is_cancelled() {
        return Ok(());
    }
    let mut crtc = Crtc::default();
    crtc.connectors_ptr = &stalled.connector as *const u32 as u64;
    crtc.count_connectors = 1;
    crtc.id = stalled.crtc;
    crtc.fb_id = fb.id;
    crtc.mode_valid = 1;
    crtc.mode = mode;
    drm(&fd, 0xa2, &mut crtc).context("switching VC4 HDMI to a lower pixel clock")?;
    let first = sequence(&fd, stalled.crtc);
    thread::sleep(SAMPLE);
    ensure!(
        first? != sequence(&fd, stalled.crtc)?,
        "lower-clock HDMI mode did not resume vblanks"
    );
    eprintln!(
        "LineUp: VC4 HDMI vblank resumed at {}x{} ({} kHz); restoring mpv output",
        mode.width, mode.height, mode.clock
    );
    // Closing this fd releases the temporary framebuffer and DRM master. The
    // supervised mpv then sets the original output mode through its normal VO.
    Ok(())
}

enum Probe {
    Unsupported,
    NoStall,
    Stalled(Plan),
}

enum Job {
    Probe(Target, u32, oneshot::Sender<Probe>),
    Cycle(Plan, CancellationToken, oneshot::Sender<Result<()>>),
}

fn worker() -> io::Result<mpsc::Sender<Job>> {
    let (tx, mut rx) = mpsc::channel::<Job>(1);
    // A KMS ioctl or DRM file release can block inside the kernel. A single
    // detached thread keeps both the player loop and runtime shutdown free.
    thread::Builder::new()
        .name("lineup-hdmi".into())
        .spawn(move || {
            while let Some(job) = rx.blocking_recv() {
                match job {
                    Job::Probe(target, pid, reply) if !reply.is_closed() => {
                        let outcome = diagnose(target, pid, &reply).unwrap_or(Probe::NoStall);
                        let _ = reply.send(outcome);
                    }
                    Job::Probe(..) => {}
                    Job::Cycle(plan, cancel, reply) => {
                        let _ = reply.send(cycle(plan, &cancel));
                    }
                }
            }
        })?;
    Ok(tx)
}

struct Recovery {
    card: PathBuf,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct Watchdog {
    target: Option<Target>,
    worker: Option<mpsc::Sender<Job>>,
    probe: Option<(u32, Instant, oneshot::Receiver<Probe>)>,
    recovery: Option<Recovery>,
    next_probe: Option<Instant>,
    last_recovery: Option<Instant>,
}

impl Watchdog {
    pub(super) fn output_changed(&mut self, output: &Output) {
        self.target = Target::for_output(output);
        self.probe = None;
        self.next_probe = None;
        if let Some(recovery) = &self.recovery {
            recovery.cancel.cancel();
        }
    }

    pub(super) fn pending(&self, mpv: &Mpv) -> bool {
        self.probe.as_ref().is_some_and(|(pid, started, _)| {
            Some(*pid) == mpv.child.id() && *started == mpv.started
        })
    }

    pub(super) fn recovering(&mut self) -> bool {
        self.recovery.take_if(|job| job.task.is_finished());
        self.recovery.is_some()
    }

    pub(super) fn blocks(&mut self, output: &Output) -> bool {
        self.recovering();
        matches!(
            (&self.recovery, output),
            (Some(job), Output::Drm { device: Some(card), .. })
                if job.card.as_path() == Path::new(card)
        )
    }

    pub(super) fn check(&mut self, mpv: &Mpv, schedule: bool) -> Option<Plan> {
        if let Some((pid, started, rx)) = &mut self.probe {
            let outcome = match rx.try_recv() {
                Ok(result) => result,
                Err(oneshot::error::TryRecvError::Empty) => return None,
                Err(oneshot::error::TryRecvError::Closed) => Probe::NoStall,
            };
            let same_child = Some(*pid) == mpv.child.id() && *started == mpv.started;
            self.probe = None;
            if same_child {
                match outcome {
                    Probe::Stalled(plan) => return Some(plan),
                    Probe::Unsupported => self.target = None,
                    Probe::NoStall => (),
                }
            }
        }
        let now = Instant::now();
        if !schedule
            || self
                .recovery
                .as_ref()
                .is_some_and(|job| !job.task.is_finished())
            || self.last_recovery.is_some_and(|last| now - last < COOLDOWN)
            || self.next_probe.is_some_and(|next| now < next)
            || now - mpv.started < PROBE_INTERVAL
        {
            return None;
        }
        let target = self.target.clone()?;
        let pid = mpv.child.id()?;
        self.next_probe = Some(now + PROBE_INTERVAL);
        if self.worker.is_none() {
            self.worker = worker().ok();
        }
        let (tx, rx) = oneshot::channel();
        if self
            .worker
            .as_ref()?
            .try_send(Job::Probe(target, pid, tx))
            .is_ok()
        {
            self.probe = Some((pid, mpv.started, rx));
        }
        None
    }

    pub(super) fn recover(&mut self, plan: Plan) {
        self.last_recovery = Some(Instant::now());
        let card = plan.target.card.clone();
        let worker = self
            .worker
            .as_ref()
            .expect("stall diagnosed by HDMI worker")
            .clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        eprintln!("LineUp: VC4 HDMI vblank stalled; cycling the display mode");
        let task = tokio::spawn(async move {
            let result = async {
                // The player calls this only after reaping the old DRM owner.
                if token.is_cancelled() {
                    return Ok(());
                }
                let (tx, rx) = oneshot::channel();
                worker
                    .send(Job::Cycle(plan, token, tx))
                    .await
                    .map_err(|_| anyhow::anyhow!("HDMI worker stopped"))?;
                rx.await.context("waiting for HDMI recovery")?
            }
            .await;
            if let Err(error) = result {
                eprintln!("LineUp: VC4 HDMI recovery did not complete: {error:#}");
            }
        });
        self.recovery = Some(Recovery { card, cancel, task });
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        if let Some(recovery) = &self.recovery {
            recovery.cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_sustained_unchanged_sequence_on_the_same_scanout() {
        let reading = |crtc, connector, clock, sequence| {
            let mut mode = Mode::default();
            mode.clock = clock;
            Reading {
                crtc,
                connector,
                mode,
                sequence,
            }
        };
        let initial = reading(98, 36, 148_500, 140);
        assert!(stalled(&initial, &initial, &initial, STALL));
        assert!(!stalled(&initial, &initial, &initial, SAMPLE));
        assert!(!stalled(
            &initial,
            &reading(98, 36, 148_500, 141),
            &initial,
            STALL
        ));
        for changed in [
            reading(98, 36, 148_500, 230),
            reading(99, 36, 148_500, 140),
            reading(98, 37, 148_500, 140),
            reading(98, 36, 74_250, 140),
        ] {
            assert!(!stalled(&initial, &initial, &changed, STALL));
        }
    }

    #[test]
    fn prefers_720p60_and_never_uses_an_equally_clocked_timing() {
        let timing = |width, height, htotal, vtotal, clock| {
            let mut mode = Mode::default();
            mode.width = width;
            mode.height = height;
            mode.htotal = htotal;
            mode.vtotal = vtotal;
            mode.clock = clock;
            mode
        };
        let current = timing(1920, 1080, 2200, 1125, 148_500);
        let same_clock = timing(1920, 1080, 2640, 1125, 148_500);
        let lower_1080 = timing(1920, 1080, 2200, 1125, 74_250);
        let lower_720 = timing(1280, 720, 1650, 750, 74_250);
        let near_720 = timing(1280, 720, 1650, 750, 74_176);
        assert!(lower_mode(current, &[same_clock]).is_none());
        assert!(
            lower_mode(current, &[same_clock, lower_1080, lower_720, near_720])
                .is_some_and(|mode| mode == lower_720)
        );
        assert!(lower_mode(lower_720, &[lower_1080, near_720]).is_none());
    }

    #[test]
    fn only_explicit_direct_hdmi_output_is_eligible_for_probe() {
        assert!(Target::for_output(&Output::Wayland).is_none());
        assert!(Target::for_output(&Output::Headless).is_none());
        let output = |connector| Output::Drm {
            device: Some("/dev/dri/card0".into()),
            connector,
            optimized: false,
            mode: None,
            yu12: false,
        };
        assert!(Target::for_output(&output(None)).is_none());
        assert!(Target::for_output(&output(Some("DP-1".into()))).is_none());
        let target = Target::for_output(&output(Some("HDMI-A-1".into()))).unwrap();
        let mut connector = Connector::default();
        connector.connector_type = CONNECTOR_HDMI_A;
        connector.connector_type_id = 1;
        assert!(!target.connected(&connector));
        connector.connection = 1;
        assert!(target.connected(&connector));
        connector.connector_type_id = 2;
        assert!(!target.connected(&connector));
    }

    async fn moving_scanout(pid: u32, target: Target) -> (Reading, (u64, u64)) {
        tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            loop {
                let read = || -> Result<_> {
                    let (_, fd) = child_card(pid, &target.card)?;
                    Ok((sample(&fd, &target)?, node(&fd)?))
                };
                let pair = read();
                if let Ok((before, _)) = &pair {
                    thread::sleep(SAMPLE);
                    let (after, node) = read().expect("mpv still owns HDMI scanout");
                    assert_ne!(before.sequence, after.sequence, "vblank did not advance");
                    return (after, node);
                }
                if std::time::Instant::now() >= deadline {
                    return pair.unwrap_or_else(|error| {
                        panic!("mpv did not acquire VC4 HDMI scanout: {error:#}")
                    });
                }
                thread::sleep(Duration::from_millis(100));
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires an exclusive connected VC4 HDMI display, DRM access and mpv"]
    async fn vc4_hdmi_cycle_restores_mpv_timing() {
        let output = Output::Headless
            .changed(&crate::hardware::probe())
            .expect("active output");
        let target = Target::for_output(&output).expect("direct HDMI");
        assert!(target.vc4().unwrap(), "requires the VC4 DRM driver");
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::var_os("LINEUP_MPV").unwrap_or_else(|| "mpv".into());
        let mut retirement = super::super::Retirement::default();
        let mut mpv = Mpv::start(&exe, dir.path(), output.clone(), &mut retirement)
            .await
            .unwrap();
        mpv.force_window().await.unwrap();
        let (before, node) = moving_scanout(mpv.child.id().unwrap(), target.clone()).await;
        let mode = before.mode;
        let plan = Plan {
            target: target.clone(),
            stalled: before,
            node,
        };
        mpv.child.start_kill().unwrap();
        tokio::time::timeout(Duration::from_secs(5), mpv.child.wait())
            .await
            .unwrap()
            .unwrap();
        drop(mpv);

        let worker = worker().unwrap();
        let (reply, result) = oneshot::channel();
        assert!(
            worker
                .send(Job::Cycle(plan, CancellationToken::new(), reply))
                .await
                .is_ok()
        );
        result.await.unwrap().expect("lower mode restores vblank");

        let mut mpv = Mpv::start(&exe, dir.path(), output, &mut retirement)
            .await
            .unwrap();
        mpv.force_window().await.unwrap();
        let (restored, _) = moving_scanout(mpv.child.id().unwrap(), target).await;
        assert!(
            restored.mode == mode,
            "mpv did not restore the original HDMI timing"
        );
        mpv.shutdown().await;
    }
}
